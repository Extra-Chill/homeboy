//! The ledger of provider runs: a task attempt runs only once it has reserved
//! its entry, and never twice.

use homeboy_core::observation::{ObservationStore, RunRecord};
use homeboy_core::Result;
use serde::{Deserialize, Serialize};

use super::lifecycle_store::stored_snapshot;
use super::{AgentTaskRunRecord, SealedWrite};
use crate::agent_task_provider::AgentTaskProviderLaunchContext;

/// The run's sealed ledger. Once a run has it, it stays, empty or not, so a
/// ledger a resubmission restarted cannot be taken for one that could not
/// be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ProviderExecutionLedger {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<ProviderExecutionEntry>,
}

/// One provider run, reserved before its process exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderExecutionEntry {
    pub task_id: String,
    pub attempt: u32,
    pub backend: String,
    /// The model the provider served once it is known, until then the admitted one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The requested model route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    pub state: ProviderExecutionState,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub owner_identity: String,
    pub execution_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_source: Option<ProviderHeartbeatSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_evidence: Option<ProviderRuntimeEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_context: Option<Box<AgentTaskProviderLaunchContext>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderExecutionState {
    Running,
    Succeeded,
    CandidateRecoverable,
    Failed,
    Cancelled,
    TimedOut,
    /// Refused before launch. It stays reserved, but nothing ran.
    AdmissionRefused,
}

impl ProviderExecutionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::CandidateRecoverable => "candidate_recoverable",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::AdmissionRefused => "admission_refused",
        }
    }
}

/// What last showed a running provider to be working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderHeartbeatSource {
    RuntimeOutput,
    DescendantActivity,
    WorkspaceActivity,
}

impl ProviderHeartbeatSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeOutput => "runtime_output",
            Self::DescendantActivity => "descendant_activity",
            Self::WorkspaceActivity => "workspace_activity",
        }
    }
}

/// URIs of the bounded streams a provider writes while it runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRuntimeEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_progress: Option<String>,
}

impl ProviderExecutionEntry {
    pub(crate) fn reserve(run_id: &str, task_id: &str, attempt: u32, backend: &str) -> Self {
        let owner_identity = format!("{run_id}:{task_id}:{attempt}");
        Self {
            task_id: task_id.to_string(),
            attempt,
            backend: backend.to_string(),
            model: None,
            route: None,
            state: ProviderExecutionState::Running,
            started_at: super::now_timestamp(),
            finished_at: None,
            execution_identity: format!("{owner_identity}:execution"),
            owner_identity,
            heartbeat_at: None,
            heartbeat_source: None,
            runtime_evidence: None,
            launch_context: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.state == ProviderExecutionState::Running
    }

    /// An entry in `state`, finished when `state` is not running.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(
        run_id: &str,
        task_id: &str,
        attempt: u32,
        state: ProviderExecutionState,
    ) -> Self {
        let mut entry = Self::reserve(run_id, task_id, attempt, "fixture");
        if state != ProviderExecutionState::Running {
            entry.finish(state, &entry.started_at.clone());
        }
        entry
    }

    pub(crate) fn finish(&mut self, state: ProviderExecutionState, finished_at: &str) {
        self.state = state;
        self.finished_at = Some(finished_at.to_string());
    }
}

/// The provider runs of a `run` stored in `store`; any other kind of run has none.
pub fn provider_executions_of_run(
    store: &ObservationStore,
    run: &RunRecord,
) -> Result<Vec<ProviderExecutionEntry>> {
    if run.metadata_json.get("agent_task_run").is_none() {
        return Ok(Vec::new());
    }
    Ok(stored_snapshot(store, run.clone())?
        .provider_executions()
        .to_vec())
}

impl AgentTaskRunRecord {
    /// Every provider run this run reserved, oldest first.
    pub fn provider_executions(&self) -> &[ProviderExecutionEntry] {
        self.provider_executions
            .as_deref()
            .map(|ledger| ledger.entries.as_slice())
            .unwrap_or_default()
    }

    /// The provider run in flight, the latest when several are.
    pub fn running_provider_execution(&self) -> Option<&ProviderExecutionEntry> {
        self.provider_executions()
            .iter()
            .rev()
            .find(|entry| entry.is_running())
    }

    /// Whether a provider run of this run ended in `state` or is in it now.
    pub(crate) fn has_provider_execution_in(&self, state: ProviderExecutionState) -> bool {
        self.provider_executions()
            .iter()
            .any(|entry| entry.state == state)
    }

    /// The reservation of one task attempt.
    pub fn provider_execution_of(
        &self,
        task_id: &str,
        attempt: u32,
    ) -> Option<&ProviderExecutionEntry> {
        self.provider_executions()
            .iter()
            .find(|entry| entry.task_id == task_id && entry.attempt == attempt)
    }

    /// Provider executions this run consumed. Refused reservations stay in the
    /// ledger for exactly-once dispatch, but are not charged as executions.
    pub fn provider_executions_consumed(&self) -> u64 {
        self.provider_executions()
            .iter()
            .filter(|entry| entry.state != ProviderExecutionState::AdmissionRefused)
            .count() as u64
    }

    pub(crate) fn provider_executions_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut Vec<ProviderExecutionEntry> {
        &mut self
            .provider_executions
            .get_or_insert_with(Box::default)
            .entries
    }

    pub(crate) fn provider_execution_of_mut(
        &mut self,
        _: &SealedWrite,
        task_id: &str,
        attempt: u32,
    ) -> Option<&mut ProviderExecutionEntry> {
        self.provider_executions
            .as_deref_mut()?
            .entries
            .iter_mut()
            .find(|entry| entry.task_id == task_id && entry.attempt == attempt)
    }

    /// End every provider run still in flight. Returns whether there was one.
    pub(crate) fn finish_running_provider_executions(
        &mut self,
        _: &SealedWrite,
        state: ProviderExecutionState,
        finished_at: &str,
    ) -> bool {
        let mut finished = false;
        for entry in self
            .provider_executions
            .iter_mut()
            .flat_map(|ledger| &mut ledger.entries)
            .filter(|entry| entry.is_running())
        {
            entry.finish(state, finished_at);
            finished = true;
        }
        finished
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn provider_executions_for_test(&mut self) -> &mut Vec<ProviderExecutionEntry> {
        self.provider_executions_mut(&SealedWrite::for_test())
    }

    /// Replace the ledger with one entry of task `task` in `state`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_provider_execution_for_test(&mut self, state: ProviderExecutionState) {
        let entry = ProviderExecutionEntry::for_test(&self.run_id, "task", 1, state);
        *self.provider_executions_for_test() = vec![entry];
    }

    /// Replace `stored`'s ledger with this record's own, recording an empty
    /// one when it has none.
    pub(crate) fn replace_provider_executions_of(
        &mut self,
        _: &SealedWrite,
        stored: Option<&Self>,
    ) {
        if stored.is_some_and(Self::has_provider_execution_ledger) {
            self.provider_executions.get_or_insert_with(Box::default);
        }
    }

    pub(crate) fn has_provider_execution_ledger(&self) -> bool {
        self.provider_executions.is_some()
    }
}
