//! Restoration checks exercise saved state and historical facts, not implementation text.

mod support;

use serde_json::{Value, json};
use support::{admission, event, finished, id, prepared, scope};
use wickle::*;

fn restore_json(value: &Value, owner: &Scope) -> Result<MemoryStateStore, ContractError> {
    let digest = canonical_digest(value);
    let checkpoint = StateStoreCheckpoint::from_json(&value.to_string(), owner, &digest)?;
    Ok(MemoryStateStore::from_checkpoint(checkpoint))
}

#[tokio::test]
async fn exporting_one_namespace_excludes_another_scope_with_the_same_identifiers() {
    let store = MemoryStateStore::new();
    store
        .admit(
            &scope(),
            admission("run", "request", "session", "first scope", "1").await,
        )
        .await
        .unwrap();
    let mut other = scope();
    other.tenant_id = id("other-tenant");
    let mut input = admission(
        "run",
        "request",
        "session",
        "second scope private data",
        "1",
    )
    .await;
    input.snapshot.profile = ProfileValidator::new(&support::Catalog { revision: "1" })
        .validate(input.snapshot.profile.profile(), &other)
        .await
        .unwrap();
    input.snapshot.scope = other.clone();
    input.snapshot.request_digest =
        admission_digest(&input.snapshot.request, &input.snapshot.profile, None);
    for event in &mut input.events {
        event.scope = other.clone();
    }
    store.admit(&other, input).await.unwrap();
    let checkpoint = store.export_checkpoint(&scope()).unwrap();
    let serialized = serde_json::to_string(&checkpoint).unwrap();
    assert!(!serialized.contains("second scope private data"));
    let restored = MemoryStateStore::from_checkpoint(checkpoint);
    assert_eq!(
        restored
            .load(&scope(), &id("run"))
            .await
            .unwrap()
            .snapshot
            .request
            .input,
        vec![InputContent::Text {
            text: "first scope".into()
        }]
    );
    assert_eq!(
        restored.load(&other, &id("run")).await.unwrap_err().code,
        ErrorCode::StateNotFound
    );
    assert!(store.load(&other, &id("run")).await.is_ok());
}

#[tokio::test]
async fn checkpoint_preserves_request_identity_private_records_and_lease_generation() {
    let store = MemoryStateStore::new();
    let request = admission("run", "request", "session", "private user input", "1").await;
    store.admit(&scope(), request.clone()).await.unwrap();
    let lease = store
        .acquire_lease(&scope(), &id("run"), &id("worker"), 100, 10)
        .await
        .unwrap();
    let snapshot = store.load(&scope(), &id("run")).await.unwrap().snapshot;
    let record = ProtectedRecord::new(
        id("orphan-private-record"),
        7,
        json!({"z": [1.0, -0.0, {"β": true, "a": null}], "secret":"protected checkpoint value"}),
    );
    let record_ref = record.reference().clone();
    let mut change = prepared(&snapshot, lease.clone(), 101);
    change.records.push(record);
    store.commit(&scope(), &id("run"), change).await.unwrap();
    let before = store.load(&scope(), &id("run")).await.unwrap();
    let checkpoint = store.export_checkpoint(&scope()).unwrap();
    let encoded = serde_json::to_string(&checkpoint).unwrap();
    assert_eq!(
        canonical_digest(&serde_json::from_str(&encoded).unwrap()),
        checkpoint.digest()
    );
    let (index, records) = checkpoint.clone().split_records().unwrap();
    assert_eq!(
        canonical_digest_json(index.as_json()).unwrap(),
        *index.digest()
    );
    assert_eq!(index.complete_digest(), &checkpoint.digest());
    let index =
        CheckpointRecordIndex::from_json(index.as_json(), &scope(), index.digest()).unwrap();
    let rejoined = index.restore(records).unwrap();
    assert_eq!(serde_json::to_string(&rejoined).unwrap(), encoded);
    assert!(!format!("{checkpoint:?}").contains("protected checkpoint value"));
    assert!(!format!("{checkpoint:?}").contains("private user input"));
    let decoded =
        StateStoreCheckpoint::from_json(&encoded, &scope(), &checkpoint.digest()).unwrap();
    let restored = MemoryStateStore::from_checkpoint(decoded);
    assert_eq!(restored.load(&scope(), &id("run")).await.unwrap(), before);
    assert_eq!(
        restored
            .read_record(&scope(), &record_ref)
            .await
            .unwrap()
            .value(),
        &json!({"z": [1.0, -0.0, {"β": true, "a": null}], "secret":"protected checkpoint value"})
    );
    assert!(!restored.admit(&scope(), request).await.unwrap().created);
    assert_eq!(
        restored
            .check_lease(&scope(), &id("run"), &lease, 109)
            .await
            .unwrap(),
        lease
    );
    assert_eq!(
        restored
            .check_lease(&scope(), &id("run"), &lease, 110)
            .await
            .unwrap_err()
            .code,
        ErrorCode::LeaseLost
    );
    let replacement = restored
        .acquire_lease(&scope(), &id("run"), &id("new-worker"), 110, 20)
        .await
        .unwrap();
    assert!(replacement.fencing_token > lease.fencing_token);
    assert_eq!(
        restored
            .commit(&scope(), &id("run"), prepared(&before.snapshot, lease, 111))
            .await
            .unwrap_err()
            .code,
        ErrorCode::LeaseLost
    );
    assert!(!restored.capabilities().durable);
    assert!(!restored.capabilities().cross_process_leases);
}

