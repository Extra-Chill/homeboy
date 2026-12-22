//! The run's execution-step outbox state: the scheduling fence, the draft
//! intent committed beside it, and the receipts its steps leave behind. Every
//! field changes only inside a typed transition, through
//! [`super::AgentTaskRunRecord::execution_step_mut`].

use homeboy_core::daemon::step_job::StepTerminalOutcome;
use homeboy_core::observation::WorkIntent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecutionStepState {
    /// The fence naming the one execution intent authorized to act on the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduling: Option<ExecutionScheduling>,
    /// The draft intent the next write commits to the outbox. The store
    /// consumes it in that write; it is never persisted on the record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_intent: Option<WorkIntent>,
    /// A retry's frozen preparation, consumed by its first execution intent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_preparation: Option<crate::agent_task_service::RetryPreparation>,
    /// The delivered terminal of the latest recovery step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_terminal: Option<RecoveryStepTerminal>,
    /// The redacted cause of the latest failed or requeued execution step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Value>,
    /// The latest operator resume's runner-wait recheck.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_probe: Option<ExecutionStepResumeProbe>,
}

impl ExecutionStepState {
    pub(super) fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExecutionScheduling {
    pub epoch: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_intent_id: Option<String>,
    pub recovery_failures: u64,
    /// Completed Cook admission attempts under a transient transport retry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_attempts: Option<u32>,
    /// Consecutive requeues on an unobserved runner readiness.
    #[serde(skip_serializing_if = "is_zero")]
    pub readiness_unobserved_observations: u64,
    /// The pending-admission record of a requeue waiting on readiness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_wait: Option<Value>,
    /// When the scheduled reconciliation next retries the admission.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_attempt_at: Option<String>,
    /// The intent resumes a Cook deferred behind runtime admission.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub runtime_deferred: bool,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl ExecutionScheduling {
    pub fn current_intent_id(&self) -> Option<&str> {
        self.current_intent_id.as_deref()
    }

    /// The recorded admission wait, `null` when there is none.
    pub fn admission_wait(&self) -> &Value {
        static NULL: Value = Value::Null;
        self.admission_wait.as_ref().unwrap_or(&NULL)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryStepTerminal {
    pub intent_id: String,
    pub job_id: String,
    pub exit_code: Option<i32>,
    pub outcome: StepTerminalOutcome,
    pub error: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionStepResumeProbe {
    pub runner_id: String,
    pub reason: Option<Value>,
    pub checked_at: String,
}
