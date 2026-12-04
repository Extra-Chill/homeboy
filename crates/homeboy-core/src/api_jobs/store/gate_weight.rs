//! Weighted Lab gate admission (#19800): a gate reserves its declared CPU
//! demand on its runner instead of one slot, so concurrent multi-core test
//! suites cannot oversubscribe the runner's CPUs.
use std::collections::HashSet;

use uuid::Uuid;

use super::{JobStatus, JobStore, JobStoreInner, StoredJob};
use crate::lab_capacity::{GateHost, LAB_GATE_CPU_WEIGHT_ENV};

/// CPUs `stored` reserves on a `cpus`-CPU runner; zero for any job that is
/// not a Lab gate declaring its demand or that runs in the readiness lane.
fn reserved_weight(stored: &StoredJob, cpus: usize) -> usize {
    if !crate::lab_capacity::is_gate(&stored.job) || super::readiness_lane::is_readiness(stored) {
        return 0;
    }
    let declared = stored
        .pending_execution_envelope
        .as_ref()
        .and_then(|envelope| envelope.dispatch.as_ref())
        .and_then(|dispatch| dispatch.env.get(LAB_GATE_CPU_WEIGHT_ENV))
        .map(String::as_str);
    crate::lab_capacity::gate_cpu_weight(declared, cpus)
}

fn runner_id(stored: &StoredJob) -> Option<&str> {
    stored
        .local_runner
        .as_ref()
        .map(|runner| runner.runner_id.as_str())
}

impl JobStore {
    /// Workers waiting for admission in this daemon. Snapshot it before taking
    /// the store lock: only these waiters hold a FIFO place.
    pub(super) fn live_admission_waiters(&self) -> HashSet<Uuid> {
        self.live_local_child_workers
            .lock()
            .expect("live local child workers mutex poisoned")
            .clone()
    }

    /// Why gate `job_id` must wait for CPU weight on its runner, or `None`.
    /// The one answer both the visible wait reason and the child reservation
    /// read, so a queued gate never starts while its reason says it waits.
    pub(super) fn weighted_gate_wait(
        inner: &JobStoreInner,
        job_id: Uuid,
        host: &GateHost,
        live_waiters: &HashSet<Uuid>,
    ) -> Option<&'static str> {
        let stored = inner.jobs.get(&job_id)?;
        let weight = reserved_weight(stored, host.cpus);
        if weight == 0 {
            return None;
        }
        let runner = runner_id(stored);
        let peers = || {
            inner
                .jobs
                .values()
                .filter(move |peer| peer.job.id != job_id && runner_id(peer) == runner)
        };
        let admitted_weight = peers()
            .filter(|peer| !peer.job.status.is_terminal() && peer.local_child.is_some())
            .map(|peer| reserved_weight(peer, host.cpus))
            .sum();
        let arrival = (stored.job.created_at_ms, stored.job.id);
        let earlier_waiter = peers().any(|peer| {
            peer.job.status == JobStatus::Queued
                && peer.local_child.is_none()
                && live_waiters.contains(&peer.job.id)
                && reserved_weight(peer, host.cpus) > 0
                && (peer.job.created_at_ms, peer.job.id) < arrival
        });
        crate::lab_capacity::weighted_gate_admission_reason(
            host,
            admitted_weight,
            weight,
            earlier_waiter,
        )
    }

    /// CPU weight the gates on this daemon reserve, for the capacity view.
    pub(super) fn reserved_gate_weight(inner: &JobStoreInner, host: &GateHost) -> usize {
        inner
            .jobs
            .values()
            .filter(|stored| !stored.job.status.is_terminal() && stored.local_child.is_some())
            .map(|stored| reserved_weight(stored, host.cpus))
            .sum()
    }
}
