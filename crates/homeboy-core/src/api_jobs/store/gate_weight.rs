//! Weighted Lab gate admission (#19800, #20171): a gate reserves the CPU
//! demand its controller declared (measured, declared, or default) on its
//! runner instead of one slot, so concurrent multi-core test suites cannot
//! oversubscribe the runner's CPUs, while light gates ride a bounded lane.
use std::collections::HashSet;

use serde_json::Value;
use uuid::Uuid;

use super::{JobStatus, JobStore, JobStoreInner, StoredJob};
use crate::lab_capacity::gate_weight::{
    light_lane_admission_reason, light_lane_slots, LAB_GATE_LIGHT_ENV, LAB_GATE_WEIGHT_SOURCE_ENV,
};
use crate::lab_capacity::{GateHost, LabPriority, LAB_GATE_CPU_WEIGHT_ENV, LAB_PRIORITY_ENV};

fn gate_env<'a>(stored: &'a StoredJob, name: &str) -> Option<&'a str> {
    if !crate::lab_capacity::is_gate(&stored.job) {
        return None;
    }
    stored
        .pending_execution_envelope
        .as_ref()
        .and_then(|envelope| envelope.dispatch.as_ref())
        .and_then(|dispatch| dispatch.env.get(name))
        .map(String::as_str)
}

/// CPUs `stored` reserves on a `cpus`-CPU runner; zero for any job that is
/// not a Lab gate declaring its demand or that runs in the readiness lane.
fn reserved_weight(stored: &StoredJob, cpus: usize) -> usize {
    if super::readiness_lane::is_readiness(stored) {
        return 0;
    }
    crate::lab_capacity::gate_cpu_weight(gate_env(stored, LAB_GATE_CPU_WEIGHT_ENV), cpus)
}

/// Whether `stored` is a light-lane gate: its controller declared it light
/// and it reserves a single CPU on this runner.
fn light_lane(stored: &StoredJob, cpus: usize) -> bool {
    gate_env(stored, LAB_GATE_LIGHT_ENV) == Some("1") && reserved_weight(stored, cpus) == 1
}

/// Where `stored` stands among queued jobs, lowest first: heavy gates by their
/// [`LabPriority`], then arrival. Other jobs keep their arrival place in the
/// normal lane.
pub(super) fn queue_rank(stored: &StoredJob, cpus: usize) -> (LabPriority, u64, Uuid) {
    let heavy = reserved_weight(stored, cpus) > 0 && !light_lane(stored, cpus);
    let priority =
        LabPriority::from_env_value(gate_env(stored, LAB_PRIORITY_ENV).filter(|_| heavy));
    (priority, stored.job.created_at_ms, stored.job.id)
}

fn admitted(stored: &StoredJob) -> bool {
    !stored.job.status.is_terminal() && stored.local_child.is_some()
}

fn runner_id(stored: &StoredJob) -> Option<&str> {
    stored
        .local_runner
        .as_ref()
        .map(|runner| runner.runner_id.as_str())
}

impl JobStore {
    /// Workers waiting for admission in this daemon. Snapshot it before taking
    /// the store lock: only these waiters hold a queue place.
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
        // Light gates ride their own bounded lane: they skip the heavy queue,
        // the weight pool, and load holds, and heavy gates never wait on them.
        if light_lane(stored, host.cpus) {
            let running = peers()
                .filter(|peer| admitted(peer) && light_lane(peer, host.cpus))
                .count();
            return light_lane_admission_reason(running, light_lane_slots());
        }
        let heavy = |peer: &&super::Shared<StoredJob>| !light_lane(peer, host.cpus);
        let admitted_weight = peers()
            .filter(|peer| admitted(peer))
            .filter(heavy)
            .map(|peer| reserved_weight(peer, host.cpus))
            .sum();
        let rank = queue_rank(stored, host.cpus);
        let waiter_ahead = peers().filter(heavy).any(|peer| {
            peer.job.status == JobStatus::Queued
                && peer.local_child.is_none()
                && live_waiters.contains(&peer.job.id)
                && reserved_weight(peer, host.cpus) > 0
                && queue_rank(peer, host.cpus) < rank
        });
        crate::lab_capacity::weighted_gate_admission_reason(
            host,
            admitted_weight,
            weight,
            waiter_ahead,
        )
    }

    /// Whether gate `job_id` rides the light lane, which load holds never
    /// stop (its lane cap is its only bound).
    pub(super) fn is_light_gate(inner: &JobStoreInner, job_id: Uuid, host: &GateHost) -> bool {
        inner
            .jobs
            .get(&job_id)
            .is_some_and(|stored| light_lane(stored, host.cpus))
    }

    /// The weight a gate reserves and where it came from, so a held gate
    /// explains itself. `Null` for jobs that are not weighted gates.
    pub(super) fn gate_weight_evidence(stored: &StoredJob, host: &GateHost) -> Value {
        let weight = reserved_weight(stored, host.cpus);
        if weight == 0 {
            return Value::Null;
        }
        serde_json::json!({
            "cpu_weight": weight,
            "weight_source": gate_env(stored, LAB_GATE_WEIGHT_SOURCE_ENV).unwrap_or("default"),
            "light": light_lane(stored, host.cpus),
        })
    }

    /// The weighted gate view for `/capacity`: CPU weight heavy gates
    /// reserve, the light lane's occupancy, and each gate's weight.
    pub(super) fn gate_weight_capacity(inner: &JobStoreInner, host: &GateHost) -> Value {
        let gates = inner
            .jobs
            .values()
            .filter(|stored| {
                !stored.job.status.is_terminal() && reserved_weight(stored, host.cpus) > 0
            })
            .collect::<Vec<_>>();
        let reserved: usize = gates
            .iter()
            .filter(|stored| admitted(stored) && !light_lane(stored, host.cpus))
            .map(|stored| reserved_weight(stored, host.cpus))
            .sum();
        let light_active = gates
            .iter()
            .filter(|stored| admitted(stored) && light_lane(stored, host.cpus))
            .count();
        serde_json::json!({
            "cpus": host.cpus,
            "cpu_demand": host.cpu_demand,
            "reserved": reserved,
            "light_lane": {"active": light_active, "slots": light_lane_slots()},
            "gates": gates
                .iter()
                .map(|stored| {
                    let mut entry = Self::gate_weight_evidence(stored, host);
                    entry["job_id"] = serde_json::json!(stored.job.id);
                    entry["admitted"] = serde_json::json!(admitted(stored));
                    entry
                })
                .collect::<Vec<_>>(),
        })
    }
}
