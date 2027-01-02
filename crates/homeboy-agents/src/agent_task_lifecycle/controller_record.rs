//! What the controller recorded about a run and later decides from.

use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The controller's own facts about a run: its failure, its staging job, the
/// command it handed the runner and who asked for the run. Sealed on the run
/// record and changed only through a typed transition. Once a run has it, it
/// stays, empty or not, so a cleared value cannot be taken for one an older
/// process dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ControllerRecord {
    /// While present, no aggregate can settle the run as succeeded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<CookControllerFailure>,
    /// Why the terminal runner result yielded no aggregate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_projection: Option<RunnerResultProjection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staging_job: Option<LabStagingJob>,
    /// The command the Lab handoff runs, from which it can be rebuilt.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remote_command: Vec<String>,
    /// The run that `recover` admitted in place of this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovered_by: Option<RecoveredBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientContext>,
    /// References registered through the control plane.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<RegisteredReference>,
}

/// A controller failure: the parts code decides from, beside the diagnostic as
/// it was recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookControllerFailure {
    pub message: String,
    /// Promotion refused the candidate before it applied anything.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub promotion_pre_apply_refusal: bool,
    #[serde(deserialize_with = "crate::agent_task_service::inline_only")]
    pub diagnostic: Value,
}

impl CookControllerFailure {
    pub fn new(diagnostic: Value) -> Self {
        Self {
            message: diagnostic["message"]
                .as_str()
                .unwrap_or("Cook controller failure")
                .to_string(),
            promotion_pre_apply_refusal: diagnostic["details"]["promotion_pre_apply_refusal"]
                == json!(true),
            diagnostic,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerResultProjection {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_error: Option<Value>,
    /// Set once the job's daemon was asked for its result again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<RunnerResultSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerResultSource {
    DaemonReplay,
}

/// The controller job that stages this attempt, and the runner it stages for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabStagingJob {
    pub job_id: String,
    pub runner_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveredBy {
    pub run_id: String,
    pub recovered_at: String,
}

/// Caller references and display attribution for the original submission.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientContext {
    /// Owns the run for its whole life and cannot be reassigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<String>,
    /// Display only; never used for ownership or authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

impl ClientContext {
    /// The caller a submitted plan names. The plan's context may hold more,
    /// which belongs to the provider.
    pub(crate) fn from_plan(context: &Value) -> Option<Self> {
        let text = |field: &str| context[field].as_str().map(str::to_string);
        Some(Self {
            caller_context: text("caller_context"),
            requester: text("requester"),
            agent: text("agent"),
        })
        .filter(|client| *client != Self::default())
    }

    /// Keep stored ownership and attribution, refusing another caller.
    pub(crate) fn keep(&mut self, stored: &Self, run_id: &str) -> Result<()> {
        if let Some(owner) = &stored.caller_context {
            if self
                .caller_context
                .as_ref()
                .is_some_and(|caller| caller != owner)
            {
                return Err(Error::validation_invalid_argument(
                    "caller_context",
                    "A durable task's original caller ownership cannot be reassigned",
                    Some(run_id.to_string()),
                    None,
                ));
            }
            self.caller_context = Some(owner.clone());
        }
        if stored.requester.is_some() {
            self.requester.clone_from(&stored.requester);
        }
        if stored.agent.is_some() {
            self.agent.clone_from(&stored.agent);
        }
        Ok(())
    }
}

/// One reference registered through the control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisteredReference {
    pub reference_type: homeboy_control_plane_contract::ControlPlaneReferenceType,
    pub reference: String,
    pub kind: String,
    pub uri: String,
    pub registered_at: String,
    pub actor: String,
    pub idempotency_digest: String,
}