#[tokio::test]
async fn released_leases_keep_their_fencing_counter_after_restoration() {
    let store = MemoryStateStore::new();
    store
        .admit(
            &scope(),
            admission("run", "request", "session", "input", "1").await,
        )
        .await
        .unwrap();
    let first = store
        .acquire_lease(&scope(), &id("run"), &id("worker"), 1, 100)
        .await
        .unwrap();
    store
        .release_lease(&scope(), &id("run"), &first, 2)
        .await
        .unwrap();
    let restored = MemoryStateStore::from_checkpoint(store.export_checkpoint(&scope()).unwrap());
    assert!(
        restored
            .check_lease(&scope(), &id("run"), &first, 3)
            .await
            .is_err()
    );
    let second = restored
        .acquire_lease(&scope(), &id("run"), &id("worker"), 3, 100)
        .await
        .unwrap();
    assert!(second.fencing_token > first.fencing_token);
}

#[tokio::test]
async fn historical_wait_and_resume_survive_a_finished_run_and_a_new_session_run() {
    let store = MemoryStateStore::new();
    store
        .admit(
            &scope(),
            admission("run-a", "request-a", "session", "first input", "1").await,
        )
        .await
        .unwrap();
    let lease = store
        .acquire_lease(&scope(), &id("run-a"), &id("worker"), 100, 100)
        .await
        .unwrap();
    let snapshot = store.load(&scope(), &id("run-a")).await.unwrap().snapshot;
    let candidate = ProtectedRecord::new(id("candidate"), 1, json!({"source":"saved selection"}));
    let target = ApprovalTarget::Candidate {
        candidate_ref: candidate.reference().clone(),
        verifier_ref: VersionedRef {
            id: id("verifier"),
            version: id("1"),
        },
    };
    let wait = WaitState {
        wait_id: id("wait"),
        target: WaitTarget::Approval {
            target: target.clone(),
        },
        expires_at_ms: Some(180),
    };
    let wait_record = ProtectedRecord::new(id("old-wait"), 1, serde_json::to_value(&wait).unwrap());
    let mut waiting = prepared(&snapshot, lease.clone(), 101);
    waiting.snapshot.status = RunStatus::Waiting;
    waiting.snapshot.phase = RunPhase::Waiting;
    waiting.snapshot.wait = Some(wait);
    waiting.snapshot.outcome = Some(RunOutcome {
        app_state: None,
        result: OutcomeResult::Waiting {
            wait: waiting.snapshot.wait.clone().unwrap(),
        },
        output: vec![],
        artifacts: vec![],
        usage: waiting.snapshot.usage.clone(),
        checkpoint_revision: waiting.snapshot.revision,
        verification: None,
        unresolved_effects: vec![],
    });
    let prior_outcome = ProtectedRecord::new(
        id("old-outcome"),
        1,
        serde_json::to_value(waiting.snapshot.outcome.as_ref().unwrap()).unwrap(),
    );
    let prior_outcome_ref = prior_outcome.reference().clone();
    waiting.records.push(prior_outcome);
    waiting.records.push(candidate);
    waiting.snapshot.last_event_seq += 1;
    waiting.events.push(event(
        &id("run-a"),
        &id("session"),
        &scope(),
        2,
        RunEventPayload::RunWaiting {
            outcome_ref: Some(prior_outcome_ref.clone()),
            wait_ref: wait_record.reference().clone(),
        },
    ));
    waiting.records.push(wait_record);
    waiting.events[0].timestamp_ms = 101;
    let waiting = store.commit(&scope(), &id("run-a"), waiting).await.unwrap();
    let command = ResumeCommand {
        run_id: id("run-a"),
        expected_revision: waiting.snapshot.revision,
        command_id: id("answer"),
        action: ResumeAction::Approve {
            wait_id: id("wait"),
            target,
        },
    };
    let command_record = ProtectedRecord::new(
        id("old-command"),
        1,
        serde_json::to_value(&command).unwrap(),
    );
    let mut resumed = prepared(&waiting.snapshot, lease.clone(), 102);
    resumed.snapshot.status = RunStatus::Running;
    resumed.snapshot.wait = None;
    resumed.snapshot.outcome = None;
    resumed.snapshot.timing.last_observed_at_ms = 102;
    resumed.snapshot.usage.elapsed_ms = (102 - resumed.snapshot.timing.started_at_ms) as u64;
    resumed.snapshot.resume_receipts.push(ResumeReceipt {
        command: command.clone(),
        command_ref: command_record.reference().clone(),
        accepted_revision: resumed.snapshot.revision,
        previous_segment_start_revision: 0,
        previous_outcome_ref: prior_outcome_ref,
        previous_last_event_seq: waiting.snapshot.last_event_seq,
        actor_ref: id("reviewer"),
        capability_grant_ref: id("reviewer-grant"),
        expired: false,
    });
    resumed.snapshot.last_event_seq += 1;
    resumed.events.push(event(
        &id("run-a"),
        &id("session"),
        &scope(),
        3,
        RunEventPayload::RunResumed {
            command_ref: command_record.reference().clone(),
        },
    ));
    resumed.events[0].timestamp_ms = 102;
    resumed.records.push(command_record);
    let resumed = store.commit(&scope(), &id("run-a"), resumed).await.unwrap();
    store
        .commit(
            &scope(),
            &id("run-a"),
            finished(&resumed.snapshot, lease, 103),
        )
        .await
        .unwrap();
    let mut next = admission("run-b", "request-b", "session", "next input", "2").await;
    next.messages[0].sequence = 2.try_into().unwrap();
    store.admit(&scope(), next).await.unwrap();
    let image = serde_json::to_value(store.export_checkpoint(&scope()).unwrap()).unwrap();
    let restored = restore_json(&image, &scope()).unwrap();
    let old = restored.load(&scope(), &id("run-a")).await.unwrap();
    assert_eq!(old.snapshot.status, RunStatus::Succeeded);
    assert!(old.snapshot.wait.is_none());
    assert_eq!(old.session.active_run_id, Some(id("run-b")));
    assert_eq!(old.messages.len(), 2);
    let events = restored
        .read_events(&scope(), &id("run-a"), 0, 10)
        .await
        .unwrap();
    assert_eq!(events.events.len(), 4);
    assert!(matches!(
        events.events[1].payload,
        RunEventPayload::RunWaiting { .. }
    ));
    assert!(matches!(
        events.events[2].payload,
        RunEventPayload::RunResumed { .. }
    ));

    for fault in 0..3 {
        let mut corrupted = image.clone();
        let receipts = &mut corrupted["runs"][0]["snapshot"]["resume_receipts"];
        match fault {
            0 => receipts[0]["command"]["command_id"] = json!("changed command"),
            1 => receipts[0]["previous_segment_start_revision"] = json!(999),
            2 => {
                let duplicate = receipts[0].clone();
                receipts.as_array_mut().unwrap().push(duplicate);
            }
            _ => unreachable!(),
        }
        assert!(
            restore_json(&corrupted, &scope()).is_err(),
            "resume receipt fault {fault}"
        );
    }

    // An active run cannot precede a later completed run in the same transcript.
    let mut reversed = image;
    let messages = reversed["sessions"][0]["messages"].as_array_mut().unwrap();
    messages.swap(0, 1);
    messages[0]["sequence"] = json!(1);
    messages[1]["sequence"] = json!(2);
    assert_eq!(
        restore_json(&reversed, &scope()).err().unwrap().code,
        ErrorCode::InvalidSnapshot
    );
}

