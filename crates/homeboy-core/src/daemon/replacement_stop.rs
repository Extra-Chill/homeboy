//! A daemon that is stopping never signals the work it supervises (#20228).
//!
//! A requested stop (SIGTERM from a service restart, a lifecycle stop, an
//! upgrade replacing the daemon) ends this process, and its successor
//! re-adopts running step children and resumes controller jobs from their
//! checkpoints. Acting on a cancellation observed while stopping, including
//! one a stopping store reports because it can no longer read the job,
//! would kill a process tree the successor was about to re-adopt. So once a
//! lease is stopping, the work it supervises is left untouched and any
//! cancellation is acted on by the successor, which re-reads it from the
//! store.

use std::collections::BTreeSet;
use std::sync::Mutex;

use crate::api_jobs::JobHandle;

static STOPPING_LEASES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Record that the daemon serving `lease_id` was asked to stop.
pub(crate) fn mark_lease_stopping(lease_id: &str) {
    STOPPING_LEASES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(lease_id.to_string());
}

#[cfg(test)]
pub(crate) fn clear_lease_stopping(lease_id: &str) {
    STOPPING_LEASES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(lease_id);
}

/// Whether the daemon that supervises `job` is stopping.
pub(crate) fn supervising_daemon_stopping(job: &JobHandle) -> bool {
    job.store().daemon_lease_id().is_some_and(|lease_id| {
        STOPPING_LEASES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(lease_id)
    })
}

/// Whether a supervisor may stop `job`'s work for cancellation now. The one
/// answer every supervisor loop asks before it signals a child.
pub(crate) fn cancellation_actionable(job: &JobHandle) -> bool {
    !supervising_daemon_stopping(job) && job.is_cancelled()
}
