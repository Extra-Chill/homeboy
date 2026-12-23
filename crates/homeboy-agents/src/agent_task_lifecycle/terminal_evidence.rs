use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What ending or recovering the run left behind, beside the state itself.
/// Sealed on the run record and changed only through a typed transition. Once a
/// run has it, it stays, empty or not, so a cleared value cannot be taken for
/// one an older process dropped.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TerminalEvidence {
    /// The local Cook observer died and ended the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted_owner: Option<InterruptedOwner>,
    /// Whether the controller holds the terminal result's artifacts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_projection: Option<ArtifactProjection>,
    /// The disconnect failure a recovered runner result replaced, as recorded.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    pub recovered_controller_disconnect: Option<Value>,
    /// The run was queued again after failing before any provider execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_execution_recovery: Option<PreExecutionRecovery>,
    /// The run was still recorded as running when it was cancelled. Kept here
    /// rather than on `RunCancellation`, which an older process rewrites
    /// without the fields it does not know.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled_stale_running: bool,
    /// The detached Cook child a cancellation stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_handoff_cancellation: Option<DetachedHandoffCancellation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedHandoffCancellation {
    pub child_pid: u32,
    pub signal: String,
    pub signalled_pids: Vec<u32>,
    #[serde(default)]
    pub killed_pids: Vec<u32>,
    #[serde(default)]
    pub surviving_pids: Vec<u32>,
}

/// The one record of an interrupted owner. It implies the failure
/// classification and terminal phase that metadata used to repeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptedOwner {
    pub schema: String,
    pub cause: String,
    pub stop_reason: String,
    pub provider_executions_consumed: u64,
    pub provider_budget_consumed: bool,
    pub in_flight_work_may_be_duplicated: bool,
    pub candidate_status: InterruptedCandidate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptedCandidate {
    Harvested,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ArtifactProjection {
    Complete,
    /// A retry can still fetch the artifacts.
    Pending(ArtifactProjectionFailure),
    Failed(ArtifactProjectionFailure),
}

impl ArtifactProjection {
    pub fn failure(&self) -> Option<&ArtifactProjectionFailure> {
        match self {
            Self::Complete => None,
            Self::Pending(failure) | Self::Failed(failure) => Some(failure),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactProjectionFailure {
    pub error: String,
    pub recovery_action: ArtifactRecoveryAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecoveryAction {
    pub kind: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreExecutionRecovery {
    pub schema: String,
    pub reason: String,
    pub recovered_at: String,
}
