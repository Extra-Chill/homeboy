//! What the controller knows about the provider execution behind a run.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What the controller last recorded about the provider execution behind a run.
/// Part of the run's runner observation and changed only through a typed
/// transition. Once a run has it, it stays, empty or not, so a cleared value
/// cannot be taken for one an older process dropped.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderExecution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ProviderState>,
    /// The runner's queue entry for the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_queue: Option<RunnerQueue>,
    /// The first route of the submitted plan's provider rotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider: Option<ActiveProvider>,
    /// When a snapshot last showed the runner job queued or running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_job_last_seen_at: Option<String>,
    /// How the loss of the run's local provider owner was settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_ownership: Option<LocalProviderOwnership>,
    /// Content-addressed evidence of the runner job this record ran under. Read
    /// it through `RunnerJobExecutionContext::from_evidence_record`, which
    /// owns its schema and checks its digest.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    pub execution_context: Option<Value>,
    /// The runner's own runtime pin, when the controller's is kept beside it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    pub execution_runtime: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderState {
    /// No runner job has been accepted.
    Pending,
    Queued,
    Active,
    /// The runner job ended; its aggregate has not arrived.
    Synchronizing,
    /// The runner job failed before provider execution.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerQueue {
    pub state: RunnerQueueState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_runner_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerQueueState {
    WaitingForCapacity,
    Claimed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveProvider {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalProviderOwnership {
    pub state: LocalProviderOwnershipState,
    /// The owner recorded by each provider execution, if it recorded one.
    pub recovery_identity: Vec<Option<String>>,
    pub reconciled_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalProviderOwnershipState {
    OwnerDead,
    ProviderFailed,
    ProviderCancelled,
}
