//! Typed lease metadata for trusted external state-store adapters.
use super::*;

/// Lease ownership associated with one validated Run checkpoint.
///
/// This is storage metadata, not an authorization grant. Hosts must persist
/// ownership/status changes atomically with their full checkpoint and use their
/// current authoritative lease for all fencing checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLeaseState {
    /// Run within the exported namespace.
    pub run_id: Id,
    /// Status from the validated business checkpoint.
    pub status: RunStatus,
    /// Last issued fencing generation, retained after lease release.
    pub last_fencing_token: u64,
    /// Current ownership, including its store-issued expiry.
    pub lease: Option<RunLease>,
}

impl MemoryStateStore {
    /// Export only lease metadata from a validated namespace.
    ///
    /// No transcript, protected record or business snapshot is returned.
    pub fn export_lease_states(&self, scope: &Scope) -> Result<Vec<RunLeaseState>, ContractError> {
        let scopes = self.lock()?;
        let state = namespace(&scopes, scope)?;
        Ok(state
            .runs
            .iter()
            .map(|(run_id, run)| lease_state(run_id, run))
            .collect())
    }

    /// Export only one run's lease metadata for a trusted storage adapter.
    /// An absent run has no lease row.
    pub fn export_run_lease_state(
        &self,
        scope: &Scope,
        run_id: &Id,
    ) -> Result<Option<RunLeaseState>, ContractError> {
        let scopes = self.lock()?;
        Ok(scopes
            .get(&scope_key(scope))
            .and_then(|state| state.runs.get(run_id))
            .map(|run| lease_state(run_id, run)))
    }

    /// Apply the authoritative expiry for one run to a private working store.
    /// The identity and presence of the corresponding run must match.
    pub fn hydrate_run_lease_state(
        &mut self,
        scope: &Scope,
        run_id: &Id,
        authoritative: Option<&RunLeaseState>,
    ) -> Result<(), ContractError> {
        let mut scopes = self.lock()?;
        let run = scopes
            .get_mut(&scope_key(scope))
            .and_then(|state| state.runs.get_mut(run_id));
        match (run, authoritative) {
            (None, None) => Ok(()),
            (Some(run), Some(entry)) if &entry.run_id == run_id => {
                validate_lease_identity(scope, run, entry)?;
                run.lease = entry.lease.clone();
                Ok(())
            }
            _ => Err(error(ErrorCode::InvalidSnapshot, "lease_states.run")),
        }
    }

    /// Hydrate expiries from a trusted adapter's authoritative lease metadata.
    ///
    /// Apply this only to a private working copy, never an immutable shared
    /// cache. The complete Run set, statuses and ownership generations must
    /// match. Apply the exact same-owner expiry, including a shorter TTL; this cannot acquire,
    /// release, take over or resurrect a lease. Validation precedes all changes.
    pub fn hydrate_lease_states(
        &mut self,
        scope: &Scope,
        leases: &[RunLeaseState],
    ) -> Result<(), ContractError> {
        let mut scopes = self.lock()?;
        let state = scopes.get_mut(&scope_key(scope)).ok_or_else(not_found)?;
        if leases.len() != state.runs.len() {
            return Err(error(ErrorCode::InvalidSnapshot, "lease_states.runs"));
        }
        let mut seen = BTreeSet::new();
        for entry in leases {
            if !seen.insert(entry.run_id.clone()) {
                return Err(error(ErrorCode::InvalidSnapshot, "lease_states.duplicate"));
            }
            let run = state
                .runs
                .get(&entry.run_id)
                .ok_or_else(|| error(ErrorCode::InvalidSnapshot, "lease_states.run"))?;
            validate_lease_identity(scope, run, entry)?;
        }
        for entry in leases {
            state
                .runs
                .get_mut(&entry.run_id)
                .expect("validated Run")
                .lease = entry.lease.clone();
        }
        Ok(())
    }
}

fn lease_state(run_id: &Id, run: &RunState) -> RunLeaseState {
    RunLeaseState {
        run_id: run_id.clone(),
        status: run.snapshot.status,
        last_fencing_token: run.last_fencing_token,
        lease: run.lease.clone(),
    }
}

fn validate_lease_identity(
    scope: &Scope,
    run: &RunState,
    entry: &RunLeaseState,
) -> Result<(), ContractError> {
    if entry.status != run.snapshot.status || entry.last_fencing_token != run.last_fencing_token {
        return Err(error(ErrorCode::InvalidSnapshot, "lease_states.identity"));
    }
    match (&run.lease, &entry.lease) {
        (None, None) => Ok(()),
        (Some(current), Some(incoming))
            if !entry.status.is_terminal()
                && incoming.scope == *scope
                && incoming.run_id == entry.run_id
                && incoming.owner == current.owner
                && incoming.fencing_token == current.fencing_token
                && incoming.fencing_token == entry.last_fencing_token =>
        {
            Ok(())
        }
        _ => Err(error(ErrorCode::InvalidSnapshot, "lease_states.ownership")),
    }
}
