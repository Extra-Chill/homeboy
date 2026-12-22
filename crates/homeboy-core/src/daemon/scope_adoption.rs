//! Recovery of jobs whose own daemon scope has no daemon left (#20974).
//!
//! Every daemon of one Unix user shares one ledger, and each recovers only its
//! own scope. A service-managed daemon also makes every other start on that
//! store refuse, so when another scope's daemon stops with jobs active, no
//! successor for that scope can ever start. The managed daemon then adopts
//! those jobs into its own scope and runs its normal dead-generation recovery.
//!
//! Only a scope whose daemon is proven gone is adopted. Anything short of that
//! proof leaves the scope untouched until a later pass.

use std::path::Path;

use super::*;
use crate::api_jobs::DaemonScope;

/// Adopt and recover the active jobs of every dead foreign scope.
pub(super) fn recover_dead_scopes(job_store: &JobStore) -> Result<()> {
    let Some(lease_id) = job_store.daemon_lease_id() else {
        return Ok(());
    };
    let mut first_error = None;
    let mut adopted = Vec::new();
    for scope in job_store.foreign_active_scopes() {
        match adopt_scope(job_store, &scope) {
            Ok(jobs) => adopted.extend(jobs),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    if !adopted.is_empty() {
        for result in [
            recover_dead_generations(job_store, lease_id).map(|_| ()),
            job_store.reconcile_controller_completions(),
            job_store.deliver_pending_step_terminals(),
        ] {
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        // Only the adopted jobs: this daemon's own are already supervised.
        for job_id in adopted {
            recover_controller_job(job_store, job_id);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Move a dead scope's active jobs into this daemon's scope. The scope's owner
/// lock stays held throughout, so no daemon can start there meanwhile.
fn adopt_scope(job_store: &JobStore, scope: &DaemonScope) -> Result<Vec<Uuid>> {
    let state_dir = Path::new(scope.as_str());
    let Some(_owner_lock) = prove_daemon_gone(state_dir) else {
        return Ok(Vec::new());
    };
    let adopted = job_store.adopt_scope_jobs(scope)?;
    let stopped_lease =
        read_termination_evidence_at(&paths::daemon_termination_file_in_dir(state_dir))
            .ok()
            .flatten()
            .filter(|evidence| evidence.stop_requested)
            .and_then(|evidence| evidence.lease_id);
    if let Some(stopped_lease) = stopped_lease {
        job_store.rearm_recovery_after_requested_stop(&stopped_lease)?;
    }
    Ok(adopted)
}

/// The scope's owner lock, taken as proof that no daemon serves it. `None`
/// when its daemon is live, starting, restarted by a service manager, or when
/// the evidence cannot be read. A missing lock file proves nothing: a daemon
/// whose state directory was removed may still be running.
fn prove_daemon_gone(state_dir: &Path) -> Option<DaemonOwnerLock> {
    if !state_dir.is_absolute()
        || !state_dir.join(DAEMON_OWNER_LOCK_FILE).is_file()
        || service_manager::manager_restarts(state_dir)
    {
        return None;
    }
    let owner_lock = try_acquire_daemon_owner_lock_at(&state_dir.join("state.json"))
        .ok()
        .flatten()?;
    (!store_peers::peer_may_serve(state_dir)).then_some(owner_lock)
}
