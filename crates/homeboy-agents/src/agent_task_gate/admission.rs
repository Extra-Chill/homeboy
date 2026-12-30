//! Local gate admission: binds a Cook's local gate to the host-wide queue in
//! [`homeboy_core::local_gate_admission`], which the Lab daemon on the same
//! host also charges against its step budget.
use homeboy_core::lab_capacity::{LabPriority, LAB_BUDGET_ENV, LAB_PRIORITY_ENV};
use homeboy_core::local_gate_admission::{
    LocalGateClaim, LocalGatePermit, LocalGateQueueObservation, LocalWorkKind, Registry,
};
use homeboy_core::Result;
use std::ops::ControlFlow;
use std::time::Duration;

/// Outcome of waiting for a local gate slot.
pub(super) enum Admission {
    /// Admitted after `wait`; the permit holds the slot until dropped.
    Admitted(Option<LocalGatePermit>, Duration),
    /// Cancelled while queued; the gate never started.
    Cancelled,
    /// Withdrawn before local admission; the local permit has been released.
    Redirected(super::placement::AutoLabGatePlacement),
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn current_cook_id() -> Option<String> {
    homeboy_core::observation::phase_context::current().map(|(_, id)| {
        crate::agent_task_lifecycle::status(&id)
            .ok()
            .and_then(|record| record.cook_id().map(str::to_string))
            .unwrap_or(id)
    })
}

fn cook_id(cwd: &std::path::Path) -> String {
    current_cook_id().unwrap_or_else(|| cwd.display().to_string())
}

/// The Lab fairness unit for work this process sends to a Lab runner: its
/// workflow instance, else the current Cook, else `fallback`. The Lab charges
/// that work to this owner in its share cap, as for local gates and steps.
pub fn lab_admission_owner(fallback: &str) -> String {
    env(homeboy_core::daemon::workflow_job::WORKFLOW_INSTANCE_ENV)
        .or_else(current_cook_id)
        .unwrap_or_else(|| fallback.to_string())
}

/// The daemon job this process runs under, if any: a runner job, a daemon
/// step, or a local Cook supervisor. A Cook in such a job already holds a
/// slot, so local gates and Lab gate jobs it dispatches are not charged again.
pub fn lab_parent_job_id() -> Option<String> {
    env(homeboy_core::runner_job_execution_context::RUNNER_JOB_ID_ENV)
        .or_else(|| env(homeboy_core::daemon::step_job::STEP_JOB_ID_ENV))
        .or_else(|| env(homeboy_core::daemon::step_job::LOCAL_COOK_SUPERVISOR_JOB_ID_ENV))
}

#[cfg(test)]
std::thread_local! {
    pub(super) static TEST_QUEUE_OBSERVATION: std::cell::RefCell<Option<LocalGateQueueObservation>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn acquire(
    cwd: &std::path::Path,
    index: usize,
    weight: homeboy_core::lab_capacity::gate_weight::GateWeight,
    cancelled: impl Fn() -> bool,
    on_wait: impl FnMut(&str, Duration) -> Result<()>,
    recheck: Option<
        impl FnMut(LocalGateQueueObservation) -> Option<super::placement::AutoLabGatePlacement>,
    >,
    timeout: Option<Duration>,
) -> Result<Admission> {
    // Unit tests run gates in parallel processes; a host-wide queue would
    // couple them. The registry itself is covered by its own tests.
    if cfg!(test) {
        #[cfg(test)]
        if let Some(placement) = TEST_QUEUE_OBSERVATION
            .with(|observation| observation.borrow().clone())
            .and_then(|observation| recheck.and_then(|mut check| check(observation)))
        {
            return Ok(Admission::Redirected(placement));
        }
        return Ok(Admission::Admitted(None, Duration::ZERO));
    }
    let Some(registry) = Registry::host()? else {
        return Ok(Admission::Admitted(None, Duration::ZERO));
    };
    let cook_id = cook_id(cwd);
    let claim = LocalGateClaim {
        // A workflow instance is the fairness unit, as in the Lab step queue.
        owner: env(homeboy_core::daemon::workflow_job::WORKFLOW_INSTANCE_ENV)
            .unwrap_or_else(|| cook_id.clone()),
        cook_id,
        run_id: homeboy_core::observation::phase_context::current().map(|(_, id)| id),
        kind: LocalWorkKind::Gate,
        // Only a public gate index is persisted: private command text is never a capacity channel.
        gate: format!("gate-{index}"),
        priority: LabPriority::from_env_value(env(LAB_PRIORITY_ENV).as_deref()),
        budget: env(LAB_BUDGET_ENV)
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
            .map(Duration::from_secs)
            .or(timeout.filter(|timeout| !timeout.is_zero())),
        // A Cook supervised by a daemon step or runner child already holds a
        // daemon slot; its gates queue here but the daemon does not charge them.
        daemon_job: lab_parent_job_id(),
        weight,
    };
    let permit = registry.enqueue(claim)?;
    Ok(
        match permit.wait_with_recheck(cancelled, on_wait, recheck)? {
            ControlFlow::Continue(Some(wait)) => Admission::Admitted(Some(permit), wait),
            ControlFlow::Continue(None) => Admission::Cancelled,
            ControlFlow::Break(placement) => Admission::Redirected(placement),
        },
    )
}
