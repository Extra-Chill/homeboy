use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent_task_gate::GateAdmissionWait;
use homeboy_core::execution_clock::RecordedExecutionClock;

use super::{PromotionGatePosition, StoredRunOwner};

/// Last durable observation of the promotion pass, including its execution clock.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromotionProgress {
    pub active: bool,
    pub phase: String,
    pub gate: Option<String>,
    pub gate_position: Option<PromotionGatePosition>,
    pub runner_job_id: Option<String>,
    pub admission_wait: Option<GateAdmissionWait>,
    pub detail: Option<String>,
    pub output_tail: Option<String>,
    pub started_at: Option<String>,
    pub phase_started_at: Option<String>,
    pub updated_at: Option<String>,
    pub execution_clock: RecordedExecutionClock,
    pub(crate) gate_runner_job: Option<PromotionGateJob>,
    pub(crate) gate_restarts: GateRestarts,
    pub(crate) publication_reverification: Option<PublicationReverificationProgress>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PublicationReverificationProgress {
    pub target_sha: String,
    pub lab_runner: Option<String>,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PromotionGateKey {
    pub command: Option<String>,
    pub position: Option<PromotionGatePosition>,
    pub lab_run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PromotionGateJob {
    pub gate: PromotionGateKey,
    pub job_id: Option<String>,
    pub attempt: u64,
    pub rerun: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct GateRestarts {
    pub count: u64,
    // The last restart is a display/event payload, not execution state.
    pub last: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromotionProgressFrame {
    pub runner_job_id: String,
    pub sequence: u64,
    pub frame: Value,
    pub recorded_at: String,
}

/// There is only one replacement-gate operation (`verify-replacement`) per run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ReplacementGateExecution {
    pub fence: Option<ReplacementGateFence>,
    pub jobs: Vec<ReplacementGateJob>,
    pub supersessions: Vec<ReplacementGateFenceSupersession>,
    pub adoptions: Vec<ReplacementGateJobAdoption>,
}

impl ReplacementGateExecution {
    pub(super) fn is_empty(&self) -> bool {
        self.fence.is_none()
            && self.jobs.is_empty()
            && self.supersessions.is_empty()
            && self.adoptions.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(crate) enum ReplacementGateFence {
    Controller,
    DaemonJobStart { runner_job: Value },
}

impl ReplacementGateFence {
    pub(crate) fn evidence(&self) -> Value {
        let mut evidence = serde_json::json!({
            "schema": "homeboy/agent-task-replacement-gate-execution-fence/v1",
            "state": "started",
        });
        if let Self::DaemonJobStart { runner_job } = self {
            evidence["reconciled_from"] = "daemon_job_start".into();
            evidence["runner_job"] = runner_job.clone();
        }
        evidence
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ReplacementGateJob {
    pub runner_id: String,
    pub job_id: String,
    pub submission: Value,
    pub submitted_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ReplacementGateFenceSupersession {
    pub fence: ReplacementGateFence,
    pub owner: Option<StoredRunOwner>,
    pub superseded_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ReplacementGateJobAdoption {
    pub recorded_at: String,
    pub outcome: Value,
}
