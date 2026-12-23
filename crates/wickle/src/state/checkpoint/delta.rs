use im::ordmap::DiffItem;

use super::*;

/// Version of a protected checkpoint change.
pub const STATE_STORE_CHECKPOINT_DELTA_VERSION: &str = "wickle.state-store-delta.v1";

/// One privileged change to a scoped checkpoint and its external records.
///
/// The storage host owns sequencing and must persist this object and its
/// new records atomically. Parsing checks the supplied digest, while
/// replay validates the change against its predecessor and full graph.
pub struct CheckpointDelta {
    json: String,
    digest: JsonDigest,
    data: DeltaData,
}

impl fmt::Debug for CheckpointDelta {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CheckpointDelta")
            .field("new_records", &self.data.records.len())
            .field("changed_sessions", &self.data.sessions.len())
            .field("changed_runs", &self.data.runs.len())
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeltaData {
    schema_version: String,
    scope: Scope,
    records: Vec<RecordRef>,
    sessions: Vec<SessionChange>,
    runs: Vec<RunChange>,
    hooks: Vec<HookChange>,
    executions: Vec<crate::ExecutionHistory>,
    legacy_runs: Vec<Id>,
    record_count: usize,
    session_count: usize,
    run_count: usize,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionChange {
    snapshot: SessionSnapshot,
    messages: HistoryChange<Message>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunChange {
    snapshot: RunSnapshot,
    events: HistoryChange<RunEvent>,
    lease: Option<LeaseData>,
    last_fencing_token: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HookChange {
    run_id: Id,
    reports: HistoryChange<crate::HookObservation>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryChange<T> {
    start: Option<usize>,
    items: Vec<T>,
    count: usize,
}

impl<T: Clone> HistoryChange<T> {
    fn between(previous: Option<&AppendHistory<T>>, next: &AppendHistory<T>) -> Self {
        let start = previous.and_then(|previous| {
            (Arc::ptr_eq(&next.version, &previous.version)
                || Weak::ptr_eq(&next.previous, &Arc::downgrade(&previous.version)))
            .then_some(previous.len())
        });
        Self {
            start,
            items: next[start.unwrap_or(0)..].to_vec(),
            count: next.len(),
        }
    }
}

impl CheckpointDelta {
    /// Exact privileged bytes for persistence, never public logging.
    pub fn as_json(&self) -> &str {
        &self.json
    }

    /// Canonical identity of this change, independent of the DB's sequence number.
    pub fn digest(&self) -> &JsonDigest {
        &self.digest
    }

    /// Identities of immutable records introduced by this change.
    pub fn record_refs(&self) -> &[RecordRef] {
        &self.data.records
    }

    /// Decode a stored change using the host's trusted scope and digest.
    pub fn from_json(
        input: &str,
        scope: &Scope,
        expected: &JsonDigest,
    ) -> Result<Self, ContractError> {
        let value = crate::parse_json(input)?;
        if canonical_digest(&value) != *expected {
            return Err(invalid("checkpoint_delta.digest"));
        }
        let data: DeltaData =
            serde_json::from_value(value).map_err(|_| invalid("checkpoint_delta"))?;
        if data.schema_version != STATE_STORE_CHECKPOINT_DELTA_VERSION {
            return Err(error(
                ErrorCode::UnsupportedSchemaVersion,
                "checkpoint_delta.schema_version",
            ));
        }
        if &data.scope != scope {
            return Err(error(ErrorCode::AccessDenied, "checkpoint_delta.scope"));
        }
        Ok(Self {
            json: input.to_owned(),
            digest: expected.clone(),
            data,
        })
    }
}

impl StateStoreCheckpoint {
    /// Compute a change from an earlier checkpoint in the same scope.
    ///
    /// Immutable record revisions and top-level graph entries are append-only.
    /// A changed sequence can supply a suffix when its prior identity matches,
    /// or a replacement when no common prefix is known.
    pub fn delta_since(
        &self,
        previous: &Self,
    ) -> Result<(CheckpointDelta, Vec<ProtectedRecord>), ContractError> {
        check_scope(&previous.scope, &self.scope)?;
        let mut records = Vec::new();
        for difference in previous.state.records.diff(&self.state.records) {
            match difference {
                DiffItem::Add(_, record) => records.push(record.clone()),
                _ => return Err(invalid("checkpoint_delta.immutable_records")),
            }
        }
        let sessions = changes(
            &previous.state.sessions,
            &self.state.sessions,
            |_, old, new| SessionChange {
                snapshot: new.snapshot.clone(),
                messages: HistoryChange::between(old.map(|old| &old.messages), &new.messages),
            },
        )?;
        let runs = changes(&previous.state.runs, &self.state.runs, |_, old, new| {
            RunChange {
                snapshot: new.snapshot.clone(),
                events: HistoryChange::between(old.map(|old| &old.events), &new.events),
                lease: new.lease.as_ref().map(LeaseData::from),
                last_fencing_token: new.last_fencing_token,
            }
        })?;
        let hooks = changes(
            &previous.state.hook_observations,
            &self.state.hook_observations,
            |id, old, new| HookChange {
                run_id: id.clone(),
                reports: HistoryChange::between(old, new),
            },
        )?;
        let executions = changes(
            &previous.state.executions,
            &self.state.executions,
            |_, _, new| new.clone(),
        )?;
        let mut legacy_runs = Vec::new();
        for difference in previous.state.legacy_runs.diff(&self.state.legacy_runs) {
            match difference {
                im::ordset::DiffItem::Add(id) => legacy_runs.push(id.clone()),
                _ => {
                    return Err(invalid("checkpoint_delta.legacy_runs"));
                }
            }
        }

        let data = DeltaData {
            schema_version: STATE_STORE_CHECKPOINT_DELTA_VERSION.to_owned(),
            scope: self.scope.clone(),
            records: records
                .iter()
                .map(|record| record.reference().clone())
                .collect(),
            sessions,
            runs,
            hooks,
            executions,
            legacy_runs,
            record_count: self.state.records.len(),
            session_count: self.state.sessions.len(),
            run_count: self.state.runs.len(),
        };
        let value =
            serde_json::to_value(&data).map_err(|_| invalid("checkpoint_delta.serialization"))?;
        let digest = canonical_digest(&value);
        let json =
            serde_json::to_string(&value).map_err(|_| invalid("checkpoint_delta.serialization"))?;
        Ok((CheckpointDelta { json, digest, data }, records))
    }
}

fn changes<K: Ord + Clone, V: Clone, T>(
    previous: &OrdMap<K, Shared<V>>,
    next: &OrdMap<K, Shared<V>>,
    change: impl Fn(&K, Option<&V>, &V) -> T,
) -> Result<Vec<T>, ContractError> {
    previous
        .diff(next)
        .map(|difference| match difference {
            DiffItem::Add(id, new) => Ok(change(id, None, new)),
            DiffItem::Update {
                old: (_, old),
                new: (id, new),
            } => Ok(change(id, Some(old), new)),
            DiffItem::Remove(..) => Err(invalid("checkpoint_delta.removed_entry")),
        })
        .collect()
}

impl CheckpointRecordIndex {
    /// Replay verified, ordered deltas on this base and validate the full
    /// resulting graph once. The host supplies exactly the records referenced
    /// by the base and those introduced by the changes.
    pub fn restore_with_deltas(
        self,
        records: Vec<ProtectedRecord>,
        deltas: Vec<CheckpointDelta>,
    ) -> Result<StateStoreCheckpoint, ContractError> {
        if deltas.is_empty() {
            return self.restore(records);
        }
        let RecordIndexData {
            checkpoint: mut base,
            records: base_refs,
            complete_digest,
            ..
        } = self.data;
        validate_base_order(&base)?;
        let mut available = BTreeMap::new();
        for record in records {
            if available
                .insert(record_key(record.reference()), record)
                .is_some()
            {
                return Err(invalid("checkpoint_delta.duplicate_record"));
            }
        }

        let mut base_records = Vec::with_capacity(base_refs.len());
        for reference in base_refs {
            base_records.push(take_record(&mut available, reference)?);
        }
        if digest_canonical(&CheckpointBase {
            metadata: &base,
            records: &base_records,
        }) != complete_digest
        {
            return Err(invalid("record_index.complete_digest"));
        }

        let mut sessions: BTreeMap<_, _> = base
            .sessions
            .drain(..)
            .map(|session| (session.snapshot.session_id.clone(), session))
            .collect();
        let mut runs: BTreeMap<_, _> = base
            .runs
            .drain(..)
            .map(|run| (run.snapshot.run_id.clone(), run))
            .collect();
        let mut executions: BTreeMap<_, _> = base
            .executions
            .drain(..)
            .map(|execution| (execution.run_id.clone(), execution))
            .collect();
        let mut hooks = BTreeMap::<_, Vec<_>>::new();
        for report in base.hook_observations.drain(..) {
            hooks.entry(report.run_id.clone()).or_default().push(report);
        }
        let mut legacy: BTreeSet<_> = base.legacy_runs.drain(..).collect();
        if base.schema_version == LEGACY_CHECKPOINT_VERSION {
            legacy.extend(runs.keys().cloned());
        }
        let mut records: BTreeMap<_, _> = base_records
            .into_iter()
            .map(|record| (record_key(&record.reference), record))
            .collect();

        for delta in deltas {
            let data = delta.data;
            check_scope(&base.scope, &data.scope)?;
            for reference in data.records {
                let key = record_key(&reference);
                if records.contains_key(&key) {
                    return Err(invalid("checkpoint_delta.duplicate_record"));
                }
                records.insert(key, take_record(&mut available, reference)?);
            }
            let mut changed = BTreeSet::new();
            for session in data.sessions {
                check_scope(&base.scope, &session.snapshot.scope)?;
                if !changed.insert(session.snapshot.session_id.clone()) {
                    return Err(invalid("checkpoint_delta.duplicate_session"));
                }
                let id = session.snapshot.session_id.clone();
                let previous = sessions.remove(&id).map(|value| value.messages);
                sessions.insert(
                    id,
                    SessionData {
                        snapshot: session.snapshot,
                        messages: session.messages.apply(previous)?,
                    },
                );
            }
            changed.clear();
            for run in data.runs {
                check_scope(&base.scope, &run.snapshot.scope)?;
                if !changed.insert(run.snapshot.run_id.clone()) {
                    return Err(invalid("checkpoint_delta.duplicate_run"));
                }
                let id = run.snapshot.run_id.clone();
                let previous = runs.remove(&id).map(|value| value.events);
                runs.insert(
                    id,
                    RunData {
                        snapshot: run.snapshot,
                        events: run.events.apply(previous)?,
                        lease: run.lease,
                        last_fencing_token: run.last_fencing_token,
                    },
                );
            }
            changed.clear();
            for hook in data.hooks {
                if !changed.insert(hook.run_id.clone()) {
                    return Err(invalid("checkpoint_delta.duplicate_hook_run"));
                }
                if hook
                    .reports
                    .items
                    .iter()
                    .any(|report| report.run_id != hook.run_id)
                {
                    return Err(invalid("checkpoint_delta.hook_run"));
                }
                let previous = hooks.remove(&hook.run_id);
                hooks.insert(hook.run_id, hook.reports.apply(previous)?);
            }
            changed.clear();
            for execution in data.executions {
                if !changed.insert(execution.run_id.clone()) {
                    return Err(invalid("checkpoint_delta.duplicate_execution"));
                }
                executions.insert(execution.run_id.clone(), execution);
            }
            if data.legacy_runs.into_iter().any(|id| !legacy.insert(id)) {
                return Err(invalid("checkpoint_delta.legacy_runs"));
            }
            if (records.len(), sessions.len(), runs.len())
                != (data.record_count, data.session_count, data.run_count)
            {
                return Err(invalid("checkpoint_delta.count"));
            }
        }
        if !available.is_empty() {
            return Err(invalid("checkpoint_delta.extra_record"));
        }
        base.schema_version = if executions.is_empty() {
            if !legacy.iter().eq(runs.keys()) {
                return Err(invalid("checkpoint_delta.legacy_runs"));
            }
            LEGACY_CHECKPOINT_VERSION
        } else {
            base.legacy_runs = legacy.into_iter().collect();
            STATE_STORE_CHECKPOINT_VERSION
        }
        .to_owned();
        base.sessions = sessions.into_values().collect();
        base.runs = runs.into_values().collect();
        base.records = records.into_values().collect();
        base.hook_observations = hooks.into_values().flatten().collect();
        base.executions = executions.into_values().collect();
        restore_graph(base)
    }
}

// The legacy restore verifies its digest after normalizing the graph. A log
// replays into that graph before validation, so its base must be in the same
// stable order before checking the digest of the base alone.
fn validate_base_order(base: &CheckpointData) -> Result<(), ContractError> {
    let expected = if base.executions.is_empty() {
        LEGACY_CHECKPOINT_VERSION
    } else {
        STATE_STORE_CHECKPOINT_VERSION
    };
    if base.schema_version != expected
        || (expected == LEGACY_CHECKPOINT_VERSION && !base.legacy_runs.is_empty())
        || base
            .sessions
            .windows(2)
            .any(|pair| pair[0].snapshot.session_id >= pair[1].snapshot.session_id)
        || base
            .runs
            .windows(2)
            .any(|pair| pair[0].snapshot.run_id >= pair[1].snapshot.run_id)
        || base
            .executions
            .windows(2)
            .any(|pair| pair[0].run_id >= pair[1].run_id)
        || base
            .hook_observations
            .windows(2)
            .any(|pair| pair[0].run_id > pair[1].run_id)
        || base.legacy_runs.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err(invalid("checkpoint_delta.base_canonical_form"));
    }
    Ok(())
}

impl<T> HistoryChange<T> {
    fn apply(self, previous: Option<Vec<T>>) -> Result<Vec<T>, ContractError> {
        let mut result = if let Some(start) = self.start {
            let previous = previous.ok_or_else(|| invalid("checkpoint_delta.history_start"))?;
            if previous.len() != start {
                return Err(invalid("checkpoint_delta.history_start"));
            }
            previous
        } else {
            Vec::new()
        };
        result.extend(self.items);
        if result.len() != self.count {
            return Err(invalid("checkpoint_delta.history_count"));
        }
        Ok(result)
    }
}

fn take_record(
    available: &mut BTreeMap<RecordKey, ProtectedRecord>,
    reference: RecordRef,
) -> Result<RecordData, ContractError> {
    let record = available
        .remove(&record_key(&reference))
        .ok_or_else(|| invalid("checkpoint_delta.missing_record"))?;
    if record.reference() != &reference {
        return Err(invalid("checkpoint_delta.record_identity"));
    }
    Ok(RecordData {
        reference,
        value: Arc::unwrap_or_clone(record.value),
    })
}

struct CheckpointBase<'a> {
    metadata: &'a CheckpointData,
    records: &'a [RecordData],
}

impl Serialize for CheckpointBase<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serialize_checkpoint(
            self.metadata,
            &CheckpointBaseRecords(self.records),
            serializer,
        )
    }
}

struct CheckpointBaseRecords<'a>(&'a [RecordData]);

impl Serialize for CheckpointBaseRecords<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Item<'a> {
            reference: CanonicalValue<'a>,
            value: CanonicalValue<'a>,
        }
        let mut records = serializer.serialize_seq(Some(self.0.len()))?;
        for record in self.0 {
            let reference =
                serde_json::to_value(&record.reference).map_err(serde::ser::Error::custom)?;
            records.serialize_element(&Item {
                reference: CanonicalValue(&reference),
                value: CanonicalValue(&record.value),
            })?;
        }
        records.end()
    }
}
