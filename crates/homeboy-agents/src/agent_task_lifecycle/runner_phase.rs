//! Where a run stands between the controller and its runner: the phase the
//! controller last projected, the failure or recovery evidence it recorded, and
//! which kind of Lab record it is. Every field changes only inside a typed
//! transition, through [`super::AgentTaskRunRecord::runner_phase_mut`].

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunnerPhase {
    /// The phase the controller last projected. Terminal projections clear it:
    /// a terminal run's phase is its state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// When the controller entered `phase`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_started_at: Option<String>,
    /// What is happening in `phase`, for people.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_activity: Option<String>,
    /// How a Lab record came to exist; `None` for an ordinary run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<LabRecordKind>,
    /// Whether the controller judged another attempt safe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    /// The failure that ended the run before any provider execution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_execution_failure: Option<Value>,
    /// The proxy's runner job still has to be reconciled.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub transport_recovery_required: bool,
    /// Where a terminal result recovered after a transport loss came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_transport_recovery: Option<Value>,
    /// A transport failure after provider work, which keeps its candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_follow_up_failure: Option<Value>,
    /// The recovery command the controller offers for this phase.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_recovery: Option<ManagedRecovery>,
    /// Why reconciliation settled or changed the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<Value>,
}

/// Whether a record has nothing to store for its runner phase.
pub(super) fn is_unset(phase: &Option<Box<RunnerPhase>>) -> bool {
    phase
        .as_ref()
        .is_none_or(|phase| **phase == RunnerPhase::default())
}

impl RunnerPhase {
    /// Project `phase` and what is happening in it.
    pub(crate) fn enter(&mut self, phase: &str, activity: &str) {
        self.phase = Some(phase.to_owned());
        self.phase_activity = Some(activity.to_owned());
    }

    /// The recorded pre-execution failure, `null` when there is none.
    pub fn failure(&self) -> &Value {
        static NULL: Value = Value::Null;
        self.pre_execution_failure.as_ref().unwrap_or(&NULL)
    }

    /// The code of the recorded pre-execution failure.
    pub fn failure_code(&self) -> Option<&str> {
        self.failure()["error_code"].as_str()
    }

    /// The resource-guard stop a recorded failure or recovery carries.
    pub(super) fn resource_guard_stop(&self) -> Option<homeboy_runner_contract::ResourceGuardStop> {
        [
            &self.pre_execution_failure,
            &self.reconciliation,
            &self.terminal_transport_recovery,
            &self.transport_follow_up_failure,
        ]
        .into_iter()
        .flatten()
        .find_map(homeboy_runner_contract::find_resource_guard_stop)
    }

    pub fn is_retryable(&self) -> bool {
        self.retryable == Some(true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabRecordKind {
    /// The controller's stand-in for a run its runner has not accepted yet.
    LabOffloadControllerProxy,
    /// A run its runner daemon accepted.
    LabOffloadDetachedHandoff,
    /// A remote dispatch that returned a failed result.
    LabOffloadRemoteDispatchFailure,
}

impl LabRecordKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LabOffloadControllerProxy => "lab_offload_controller_proxy",
            Self::LabOffloadDetachedHandoff => "lab_offload_detached_handoff",
            Self::LabOffloadRemoteDispatchFailure => "lab_offload_remote_dispatch_failure",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagedRecovery {
    pub action: String,
    pub command: String,
    pub reason: String,
}

impl ManagedRecovery {
    pub(crate) fn retry(run_id: &str, reason: &str) -> Self {
        Self {
            action: "agent_task_retry".to_owned(),
            command: format!("homeboy agent-task retry {run_id} --run"),
            reason: reason.to_owned(),
        }
    }
}
