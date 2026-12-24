use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AgentTaskAcceptanceRequirement, AgentTaskCandidateAdoptionAttempt};

/// What accepting the run's candidate depends on, beside the verdict in
/// `acceptance` and the current attempt in `candidate_adoption`. Sealed on the
/// run record and changed only through a typed transition. Once a run has it,
/// it stays, empty or not, so a cleared value cannot be taken for one an older
/// process dropped.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CandidateAcceptance {
    /// The independent acceptance the submitted plan requires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) requirement: Option<AgentTaskAcceptanceRequirement>,
    /// The operator vouched for a candidate its agent called incomplete, or
    /// whose gates only failed on infrastructure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) operator_acceptance: Option<OperatorAcceptance>,
    /// Adoption attempts a later one replaced, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) adoption_replacements: Vec<AgentTaskCandidateAdoptionAttempt>,
    /// A transport failure after provider progress left the candidate intact.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) candidate_preserved: bool,
    /// Dispatches the runner daemon accepted, one per operation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) dispatch_receipts: Vec<DispatchAcceptanceReceipt>,
}

impl CandidateAcceptance {
    pub(crate) fn dispatch_receipt(
        &self,
        operation_key: &str,
    ) -> Option<&DispatchAcceptanceReceipt> {
        self.dispatch_receipts
            .iter()
            .find(|receipt| receipt.operation_key == operation_key)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct OperatorAcceptance {
    pub(crate) evidence: String,
    pub(crate) remaining_scope: String,
    /// The exact promotion report the operator accepted.
    #[serde(deserialize_with = "crate::agent_task_service::inline_only")]
    pub(crate) promotion: Value,
    #[serde(flatten)]
    pub(crate) waiver: Option<InfrastructureWaiver>,
}

/// The gates an operator waived because only their environment failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InfrastructureWaiver {
    pub(crate) gate_ids: Vec<String>,
    pub(crate) infrastructure_gates: Vec<WaivedGate>,
    pub(crate) candidate_sha: Option<String>,
    pub(crate) operator: String,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WaivedGate {
    pub(crate) id: String,
    pub(crate) classification: String,
}

/// The receiving runner daemon's acceptance of one dispatch operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchAcceptanceReceipt {
    pub schema: String,
    pub operation_key: String,
    pub accepted_at: String,
    pub receipt: DispatchAcceptance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchAcceptance {
    pub accepted_by: String,
    pub runner_id: String,
    pub runner_job_id: String,
}