#[tokio::test]
async fn structural_corruption_is_rejected_even_with_a_recomputed_outer_digest() {
    let store = MemoryStateStore::new();
    store
        .admit(
            &scope(),
            admission("run", "request", "session", "input", "1").await,
        )
        .await
        .unwrap();
    let lease = store
        .acquire_lease(&scope(), &id("run"), &id("worker"), 100, 20)
        .await
        .unwrap();
    let original = serde_json::to_value(store.export_checkpoint(&scope()).unwrap()).unwrap();
    let mut mutations = Vec::new();
    for collection in ["sessions", "runs", "records"] {
        let mut value = original.clone();
        let duplicate = value[collection][0].clone();
        value[collection].as_array_mut().unwrap().push(duplicate);
        mutations.push(value);
    }
    let paths = [
        (
            "/runs/0/snapshot/scope/workspace_id",
            json!("different-workspace"),
        ),
        (
            "/sessions/0/snapshot/scope/tenant_id",
            json!("different-tenant"),
        ),
        ("/sessions/0/snapshot/active_run_id", json!("missing-run")),
        ("/sessions/0/snapshot/transcript_revision", json!(2)),
        ("/sessions/0/messages/0/run_id", json!("missing-run")),
        ("/runs/0/events/0/seq", json!(2)),
        ("/runs/0/events/0/run_id", json!("missing-run")),
        (
            "/runs/0/lease/fencing_token",
            json!(lease.fencing_token + 1),
        ),
        ("/runs/0/last_fencing_token", json!(0)),
        (
            "/records/0/value",
            json!({"changed":"without updating record digest"}),
        ),
    ];
    for (path, replacement) in paths {
        let mut value = original.clone();
        *value.pointer_mut(path).unwrap() = replacement;
        mutations.push(value);
    }
    for mutation in mutations {
        assert!(restore_json(&mutation, &scope()).is_err());
    }
    let restored = restore_json(&original, &scope()).unwrap();
    assert_eq!(
        restored
            .load(&scope(), &id("run"))
            .await
            .unwrap()
            .snapshot
            .run_id,
        id("run")
    );
}

