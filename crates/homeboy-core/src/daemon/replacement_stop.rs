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
//!
//! A step's launch is the one moment a successor cannot take over: its child
//! may exist before its identity is recorded (#21071). [`begin_step_spawn`]
//! and [`mark_lease_stopping`] take the same lock, so every launch either
//! starts before the stop, which waits for it, or is refused and left to the
//! successor.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Instant;

use crate::api_jobs::JobHandle;

struct Leases {
    stopping: BTreeSet<String>,
    /// The lease of each step launch in flight, one entry per launch.
    spawning: Vec<String>,
}

static LEASES: Mutex<Leases> = Mutex::new(Leases {
    stopping: BTreeSet::new(),
    spawning: Vec::new(),
});
static STEP_SPAWN_ENDED: Condvar = Condvar::new();

fn leases() -> MutexGuard<'static, Leases> {
    LEASES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Record that the daemon serving `lease_id` was asked to stop. No step
/// launch begins under the lease from here on.
pub(crate) fn mark_lease_stopping(lease_id: &str) {
    leases().stopping.insert(lease_id.to_string());
}

#[cfg(test)]
pub(crate) fn clear_lease_stopping(lease_id: &str) {
    leases().stopping.remove(lease_id);
}

/// Whether the daemon that supervises `job` is stopping.
pub(crate) fn supervising_daemon_stopping(job: &JobHandle) -> bool {
    job.store()
        .daemon_lease_id()
        .is_some_and(|lease_id| leases().stopping.contains(lease_id))
}

/// A step launch in flight. Held from before the step's `Spawning` checkpoint
/// until its child is recorded or the launch fails; dropping it ends it.
pub(crate) struct StepSpawn {
    lease_id: String,
}

/// Begin launching `job`'s child, or `None` when its daemon is stopping and
/// the launch belongs to the successor.
pub(crate) fn begin_step_spawn(job: &JobHandle) -> Option<StepSpawn> {
    // A store without a lease has no daemon that could stop.
    let lease_id = job
        .store()
        .daemon_lease_id()
        .unwrap_or_default()
        .to_string();
    let mut leases = leases();
    if leases.stopping.contains(&lease_id) {
        return None;
    }
    leases.spawning.push(lease_id.clone());
    Some(StepSpawn { lease_id })
}

impl Drop for StepSpawn {
    fn drop(&mut self) {
        let mut leases = leases();
        if let Some(index) = leases.spawning.iter().position(|id| *id == self.lease_id) {
            leases.spawning.swap_remove(index);
        }
        STEP_SPAWN_ENDED.notify_all();
    }
}

/// Wait until no step launch is in flight under the stopping `lease_id`, or
/// `deadline` passes. Returns whether every launch ended.
pub(crate) fn wait_for_step_spawns(lease_id: &str, deadline: Instant) -> bool {
    let mut leases = leases();
    let mut reported = false;
    while leases.spawning.iter().any(|id| id == lease_id) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        if !reported {
            eprintln!("homeboy daemon: stop is waiting for a starting step to record its child");
            reported = true;
        }
        leases = STEP_SPAWN_ENDED
            .wait_timeout(leases, remaining)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0;
    }
    true
}

/// Whether a supervisor may stop `job`'s work for cancellation now. The one
/// answer every supervisor loop asks before it signals a child.
pub(crate) fn cancellation_actionable(job: &JobHandle) -> bool {
    !supervising_daemon_stopping(job) && job.is_cancelled()
}
