//! The Lab gate readiness lane (#20123): `preflight_only` gate jobs probe
//! toolchains without running the gate command, so they are admitted through
//! a few reserved slots instead of the full gate capacity queue.
use serde_json::Value;
use uuid::Uuid;

use super::{JobStore, JobStoreInner, StoredJob};
use crate::error::Result;

/// The admission class the job was dispatched with, recorded by the daemon
/// from [`crate::runner_pressure::ADMISSION_CLASS_ENV`].
pub(super) fn admission_class(stored: &StoredJob) -> Option<&str> {
    stored
        .events
        .iter()
        .filter_map(|event| event.data.as_ref())
        .find_map(|data| data.get("admission_class"))
        .and_then(Value::as_str)
}

/// Whether `stored` is admitted through the readiness lane.
pub(super) fn is_readiness(stored: &StoredJob) -> bool {
    admission_class(stored) == Some(crate::runner_pressure::READINESS_ADMISSION_CLASS)
}

impl JobStore {
    /// Readiness jobs other than `job_id` holding a child on this daemon.
    pub(super) fn active_readiness_jobs(inner: &JobStoreInner, job_id: Uuid) -> usize {
        inner
            .jobs
            .values()
            .filter(|candidate| {
                candidate.job.id != job_id
                    && !candidate.job.status.is_terminal()
                    && candidate.local_child.is_some()
                    && is_readiness(candidate)
            })
            .count()
    }

    /// Whether `job_id` runs in the readiness lane, which holds no gate slot.
    pub(crate) fn is_readiness_job(&self, job_id: Uuid) -> Result<bool> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let stored = self.read_stored_job(&inner, job_id, false)?;
        Ok(is_readiness(&stored))
    }
}