#[tokio::test]
async fn version_scope_and_trusted_digest_are_independent_restore_guards() {
    let store = MemoryStateStore::new();
    store
        .admit(
            &scope(),
            admission("run", "request", "session", "input", "1").await,
        )
        .await
        .unwrap();
    let checkpoint = store.export_checkpoint(&scope()).unwrap();
    let json = serde_json::to_string(&checkpoint).unwrap();
    let mut foreign = scope();
    foreign.user_id = Some(id("another-user"));
    assert_eq!(
        StateStoreCheckpoint::from_json(&json, &foreign, &checkpoint.digest())
            .unwrap_err()
            .code,
        ErrorCode::AccessDenied
    );
    assert!(store.export_checkpoint(&foreign).is_err());
    assert!(
        StateStoreCheckpoint::from_json(&json, &scope(), &canonical_digest(&json!("wrong digest")))
            .is_err()
    );
    let mut unknown: Value = serde_json::from_str(&json).unwrap();
    unknown["schema_version"] = json!("wickle.state-store.v99");
    assert_eq!(
        StateStoreCheckpoint::from_json(
            &unknown.to_string(),
            &scope(),
            &canonical_digest(&unknown)
        )
        .unwrap_err()
        .code,
        ErrorCode::UnsupportedSchemaVersion
    );
}

