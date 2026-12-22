//! Agent-task terminal-recovery hook.
//!
//! When a remote-runner job carried a durable agent-task run, the job store can
//! recover the job's terminal outcome from that run's aggregate result. Looking
//! up the durable run and its aggregate is agent-task behavior, so it is
//! inverted behind this provider: core owns the job store and extracts the
//! run id from the (opaque) workload, the agent-task layer resolves the run's
//! terminal result into a recovered job.
//!
//! With no provider registered (no agent-task subsystem present) the no-op
//! recovers nothing.

use std::collections::HashMap;

use super::store::RecoveredTerminalJob;
use super::types::DaemonLinkedDurableRunState;

/// What a linked durable run's stored state says, without loading its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkedDurableRun {
    pub state: DaemonLinkedDurableRunState,
    /// The run is terminal and its result is persisted, so
    /// [`AgentTaskTerminalRecoveryProvider::recovered_terminal_agent_task_job`]
    /// has something to load. A run can be terminal without a result.
    pub has_terminal_result: bool,
}

/// Resolves a durable agent-task run's terminal outcome into a recovered job.
pub trait AgentTaskTerminalRecoveryProvider: Send + Sync {
    /// Recover the terminal job for the durable agent-task `run_id`, or `None`
    /// when the run has no terminal result.
    fn recovered_terminal_agent_task_job(&self, run_id: &str) -> Option<RecoveredTerminalJob>;

    /// An exact durable cancellation can outlive its unstarted remote handoff.
    /// Unknown records and other terminal outcomes do not authorize cancellation.
    fn durable_run_is_cancelled(&self, _run_id: &str) -> bool {
        false
    }

    /// Classify linked durable runs from their stored states, never loading a
    /// result. A run missing from the answer cannot be resolved at all, which
    /// stays fail-closed.
    fn linked_durable_runs(&self, run_ids: &[&str]) -> HashMap<String, LinkedDurableRun>;
}

struct NoopProvider;

impl AgentTaskTerminalRecoveryProvider for NoopProvider {
    fn recovered_terminal_agent_task_job(&self, _run_id: &str) -> Option<RecoveredTerminalJob> {
        None
    }

    fn linked_durable_runs(&self, _run_ids: &[&str]) -> HashMap<String, LinkedDurableRun> {
        HashMap::new()
    }
}

homeboy_engine_primitives::provider_registry! {
    provider: dyn AgentTaskTerminalRecoveryProvider,
    noop: NoopProvider,
    /// Register the agent-task terminal-recovery provider. Called once at startup by
    /// the agent-task layer.
    register: pub fn register_agent_task_terminal_recovery_provider,
    /// Run `f` against the registered provider, or the no-op provider if none
    /// is registered.
    with: fn with_provider,
}

/// Recover the terminal job for a durable agent-task run via the registered
/// provider (or none when the agent-task subsystem is absent).
pub(crate) fn recovered_terminal_agent_task_job(run_id: &str) -> Option<RecoveredTerminalJob> {
    with_provider(|p| p.recovered_terminal_agent_task_job(run_id))
}

/// Classify linked durable runs together via the registered provider.
pub(crate) fn linked_durable_runs(run_ids: &[&str]) -> HashMap<String, LinkedDurableRun> {
    if run_ids.is_empty() {
        return HashMap::new();
    }
    with_provider(|p| p.linked_durable_runs(run_ids))
}

/// Classify a linked durable run via the registered provider, or `None` when
/// no provider can resolve the run.
pub(crate) fn linked_durable_run_state(run_id: &str) -> Option<DaemonLinkedDurableRunState> {
    linked_durable_runs(&[run_id])
        .get(run_id)
        .map(|run| run.state)
}

/// Read canonical controller cancellation without requiring an aggregate result.
pub fn durable_run_is_cancelled(run_id: &str) -> bool {
    with_provider(|provider| provider.durable_run_is_cancelled(run_id))
}