#[tokio::test]
async fn checkpoint_delta_replays_committed_state_and_folds_into_the_existing_index() {
    let owner = scope();
    let store = MemoryStateStore::new();
    let mut base_input = admission("base", "base-request", "base-session", "base", "1").await;
    base_input.records.push(ProtectedRecord::new(
        id("base-private"),
        1,
        json!({"z": [1.0, -0.0, {"β": true, "a": null}]}),
    ));
    store.admit(&owner, base_input).await.unwrap();
    let mut previous = store.export_checkpoint(&owner).unwrap();
    let (index, mut records) = previous.clone().split_records().unwrap();
    let mut deltas = Vec::new();
    let mut encoded = Vec::new();

    // Exercise overlapping histories with seeded operation input. Compare the
    // replayed checkpoint to the live validated store after every write.
    let mut seed = 0x71be6951_u32;
    for step in 0..16 {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let run_id = format!("run-{step}");
        let session_id = format!("session-{step}");
        let input = admission(&run_id, &run_id, &session_id, "new request", "1").await;
        let run_id = id(&run_id);
        store.admit(&owner, input).await.unwrap();
        save_delta(&store, &owner, &mut previous, &mut encoded, &mut records);

        let lease = store
            .acquire_lease(&owner, &run_id, &id("worker"), 100, 50)
            .await
            .unwrap();
        save_delta(&store, &owner, &mut previous, &mut encoded, &mut records);
        let snapshot = store.load(&owner, &run_id).await.unwrap().snapshot;
        let mut transition = prepared(&snapshot, lease.clone(), 101);
        transition.records.push(ProtectedRecord::new(
            id(&format!("private-{step}")),
            1,
            json!({"seed": seed, "unicode": "약속"}),
        ));
        store.commit(&owner, &run_id, transition).await.unwrap();
        save_delta(&store, &owner, &mut previous, &mut encoded, &mut records);
        if seed % 2 == 0 {
            let snapshot = store.load(&owner, &run_id).await.unwrap().snapshot;
            store
                .commit(&owner, &run_id, finished(&snapshot, lease, 102))
                .await
                .unwrap();
            save_delta(&store, &owner, &mut previous, &mut encoded, &mut records);
            store
                .submit_control_command(
                    &owner,
                    &run_id,
                    ControlCommand {
                        command_id: id("terminal-expire"),
                        principal_ref: id("reviewer"),
                        action: ControlAction::Expire,
                    },
                )
                .await
                .unwrap();
        } else {
            store
                .release_lease(&owner, &run_id, &lease, 102)
                .await
                .unwrap();
        }
        save_delta(&store, &owner, &mut previous, &mut encoded, &mut records);
    }

    for (json, digest, expected, record_count) in encoded {
        deltas.push((json, digest));
        let staged = deltas
            .iter()
            .map(|(json, digest)| CheckpointDelta::from_json(json, &owner, digest).unwrap())
            .collect();
        let restored = CheckpointRecordIndex::from_json(index.as_json(), &owner, index.digest())
            .unwrap()
            .restore_with_deltas(records[..record_count].to_vec(), staged)
            .unwrap();
        assert_eq!(restored.digest(), expected);
    }
    let (folded, folded_records) = previous.clone().split_records().unwrap();
    assert_eq!(
        folded.restore(folded_records).unwrap().digest(),
        previous.digest()
    );
}

fn save_delta(
    store: &MemoryStateStore,
    owner: &Scope,
    previous: &mut StateStoreCheckpoint,
    output: &mut Vec<(String, JsonDigest, JsonDigest, usize)>,
    records: &mut Vec<ProtectedRecord>,
) {
    let next = store.export_checkpoint(owner).unwrap();
    let (delta, added) = next.delta_since(previous).unwrap();
    records.extend(added);
    output.push((
        delta.as_json().to_owned(),
        delta.digest().clone(),
        next.digest(),
        records.len(),
    ));
    *previous = next;
}

#[tokio::test]
async fn checkpoint_delta_rejects_missing_records_and_wrong_replay_position() {
    let owner = scope();
    let store = MemoryStateStore::new();
    store
        .admit(
            &owner,
            admission("run", "request", "session", "start", "1").await,
        )
        .await
        .unwrap();
    let lease = store
        .acquire_lease(&owner, &id("run"), &id("worker"), 100, 50)
        .await
        .unwrap();
    let before = store.export_checkpoint(&owner).unwrap();
    let snapshot = store.load(&owner, &id("run")).await.unwrap().snapshot;
    let mut update = prepared(&snapshot, lease, 101);
    update.records.push(ProtectedRecord::new(
        id("record-added"),
        1,
        json!("private"),
    ));
    store.commit(&owner, &id("run"), update).await.unwrap();
    let after = store.export_checkpoint(&owner).unwrap();

    let (delta, added) = after.delta_since(&before).unwrap();
    let (index, base_records) = before.split_records().unwrap();
    let decode_index =
        || CheckpointRecordIndex::from_json(index.as_json(), &owner, index.digest()).unwrap();
    let decode_delta =
        || CheckpointDelta::from_json(delta.as_json(), &owner, delta.digest()).unwrap();
    assert_eq!(
        decode_index()
            .restore_with_deltas(base_records.clone(), vec![decode_delta()])
            .unwrap_err()
            .code,
        ErrorCode::InvalidSnapshot,
    );
    let mut malformed: Value = serde_json::from_str(delta.as_json()).unwrap();
    malformed["runs"][0]["events"]["start"] = json!(100);
    assert!(CheckpointDelta::from_json(&malformed.to_string(), &owner, delta.digest()).is_err());
    let malformed = CheckpointDelta::from_json(
        &malformed.to_string(),
        &owner,
        &canonical_digest(&malformed),
    )
    .unwrap();
    let all_records = base_records.into_iter().chain(added).collect();
    assert_eq!(
        decode_index()
            .restore_with_deltas(all_records, vec![malformed])
            .unwrap_err()
            .code,
        ErrorCode::InvalidSnapshot,
    );
}

#[tokio::test]
async fn checkpoint_delta_upgrades_a_legacy_base_and_preserves_its_finished_run() {
    let owner = scope();
    let store = MemoryStateStore::new();
    store
        .admit(
            &owner,
            admission("legacy", "request", "session", "start", "1").await,
        )
        .await
        .unwrap();
    let lease = store
        .acquire_lease(&owner, &id("legacy"), &id("worker"), 100, 50)
        .await
        .unwrap();
    let snapshot = store.load(&owner, &id("legacy")).await.unwrap().snapshot;
    store
        .commit(&owner, &id("legacy"), finished(&snapshot, lease, 101))
        .await
        .unwrap();

    let mut legacy = serde_json::to_value(store.export_checkpoint(&owner).unwrap()).unwrap();
    legacy["schema_version"] = json!("wickle.state-store.v1");
    legacy.as_object_mut().unwrap().remove("executions");
    let previous =
        StateStoreCheckpoint::from_json(&legacy.to_string(), &owner, &canonical_digest(&legacy))
            .unwrap();
    let (legacy_index, legacy_records) = previous.clone().split_records().unwrap();
    let (no_change, _) = previous.delta_since(&previous).unwrap();
    let mut malformed: Value = serde_json::from_str(no_change.as_json()).unwrap();
    malformed["legacy_runs"] = json!(["nonexistent"]);
    let wrong_legacy = CheckpointDelta::from_json(
        &malformed.to_string(),
        &owner,
        &canonical_digest(&malformed),
    )
    .unwrap();
    assert_eq!(
        legacy_index
            .restore_with_deltas(legacy_records, vec![wrong_legacy])
            .unwrap_err()
            .code,
        ErrorCode::InvalidSnapshot,
    );
    let store = MemoryStateStore::from_checkpoint(previous.clone());
    let mut input = admission("new", "new-request", "session", "continue", "1").await;
    input.messages[0].sequence = 2.try_into().unwrap();
    store.admit(&owner, input).await.unwrap();
    let expected = store.export_checkpoint(&owner).unwrap();
    let (change, added) = expected.delta_since(&previous).unwrap();
    let (index, base_records) = previous.split_records().unwrap();
    let checkpoint = index
        .restore_with_deltas(
            base_records.into_iter().chain(added).collect(),
            vec![change],
        )
        .unwrap();
    assert_eq!(checkpoint.digest(), expected.digest());
    let store = MemoryStateStore::from_checkpoint(checkpoint);
    assert_eq!(
        store
            .load(&owner, &id("legacy"))
            .await
            .unwrap()
            .snapshot
            .status,
        RunStatus::Succeeded
    );
    assert_eq!(
        store
            .load(&owner, &id("new"))
            .await
            .unwrap()
            .snapshot
            .status,
        RunStatus::Running
    );
}

#[tokio::test]
#[ignore = "Run explicitly to measure checkpoint change creation"]
async fn checkpoint_delta_creation_cost_at_different_record_counts() {
    use std::{hint::black_box, time::Instant};

    let mut timings = Vec::new();
    for count in [10_000, 100_000] {
        let owner = scope();
        let store = MemoryStateStore::new();
        let mut input = admission("run", "request", "session", "start", "1").await;
        let body = "payload".repeat(1000);
        input.records.extend(
            (0..count).map(|index| {
                ProtectedRecord::new(id(&format!("history-{index:06}")), 1, json!(body))
            }),
        );
        store.admit(&owner, input).await.unwrap();
        let lease = store
            .acquire_lease(&owner, &id("run"), &id("worker"), 100, 50)
            .await
            .unwrap();
        let before = store.export_checkpoint(&owner).unwrap();
        let snapshot = store.load(&owner, &id("run")).await.unwrap().snapshot;
        let mut update = prepared(&snapshot, lease, 101);
        update.records.push(ProtectedRecord::new(
            id("history-added"),
            1,
            json!("new record"),
        ));
        store.commit(&owner, &id("run"), update).await.unwrap();
        let after = store.export_checkpoint(&owner).unwrap();

        let mut samples = Vec::new();
        for _ in 0..9 {
            let start = Instant::now();
            for _ in 0..256 {
                black_box(after.delta_since(&before).unwrap());
            }
            samples.push(start.elapsed().as_nanos() / 256);
        }
        samples.sort_unstable();
        println!(
            "records={count} median_ns={} added_records={}",
            samples[4],
            after.delta_since(&before).unwrap().1.len()
        );
        timings.push(samples[4]);
    }
    assert!(
        timings[1] <= 2 * timings[0],
        "delta creation took {timings:?} ns"
    );
}

#[tokio::test]
async fn checkpoint_delta_rejects_a_noncanonical_base_with_consistent_digests() {
    let owner = scope();
    let store = MemoryStateStore::new();
    for run in ["a", "b"] {
        store
            .admit(&owner, admission(run, run, run, "start", "1").await)
            .await
            .unwrap();
    }
    let base = store.export_checkpoint(&owner).unwrap();
    let mut reordered = serde_json::to_value(&base).unwrap();
    reordered["sessions"].as_array_mut().unwrap().swap(0, 1);

    let (index, records) = base.clone().split_records().unwrap();
    let mut changed_index: Value = serde_json::from_str(index.as_json()).unwrap();
    changed_index["checkpoint"]["sessions"]
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    changed_index["complete_digest"] = serde_json::to_value(canonical_digest(&reordered)).unwrap();
    let decode = || {
        CheckpointRecordIndex::from_json(
            &changed_index.to_string(),
            &owner,
            &canonical_digest(&changed_index),
        )
        .unwrap()
    };
    assert_eq!(
        decode().restore(records.clone()).unwrap_err().code,
        ErrorCode::InvalidSnapshot
    );

    store
        .acquire_lease(&owner, &id("a"), &id("worker"), 100, 50)
        .await
        .unwrap();
    let update = store
        .export_checkpoint(&owner)
        .unwrap()
        .delta_since(&base)
        .unwrap()
        .0;
    assert_eq!(
        decode()
            .restore_with_deltas(records, vec![update])
            .unwrap_err()
            .code,
        ErrorCode::InvalidSnapshot,
    );
}

#[tokio::test]
async fn scoped_lease_hydration_preserves_other_runs_and_rejects_wrong_identity() {
    let store = MemoryStateStore::new();
    let owner = scope();
    for run in ["a", "b"] {
        store
            .admit(&owner, admission(run, run, run, "start", "1").await)
            .await
            .unwrap();
        store
            .acquire_lease(&owner, &id(run), &id("worker"), 100, 50)
            .await
            .unwrap();
    }
    let a = id("a");
    let b = id("b");
    let untouched = store.export_run_lease_state(&owner, &b).unwrap().unwrap();
    let mut update = store.export_run_lease_state(&owner, &a).unwrap().unwrap();
    update.lease.as_mut().unwrap().expires_at_ms = 125;
    let mut working = MemoryStateStore::from_checkpoint(store.export_checkpoint(&owner).unwrap());
    working
        .hydrate_run_lease_state(&owner, &a, Some(&update))
        .unwrap();
    assert_eq!(
        working.export_run_lease_state(&owner, &a).unwrap(),
        Some(update.clone())
    );
    assert_eq!(
        working.export_run_lease_state(&owner, &b).unwrap(),
        Some(untouched.clone())
    );

    assert_eq!(
        working
            .hydrate_run_lease_state(&owner, &a, Some(&untouched))
            .unwrap_err()
            .code,
        ErrorCode::InvalidSnapshot,
    );
    assert_eq!(
        working
            .hydrate_run_lease_state(&owner, &a, None)
            .unwrap_err()
            .code,
        ErrorCode::InvalidSnapshot,
    );
    assert_eq!(
        working.export_run_lease_state(&owner, &a).unwrap(),
        Some(update)
    );
    assert!(
        working
            .export_run_lease_state(&owner, &id("absent"))
            .unwrap()
            .is_none()
    );
    working
        .hydrate_run_lease_state(&owner, &id("absent"), None)
        .unwrap();
}
