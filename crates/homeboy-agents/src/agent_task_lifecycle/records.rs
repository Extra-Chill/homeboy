use super::run_owner::OwnerLiveness;
use super::*;
use homeboy_core::cook_status::GateVerdict;
use homeboy_lifecycle_contract::RunExecutionState;

use homeboy_runner_contract::{WorkspaceClaim, WorkspaceIdentity, WorkspaceOwnerLease};

pub(crate) mod schemas {
    pub(crate) const RUN: &str = "homeboy/agent-task-run/v1";
    pub(crate) const RUN_ARTIFACTS: &str = "homeboy/agent-task-run-artifacts/v1";
    pub(crate) const COOK_INDEX: &str = "homeboy/agent-task-cook-index/v1";
}

// Keep the indexed wire alias without storing a second state in memory.
impl serde::Serialize for AgentTaskRunRecord {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let mut value = AgentTaskRunRecord::serialize(self, serde_json::value::Serializer)
            .map_err(serde::ser::Error::custom)?;
        value["state"] = serde_json::to_value(self.state()).map_err(serde::ser::Error::custom)?;
        value.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for AgentTaskRunRecord {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        // A present lifecycle is authoritative, even when its state is Unknown.
        if value.get("lifecycle").is_none() {
            let state = value
                .get("state")
                .cloned()
                .ok_or_else(|| serde::de::Error::missing_field("state"))?;
            let state = serde_json::from_value(state).map_err(serde::de::Error::custom)?;
            value["lifecycle"] =
                serde_json::to_value(RunLifecycleRecord::with_execution_state(state))
                    .map_err(serde::de::Error::custom)?;
        }
        AgentTaskRunRecord::deserialize(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderActivitySnapshot {
    pub sub_phase: String,
    pub sampled_at: chrono::DateTime<chrono::Utc>,
    pub elapsed_ms: u64,
    pub last_activity: String,
    pub last_activity_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_tool_call: Option<String>,
    /// The longest-running tool call that has not finished.
    pub tool_in_flight: Option<ToolCallInFlight>,
    pub tool_call_count: u64,
    pub turn_count: u64,
    pub files_changed: Option<usize>,
    pub phase_elapsed_ms: std::collections::BTreeMap<String, u64>,
}

/// Records when the call started, not its age: status works the age out when
/// it is read, so it keeps growing while the provider is silent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallInFlight {
    pub call: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
}

pub const AGENT_TASK_RECORD_HEALTH_SCHEMA: &str = "homeboy/agent-task-record-health/v1";
pub const AGENT_TASK_LAB_RUNTIME_RECOVERY_SCHEMA: &str =
    "homeboy/agent-task-lab-runtime-recovery/v1";

#[cfg(test)]
pub(crate) fn record_execution_step_fixture(record: &mut AgentTaskRunRecord, cook_id: &str) {
    record.set_cook_id_for_test(cook_id);
    record.execution_step_for_test().scheduling = Some(ExecutionScheduling {
        epoch: 1,
        current_intent_id: Some("fixture-step".into()),
        ..Default::default()
    });
    record.execution_custody_mut(&SealedWrite::for_test()).step = Some(ExecutionStepProcess {
        intent_id: "fixture-step".into(),
        job_id: Some("fixture-job".into()),
        pid: std::process::id(),
        process_start_identity: homeboy_core::process::process_start_identity(std::process::id())
            .unwrap(),
    });
}

/// The process claim and supervisor binding for the current execution step,
/// and the scheduling intents that authorize it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct ExecutionCustody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<ExecutionStepProcess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<ExecutionSupervisor>,
    #[serde(default, skip_serializing_if = "super::ExecutionStepState::is_empty")]
    pub intents: Box<super::ExecutionStepState>,
}

/// Whether the policy-selected Lab runner accepted a Cook before provisioning.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LabPreacceptanceState {
    Ready,
    Failed,
}

/// Why a refused Lab preacceptance continued the same attempt elsewhere.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LabPreacceptanceFallbackReason {
    LabPreacceptanceFailed,
}

/// The placement a refused preacceptance continued with, before any provider
/// execution was consumed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabPreacceptanceFallback {
    pub effective: homeboy_lab_contract::EffectiveExecutionPlacement,
    pub reason: LabPreacceptanceFallbackReason,
    pub provider_executions_consumed: u64,
}

/// Who offers a placement decision to [`AgentTaskRunRecord::adopt_execution_placement`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionPlacementSource {
    /// The controller-local decision of an unrouted submission (#11600).
    Submission,
    /// The Cook mission's recorded Lab dispatch, inherited by an attempt.
    CookMission,
    /// The route that dispatches this execution.
    Route,
    /// The one-shot explicit local continuation (#11897). Its transition
    /// validates the replacement before offering it.
    LocalContinuation,
}

/// Durable receipt of the Cook's Lab preacceptance probe for one attempt.
/// Written only by [`AgentTaskLifecycleStore::record_lab_preacceptance`].
///
/// [`AgentTaskLifecycleStore::record_lab_preacceptance`]: super::AgentTaskLifecycleStore::record_lab_preacceptance
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LabPreacceptanceReceipt {
    pub state: LabPreacceptanceState,
    pub decision: homeboy_lab_contract::ExecutionPlacementDecision,
    pub runner_id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<LabPreacceptanceFallback>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionStepProcess {
    pub intent_id: String,
    pub job_id: Option<String>,
    pub pid: u32,
    pub process_start_identity: Option<homeboy_core::process::ProcessStartIdentity>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ExecutionSupervisor {
    /// The attempt recorded its own daemon step job.
    Supervising {
        job_id: String,
        job_type: String,
        pinned_run_id: String,
    },
    /// The job was copied from the detached parent at registration. It is
    /// not evidence that this daemon job directly owns the attempt.
    Inherited { job_id: String },
}

impl ExecutionSupervisor {
    pub(crate) fn supervising(job_id: String, run_id: &str) -> Self {
        Self::Supervising {
            job_id,
            job_type: homeboy_core::daemon::step_job::STEP_JOB_TYPE.into(),
            pinned_run_id: run_id.into(),
        }
    }

    pub fn job_id(&self) -> &str {
        match self {
            Self::Supervising { job_id, .. } | Self::Inherited { job_id } => job_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskRecordHealthReason {
    MissingMetadata,
    MalformedMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskRecordHealthItem {
    pub run_id: String,
    pub reason: AgentTaskRecordHealthReason,
    pub remediation: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskRecordHealthSummary {
    pub schema: String,
    pub healthy: usize,
    pub malformed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub samples: Vec<AgentTaskRecordHealthItem>,
}

impl AgentTaskRecordHealthSummary {
    pub(crate) fn healthy() -> Self {
        Self {
            schema: AGENT_TASK_RECORD_HEALTH_SCHEMA.to_string(),
            ..Default::default()
        }
    }
}

/// What a terminal Cook accomplished, independent of whether it can resume.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CookTerminalOutcome {
    /// `refused_gate` names the failed gate when the PR is an incomplete
    /// draft of a refused candidate; it is absent for a verified publication.
    Published {
        pr: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refused_gate: Option<String>,
    },
    NoChange,
    AgentDeclined,
    GateRefused {
        gate: String,
    },
    Infrastructure {
        error_code: String,
    },
    SupersededByActiveCook {
        owner: super::ActiveCookWorkspaceOwner,
    },
    /// The task was resolved outside the Cook; `reason` names the evidence
    /// (#20209).
    ResolvedExternally {
        reason: String,
    },
}

/// The operator's explicit local continuation after a pre-provider failure
/// (#11897). It authorizes one new transport admission under the replacement
/// decision; the replacement run does not inherit it, so it is one-shot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalContinuationTransition {
    pub prior_decision_id: String,
    pub replacement_decision_id: String,
}

/// The placement evidence a resubmission keeps beside the stored decision.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct KeptPlacementEvidence {
    pub outcome: bool,
    pub transition: bool,
}

/// One `agent-task ship` decision recorded on a published Cook run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentTaskLandingEvent {
    pub at: String,
    pub event: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(remote = "Self")]
pub struct AgentTaskRunRecord {
    pub schema: String,
    pub run_id: String,
    pub plan_id: String,
    /// Monotonic run-level write revision, owned by the lifecycle store.
    ///
    /// Every committed write sets it to the stored revision plus one, whatever
    /// the caller supplied, and [`AgentTaskLifecycleStore::transition`] commits
    /// only while the stored revision still equals the caller's expected one.
    /// `0` means "never committed": an in-memory record that has not been
    /// written yet omits the field, and every stored record carries it (#15718).
    ///
    /// [`AgentTaskLifecycleStore::transition`]: super::AgentTaskLifecycleStore::transition
    #[serde(default, skip_serializing_if = "is_zero_revision")]
    pub revision: u64,
    pub submitted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub plan_path: String,
    /// Totals of the aggregate committed with this run, projected with it like
    /// `tasks` and `artifact_refs`. Present exactly when the run has an
    /// aggregate; the aggregate itself lives only in the run's SQLite row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totals: Option<crate::agent_task_scheduler::AgentTaskAggregateTotals>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<AgentTaskRunTask>,
    /// Provider response identities, in first-use order; never dispatch aliases.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub served_models: Vec<String>,
    /// Append-only operator steer receipts. Prompt text is not part of this record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steers: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<AgentTaskArtifactRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_handles: Vec<AgentTaskRunProviderHandle>,
    /// Latest bounded observation of the active provider, independent of liveness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_activity: Option<Box<ProviderActivitySnapshot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_executor_evidence: Option<AgentTaskLatestExecutorEvidence>,
    #[serde(default)]
    pub lifecycle: RunLifecycleRecord,
    /// The controller's Lab handoff. It, the execution custody, detached
    /// admission, run owners, Cook continuation, placement decision, Lab
    /// preacceptance and runner phase change only inside a typed transition, the one place
    /// holding the [`SealedWrite`] their setters require.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lab_handoff: Option<AgentTaskLabHandoff>,
    /// Runner-local or preacceptance authority, separate from accepted Lab custody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runner_binding: Option<Box<RunnerBinding>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runner_observation: Option<Box<RunnerObservation>>,
    /// Controller and runner phase, failure and recovery evidence.
    #[serde(default, skip_serializing_if = "super::runner_phase::is_unset")]
    runner_phase: Option<Box<super::RunnerPhase>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_run_id: Option<String>,
    /// Requests and evidence written only by cancellation transitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cancellation: Option<Box<RunCancellation>>,
    /// Custody is local to this execution; older rows have no recorded custody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_custody: Option<ExecutionCustody>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detached_handoff: Option<DetachedHandoff>,
    /// The owners holding this run, at most one per role (#19767).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    run_owners: Vec<super::StoredRunOwner>,
    /// Continuation a terminal Cook attempt owes; changes only through
    /// [`super::AgentTaskLifecycleStore::advance_cook_continuation`]. Boxed so
    /// records copied through deep Cook call stacks stay small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cook_continuation: Option<Box<CookContinuation>>,
    /// Execution budget of the latest continuation pass, excluding admission waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cook_continuation_deadline_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submission: Option<Box<super::RunSubmission>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cook_membership: Option<Box<super::CookMembership>>,
    /// Delivery facts, artifacts and outcome of the attempt, and what its
    /// publication recorded.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    cook_delivery: Option<Box<crate::agent_task_service::CookDeliveryRecord>>,
    /// The attempt index of the Cook whose alias resolved to this run. A view
    /// on returned records, never stored; exact run status leaves it unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cook_index: Option<Box<super::AgentTaskCookIndex>>,
    /// What the owning Cook declared for this attempt (#20062), copied from
    /// its recipe when the attempt registers with the Cook through the
    /// lifecycle store that owns both, so read-time classification never
    /// consults a recipe outside that store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cook_declaration: Option<CookDeclaration>,
    /// The exact base bound to a delivery repair by its queued submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_repair_base: Option<Box<crate::agent_task_schedule::DeliveryRepairBase>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cook_workspace_binding: Option<Box<super::CookWorkspaceBinding>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cook_baseline: Option<Box<super::CookBaseline>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_lineage: Option<Box<super::RetryLineage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    promotion_progress: Option<Box<super::PromotionProgress>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    promotion_progress_frames: Vec<super::PromotionProgressFrame>,
    #[serde(
        default,
        skip_serializing_if = "super::ReplacementGateExecution::is_empty"
    )]
    replacement_gate_execution: super::ReplacementGateExecution,
    /// The run's canonical execution placement decision. The record is its
    /// only owner; it changes only through
    /// [`AgentTaskRunRecord::adopt_execution_placement`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_placement_decision: Option<homeboy_lab_contract::ExecutionPlacementDecision>,
    /// Where the run verifiably executed, checked against the decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_placement_outcome: Option<homeboy_lab_contract::ExecutionPlacementOutcome>,
    /// The one explicit local continuation of a failed pre-provider route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_placement_transition: Option<LocalContinuationTransition>,
    /// Why this attempt's plan replaced an earlier routed decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_placement_invalidation:
        Option<Box<homeboy_lab_contract::ExecutionPlacementInvalidation>>,
    /// The Lab admission this queued attempt waits in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission_wait: Option<Box<super::AdmissionWait>>,
    /// Cook-owned Lab preacceptance receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lab_preacceptance: Option<LabPreacceptanceReceipt>,
    /// `recover`'s takeover from an owner that only waited for admission
    /// (#20094); set only by the typed admission-wait takeover transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission_wait_takeover: Option<super::AdmissionWaitTakeover>,
    /// The operator's re-placement of this attempt's queued gates (#20563);
    /// set only by the typed gate-replacement transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gate_replacement: Option<super::GateReplacement>,
    /// Accepted Lab gate jobs that can outlive their controller worker.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) owned_gate_jobs: std::collections::BTreeMap<String, OwnedGateJob>,
    /// Controller-owned progress for an externally prepared candidate being
    /// verified against this durable cook run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_adoption: Option<AgentTaskCandidateAdoptionAttempt>,
    /// `agent-task ship` decisions for this run's publication, appended before
    /// each side effect so a later landing run resumes from them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landing_events: Vec<AgentTaskLandingEvent>,
    /// Owning run for `candidate_adoption` when status was resolved through a
    /// Cook alias. Exact run status leaves this unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption_run_id: Option<String>,
    /// Independent acceptance is deliberately separate from provider, review,
    /// promotion, and gate state. It is the only acceptance authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<AgentTaskAcceptanceRecord>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    candidate_acceptance: Option<Box<super::CandidateAcceptance>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    terminal_evidence: Option<Box<super::TerminalEvidence>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    materialization: Option<Box<super::Materialization>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    controller_record: Option<Box<super::ControllerRecord>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    cook_progress: Option<Box<super::cook_progress::RecordedCookProgress>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::agent_task_service::inline_only"
    )]
    pub(super) provider_executions: Option<Box<super::provider_ledger::ProviderExecutionLedger>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<WorkspaceIdentity>,
    #[serde(default)]
    pub workspace_lifecycle_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_owner_lease: Option<WorkspaceOwnerLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_claim: Option<WorkspaceClaim>,
    #[serde(default, skip_serializing_if = "super::RunAnnotations::is_null")]
    pub(super) metadata: super::RunAnnotations,
    /// Opt-in self-review evidence for this run's candidate (#19588).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_review: Option<crate::agent_task_self_review::AgentTaskSelfReview>,
    /// The latest Homeboy-harvested candidate commit of this run (#16303).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<crate::agent_task::AgentTaskCandidate>,
    /// The bounded terminal projection of this run's runner job (#20498);
    /// read through [`Self::runner_job_terminal`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) runner_job_terminal: Option<super::RunnerJobTerminal>,
    /// The stored record this copy was read from, so a commit that loses its
    /// revision race can rebase the caller's own changes onto the fresh
    /// record instead of failing (#17777). Never serialized.
    #[serde(skip)]
    pub(crate) read_base: RecordReadBase,
    /// Runner job events the write carrying this record observed, replayed
    /// into the control-plane event ledger by that write (#20498). Never
    /// serialized; the record stores only their bounded projection.
    #[serde(skip)]
    pub(super) observed_runner_job_events: ObservedRunnerJobEvents,
}

/// Write-time input behind [`AgentTaskRunRecord::observed_runner_job_events`].
/// It is not record content, so it never affects equality.
#[derive(Debug, Clone, Default)]
pub(crate) struct ObservedRunnerJobEvents(pub(crate) Vec<homeboy_core::api_jobs::JobEvent>);

impl PartialEq for ObservedRunnerJobEvents {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// The as-read snapshot behind [`AgentTaskRunRecord::read_base`]. It is
/// bookkeeping, not record content, so it never affects equality.
#[derive(Debug, Clone, Default)]
pub(crate) struct RecordReadBase(pub(crate) Option<std::sync::Arc<AgentTaskRunRecord>>);

impl PartialEq for RecordReadBase {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl AgentTaskRunRecord {
    /// This record, carrying itself as the base later commits rebase from.
    pub(crate) fn with_read_base(mut self) -> Self {
        let mut base = self.clone();
        base.read_base = RecordReadBase::default();
        self.read_base = RecordReadBase(Some(std::sync::Arc::new(base)));
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskAcceptanceRequirement {
    pub authority: String,
    pub policy: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskAcceptanceVerdict {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskAcceptanceRecord {
    pub requirement: AgentTaskAcceptanceRequirement,
    pub verdict: AgentTaskAcceptanceVerdict,
    /// Exact promoted content accepted by the authority. A commit SHA alone is
    /// insufficient because a dirty worktree can change without moving HEAD.
    pub candidate: crate::agent_task_promotion::AgentTaskCandidateFingerprint,
    pub base_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<super::acceptance_verifier::AgentTaskAcceptanceVerifierProvenance>,
    /// The complete signed authority response. This is the canonical durable
    /// attestation used to revalidate acceptance after a controller restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<super::acceptance_verifier::AgentTaskAcceptanceAttestation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<AgentTaskAcceptanceHistory>,
    /// A rejection permits exactly one explicit repair continuation for this
    /// candidate. A changed candidate invalidates the verdict and resets it.
    #[serde(default)]
    pub repair_attempts: u8,
    /// What the reviewer asked the repair to address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_feedback: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskAcceptanceHistory {
    pub verdict: AgentTaskAcceptanceVerdict,
    pub candidate: crate::agent_task_promotion::AgentTaskCandidateFingerprint,
    pub base_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<super::acceptance_verifier::AgentTaskAcceptanceVerifierProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<super::acceptance_verifier::AgentTaskAcceptanceAttestation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
}

impl AgentTaskAcceptanceRecord {
    pub(crate) fn pending(
        requirement: AgentTaskAcceptanceRequirement,
        candidate: crate::agent_task_promotion::AgentTaskCandidateFingerprint,
        base_sha: String,
    ) -> Self {
        Self {
            requirement,
            verdict: AgentTaskAcceptanceVerdict::Pending,
            candidate,
            base_sha,
            actor: None,
            recorded_at: None,
            provider_ref: None,
            verifier: None,
            attestation: None,
            signature: None,
            key_id: None,
            evidence_refs: Vec::new(),
            history: Vec::new(),
            repair_attempts: 0,
            repair_feedback: None,
        }
    }

    /// The feedback a repair of this rejected candidate must address.
    pub(crate) fn rejection_feedback(&self) -> Option<&str> {
        self.repair_feedback.as_deref().filter(|feedback| {
            self.verdict == AgentTaskAcceptanceVerdict::Rejected && !feedback.is_empty()
        })
    }

    pub(crate) fn matches_candidate(
        &self,
        candidate: &crate::agent_task_promotion::AgentTaskCandidateFingerprint,
        base_sha: &str,
    ) -> bool {
        &self.candidate == candidate && self.base_sha == base_sha
    }

    pub(crate) fn archive(&mut self) {
        if self.verdict != AgentTaskAcceptanceVerdict::Pending {
            self.history.push(AgentTaskAcceptanceHistory {
                verdict: self.verdict,
                candidate: self.candidate.clone(),
                base_sha: self.base_sha.clone(),
                actor: self.actor.clone(),
                recorded_at: self.recorded_at.clone(),
                provider_ref: self.provider_ref.clone(),
                verifier: self.verifier.clone(),
                attestation: self.attestation.clone(),
                signature: self.signature.clone(),
                key_id: self.key_id.clone(),
                evidence_refs: self.evidence_refs.clone(),
            });
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCandidateAdoptionAttempt {
    pub candidate_sha: String,
    pub ai_model: String,
    pub state: String,
    pub phase: String,
    pub active_gate: String,
    pub started_at: String,
    pub updated_at: String,
    pub heartbeat_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_process_group: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gate_output_tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_last_progress_ms_ago: Option<u128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_progress: Option<homeboy_engine_primitives::command::CommandProgress>,
    #[serde(default)]
    pub resume_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_requested_at: Option<String>,
    /// Durable controller outcome for idempotent adoption replay. A completed
    /// adoption can legitimately be non-green when remediation was blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation_status_command: Option<String>,
    /// The recovery-step intent current when this adoption started. The
    /// adoption is newer evidence than that step, so the step's failure is
    /// superseded history, not the run's blocker (#18812).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_recovery_intent: Option<String>,
}

impl AgentTaskCandidateAdoptionAttempt {
    pub fn is_active(&self) -> bool {
        self.state == "verification_running"
    }
}

/// Durable authority for a controller-to-Lab runner handoff. This lives on the
/// controller record because it remains authoritative across transport loss.
/// `state` alone decides who owns the run: the controller while the handoff is
/// pending or expired, the runner daemon once it is accepted. An accepted
/// handoff is the one owner of the run's runner and runner-job identity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskLabHandoff {
    pub(crate) state: AgentTaskLabHandoffState,
    pub runner_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_deadline_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expired_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct RunnerBinding {
    runner_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct RunnerObservation {
    pub(crate) status: Option<homeboy_core::api_jobs::JobStatus>,
    pub(crate) disconnected: bool,
    pub(crate) execution: Option<homeboy_core::runner_execution_envelope::RunnerExecutionRecord>,
    pub(crate) synchronization: Option<RunnerSynchronization>,
    /// Sealed, unlike the fields above: see [`super::ProviderExecution`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_execution: Option<Box<super::ProviderExecution>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunnerSynchronization {
    Pending,
    Projected { error_sequence: Option<u64> },
    CandidatePreserved { error_sequence: u64 },
}

/// An immutable runner repair emitted by Lab admission before provider work.
///
/// The action stores structured inputs and renders its own argv. Consumers must
/// deserialize and validate this type instead of promoting diagnostic text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskLabRuntimeRecovery {
    pub schema: String,
    pub runner_id: String,
    pub requested_build_identity: String,
    pub build_ref: String,
}

impl AgentTaskLabRuntimeRecovery {
    pub fn refresh_homeboy(
        runner_id: impl Into<String>,
        requested_build_identity: impl Into<String>,
        build_ref: impl Into<String>,
    ) -> Self {
        Self {
            schema: AGENT_TASK_LAB_RUNTIME_RECOVERY_SCHEMA.to_string(),
            runner_id: runner_id.into(),
            requested_build_identity: requested_build_identity.into(),
            build_ref: build_ref.into(),
        }
    }

    pub fn is_valid(&self) -> bool {
        self.schema == AGENT_TASK_LAB_RUNTIME_RECOVERY_SCHEMA
            && !self.runner_id.trim().is_empty()
            && !self.requested_build_identity.trim().is_empty()
            && !self.build_ref.trim().is_empty()
    }

    pub fn command(&self) -> String {
        format!(
            "homeboy runner refresh-homeboy {} --ref {}",
            homeboy_core::error::posix_quote_arg(&self.runner_id),
            homeboy_core::error::posix_quote_arg(&self.build_ref),
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AgentTaskLabHandoffState {
    Pending,
    Accepted,
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookIndex {
    #[serde(default = "cook_index_schema")]
    pub schema: String,
    pub cook_id: String,
    pub latest_run_id: String,
    /// The latest completed attempt with controller-validated canonical patch
    /// bytes. Unlike `latest_run_id`, empty retries never replace this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_substantive_candidate: Option<AgentTaskCookLatestSubstantiveCandidate>,
    /// Mission-level cancellation is durable authority over later Cook attempt
    /// admission and completion projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancellation_fence: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AgentTaskCookIndexAttempt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookLatestSubstantiveCandidate {
    pub schema: String,
    pub run_id: String,
    pub attempt: u32,
    pub task_id: String,
    pub candidate: crate::agent_task::AgentTaskCandidate,
    pub integrity: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion_provenance: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_provenance: Option<Value>,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookIndexAttempt {
    pub attempt: u32,
    pub run_id: String,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OwnedGateJob {
    pub runner_id: String,
    pub child_run_id: String,
}

fn is_zero_revision(revision: &u64) -> bool {
    *revision == 0
}

fn cook_index_schema() -> String {
    schemas::COOK_INDEX.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskLatestExecutorEvidence {
    pub task_id: String,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub input_ref: AgentTaskEvidenceRef,
    pub normalized_output_ref: AgentTaskEvidenceRef,
    pub outcome_ref: AgentTaskEvidenceRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub component_contracts: Vec<AgentTaskComponentContract>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_component_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub typed_artifact_expectations: Vec<String>,
}

impl AgentTaskLatestExecutorEvidence {
    pub(crate) fn refs(&self) -> [AgentTaskEvidenceRef; 3] {
        [
            self.input_ref.clone(),
            self.normalized_output_ref.clone(),
            self.outcome_ref.clone(),
        ]
    }
}

/// Cook progress phases the controller owns before a runner job is bound.
/// A fresh heartbeat in one of these keeps the stale-run watchdog off the run.
/// `run_cook_startup_phase` asserts every startup phase it runs is listed, so
/// a new phase cannot silently leave its runs exposed to cancellation.
pub(crate) const CONTROLLER_PRE_PROVIDER_PHASES: &[&str] = &[
    "durable_identity",
    "destination_resolution",
    "destination_provisioning",
    "lab_preacceptance",
    "workspace_provider_canonicalization",
    "prior_attempt_candidate_preservation",
    "workspace_base_preflight",
    "workspace_base_capture",
    "workspace_base_convergence",
    "workspace_disk_pressure",
    "workspace_capacity_reservation",
    "worktree_provider_lookup",
    "worktree_provider_ensure",
    "gate_toolchain_preflight",
    "dependency_tool_preflight",
    "repro_base_check",
    crate::agent_task_service::cook_test_baseline::PHASE,
    "provider_ready",
    "provider_start",
    "retry",
    "in_flight",
];

impl AgentTaskRunRecord {
    /// A freshly submitted run: `Queued`, never committed (revision `0`), with
    /// an empty task list and no evidence. Every run starts here; its state
    /// moves only through the lifecycle store's transitions afterwards.
    pub fn new_queued(
        run_id: impl Into<String>,
        plan_id: impl Into<String>,
        plan_path: impl Into<String>,
        submitted_at: impl Into<String>,
    ) -> Self {
        Self {
            schema: schemas::RUN.to_string(),
            run_id: run_id.into(),
            plan_id: plan_id.into(),
            revision: 0,
            submitted_at: submitted_at.into(),
            updated_at: None,
            plan_path: plan_path.into(),
            totals: None,
            tasks: Vec::new(),
            served_models: Vec::new(),
            steers: Vec::new(),
            artifact_refs: Vec::new(),
            provider_handles: Vec::new(),
            provider_activity: None,
            latest_executor_evidence: None,
            lifecycle: RunLifecycleRecord::with_execution_state(RunExecutionState::Queued),
            lab_handoff: None,
            runner_binding: None,
            runner_phase: None,
            runner_observation: None,
            remote_workspace: None,
            remote_run_id: None,
            execution_custody: None,
            detached_handoff: None,
            run_owners: Vec::new(),
            cook_continuation: None,
            delivery_repair_base: None,
            cancellation: None,
            promotion_progress: None,
            promotion_progress_frames: Vec::new(),
            replacement_gate_execution: Default::default(),
            cook_workspace_binding: None,
            cook_baseline: None,
            retry_lineage: None,
            cook_continuation_deadline_seconds: None,
            submission: None,
            cook_membership: None,
            cook_delivery: None,
            cook_index: None,
            cook_declaration: None,
            execution_placement_decision: None,
            execution_placement_outcome: None,
            execution_placement_transition: None,
            execution_placement_invalidation: None,
            admission_wait: None,
            lab_preacceptance: None,
            admission_wait_takeover: None,
            gate_replacement: None,
            owned_gate_jobs: Default::default(),
            candidate_adoption: None,
            landing_events: Vec::new(),
            adoption_run_id: None,
            acceptance: None,
            candidate_acceptance: None,
            terminal_evidence: None,
            materialization: None,
            controller_record: None,
            cook_progress: None,
            provider_executions: None,
            workspace_identity: None,
            workspace_lifecycle_revision: 0,
            workspace_owner_lease: None,
            workspace_claim: None,
            metadata: Default::default(),
            self_review: None,
            candidate: None,
            read_base: RecordReadBase::default(),
            runner_job_terminal: None,
            observed_runner_job_events: ObservedRunnerJobEvents::default(),
        }
    }

    /// A run with what its submission bound and its detached Cook admission,
    /// the only way a new record starts out holding either.
    pub(crate) fn new_submission(
        run_id: impl Into<String>,
        plan_id: impl Into<String>,
        plan_path: impl Into<String>,
        submitted_at: impl Into<String>,
        submission: super::RunSubmission,
        detached_handoff: Option<DetachedHandoff>,
    ) -> Self {
        Self {
            submission: Some(Box::new(submission)),
            detached_handoff,
            ..Self::new_queued(run_id, plan_id, plan_path, submitted_at)
        }
    }

    /// Derive the terminal outcome from the current execution and delivery facts.
    pub fn terminal_outcome(&self) -> Option<CookTerminalOutcome> {
        use crate::agent_task_service::CookDeliveryBlockerCode;
        if !self.lifecycle.execution.state.is_terminal() {
            return None;
        }
        let delivery = self.cook_delivery().delivery();
        let refused_gate = delivery.as_ref().and_then(|delivery| {
            delivery
                .gates
                .iter()
                .find(|gate| gate.state == crate::agent_task_gate::AgentTaskGateStatus::Failed)
                .map(|gate| {
                    gate.id
                        .clone()
                        .unwrap_or_else(|| "unnamed_gate".to_string())
                })
                .or_else(|| {
                    delivery
                        .blocker
                        .as_ref()
                        .filter(|blocker| {
                            blocker.code == CookDeliveryBlockerCode::Gate(GateVerdict::GateFailed)
                        })
                        .map(|blocker| blocker.message.clone())
                })
        });
        Some(
            if let Some(owner) = self
                .cook_workspace_binding()
                .and_then(|binding| binding.superseded_by_active_cook.as_ref())
            {
                CookTerminalOutcome::SupersededByActiveCook {
                    owner: owner.clone(),
                }
            } else if let Some(blocker) = delivery
                .as_ref()
                .and_then(|delivery| delivery.blocker.as_ref())
                .filter(|blocker| blocker.code == CookDeliveryBlockerCode::ResolvedExternally)
            {
                CookTerminalOutcome::ResolvedExternally {
                    reason: blocker.message.clone(),
                }
            } else if let Some(publication) = delivery
                .as_ref()
                .and_then(|delivery| delivery.publication.as_ref())
                .filter(|publication| publication.published && publication.pr_identity().is_some())
            {
                CookTerminalOutcome::Published {
                    pr: publication
                        .pr_url
                        .clone()
                        .or_else(|| publication.pr_identity())
                        .expect("published receipt has PR identity"),
                    refused_gate,
                }
            } else if let Some(gate) = refused_gate {
                CookTerminalOutcome::GateRefused { gate }
            } else if delivery.as_ref().is_some_and(|delivery| {
                delivery.blocker.as_ref().is_some_and(|blocker| {
                    blocker.code == CookDeliveryBlockerCode::ReviewFormIncomplete
                })
            }) {
                CookTerminalOutcome::AgentDeclined
            } else if delivery
                .as_ref()
                .is_some_and(|delivery| delivery.is_no_change())
            {
                CookTerminalOutcome::NoChange
            } else {
                CookTerminalOutcome::Infrastructure {
                    error_code: self
                        .runner_phase()
                        .failure_code()
                        .map(str::to_string)
                        .or_else(|| {
                            delivery
                                .as_ref()
                                .and_then(|delivery| delivery.blocker.as_ref())
                                .map(|blocker| {
                                    blocker
                                        .cause
                                        .clone()
                                        .unwrap_or_else(|| blocker.code.as_str().to_string())
                                })
                        })
                        .unwrap_or_else(|| "terminal_without_delivery".to_string()),
                }
            },
        )
    }

    /// Merge response identities without changing their first-use ordering.
    pub(crate) fn record_served_models(
        &mut self,
        models: impl IntoIterator<Item = String>,
    ) -> bool {
        let mut changed = false;
        for model in models {
            let model = model.trim();
            if !model.is_empty() && !self.served_models.iter().any(|known| known == model) {
                self.served_models.push(model.to_string());
                changed = true;
            }
        }
        changed
    }

    /// The stored run state.
    pub fn state(&self) -> RunExecutionState {
        self.lifecycle.execution.state
    }

    /// Assign the lifecycle execution state through the transition writer.
    pub(crate) fn write_state(&mut self, state: RunExecutionState, _: StateWriteAuthority) {
        self.lifecycle.execution.state = state;
    }

    /// Fixture-only state assignment for tests that build records in a given
    /// state without driving them through the lifecycle. Never compiled into a
    /// production binary.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_state_for_test(&mut self, state: RunExecutionState) {
        self.lifecycle.execution.state = state;
    }

    /// Builder form of [`Self::set_state_for_test`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_state_for_test(mut self, state: RunExecutionState) -> Self {
        self.lifecycle.execution.state = state;
        self
    }

    /// Durable proof that execution reached the agent, not merely that the
    /// Cook reserved a workspace or submitted a runner job.
    pub(crate) fn has_cook_agent_progress(&self) -> bool {
        self.has_recorded_provider_progress()
            || self.provider_executions_consumed() > 0
            || self.has_harvested_candidate()
    }

    pub(crate) fn has_harvested_candidate(&self) -> bool {
        self.candidate
            .as_ref()
            .is_some_and(|candidate| candidate.candidate_sha != candidate.base_sha)
    }

    /// Preserve completed provider work across transport failure (#9377).
    /// Acceptance alone is not completed-work evidence.
    pub(crate) fn has_recorded_provider_progress(&self) -> bool {
        !self.provider_handles.is_empty()
            || matches!(
                self.state(),
                RunExecutionState::Succeeded
                    | RunExecutionState::CandidateRecoverable
                    | RunExecutionState::PartialFailure
            )
    }

    /// Whether runner placement was recorded without any execution ever taking
    /// ownership or producing durable work. A leftover `runner_job_id` is not
    /// ownership once the runner's live-job view is authoritatively idle.
    pub(crate) fn is_ownerless_zero_artifact_queued_runner_record(&self) -> bool {
        self.lifecycle.execution.state == RunExecutionState::Queued
            && self.runner_id().is_some()
            && self.runner_job_id().is_some()
            && self.lab_handoff.is_none()
            && self.run_owner(RunOwnerRole::Runner).is_none()
            && !self.has_planned_runner_execution()
            && !self.has_live_execution_step_owner()
            && self.totals.is_none()
            && self.artifact_refs.is_empty()
            && self.provider_handles.is_empty()
            && self.latest_executor_evidence.is_none()
            && self.candidate_adoption.is_none()
            && self.provider_executions().is_empty()
    }

    /// Ownerless queued runner residue whose runner has already proved zero live
    /// jobs. Runner-generation reconcile cannot mutate this durable record.
    pub(crate) fn is_locally_reconcilable_after_runner_idle(&self) -> bool {
        self.is_ownerless_zero_artifact_queued_runner_record()
            && self.runner_id().is_some_and(|runner_id| {
                super::runner_live_job_authority(runner_id) == super::RunnerLiveJobAuthority::Idle
            })
    }

    pub(crate) fn lab_handoff_validation_error(&self) -> Option<&'static str> {
        self.lab_handoff
            .as_ref()
            .and_then(AgentTaskLabHandoff::validation_error)
    }

    pub fn lab_handoff(&self) -> Option<&AgentTaskLabHandoff> {
        self.lab_handoff.as_ref()
    }

    pub(crate) fn set_lab_handoff(
        &mut self,
        _: &SealedWrite,
        handoff: Option<AgentTaskLabHandoff>,
    ) {
        self.lab_handoff = handoff;
    }

    pub(crate) fn record_runner_metadata(&mut self, write: &SealedWrite, reclaimed_stale: bool) {
        self.hand_run_owner_to_current_process(write, super::RunOwnerRole::Runner);
        self.runner_phase_mut(write).reclaimed_stale_running = reclaimed_stale;
    }

    /// A controller cannot infer progress from a runner connection that is no
    /// longer available. Record the disconnect as evidence, keeping the last
    /// confirmed heartbeat; staleness is derived from it on read.
    pub(crate) fn annotate_runner_disconnected(&mut self, write: &SealedWrite) {
        if self.lifecycle.execution.state != RunExecutionState::Running || !self.is_runner_backed()
        {
            return;
        }
        self.runner_observation_mut().disconnected = true;
        self.runner_phase_mut(write).retryable = Some(true);
    }

    /// A reachable runner job is authoritative liveness evidence. Clear only
    /// the controller's disconnect evidence, not unrelated metadata.
    pub(crate) fn record_runner_reachable(&mut self, write: &SealedWrite) {
        self.runner_observation_mut().disconnected = false;
        self.runner_phase_mut(write).retryable = None;
    }

    pub fn runner_phase(&self) -> &super::RunnerPhase {
        static EMPTY: std::sync::OnceLock<super::RunnerPhase> = std::sync::OnceLock::new();
        self.runner_phase
            .as_deref()
            .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
    }

    /// The runner's resource-guard stop, wherever the run recorded it.
    pub(crate) fn resource_guard_stop(&self) -> Option<homeboy_runner_contract::ResourceGuardStop> {
        self.runner_phase()
            .resource_guard_stop()
            .or_else(|| {
                self.terminal_evidence()
                    .recovered_controller_disconnect
                    .as_ref()
                    .and_then(homeboy_runner_contract::find_resource_guard_stop)
            })
            .or_else(|| homeboy_runner_contract::find_resource_guard_stop(self.metadata()))
    }

    pub(crate) fn runner_phase_mut(&mut self, _: &SealedWrite) -> &mut super::RunnerPhase {
        self.runner_phase.get_or_insert_with(Box::default)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn runner_phase_for_test(&mut self) -> &mut super::RunnerPhase {
        self.runner_phase_mut(&SealedWrite::for_test())
    }

    /// Drop the recorded pre-execution failure once later evidence replaces it.
    pub(crate) fn retire_pre_execution_failure(&mut self, write: &SealedWrite) -> Option<Value> {
        let failure = self.runner_phase_mut(write).pre_execution_failure.take();
        self.retire_pre_execution_outcome(write);
        failure
    }

    /// Retire the Cook outcome a pre-execution failure recorded once that
    /// failure no longer describes the run.
    pub(crate) fn retire_pre_execution_outcome(&mut self, write: &SealedWrite) {
        if self.cook_delivery().reports_pre_execution_failure() {
            self.cook_delivery_mut(write).write_outcome(None);
        }
    }

    /// The run's delivery; empty when none is recorded.
    pub fn cook_delivery(&self) -> &crate::agent_task_service::CookDeliveryRecord {
        static EMPTY: std::sync::OnceLock<crate::agent_task_service::CookDeliveryRecord> =
            std::sync::OnceLock::new();
        self.cook_delivery
            .as_deref()
            .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
    }

    /// Keep the delivery this store recorded when a record imported from another
    /// store carries none of its own.
    pub(crate) fn keep_cook_delivery_from(&mut self, _: &SealedWrite, stored: Option<&Self>) {
        if self.cook_delivery.is_none() {
            self.cook_delivery = stored.and_then(|stored| stored.cook_delivery.clone());
        }
    }

    /// What accepting the run's candidate depends on; empty when nothing is
    /// recorded.
    pub fn candidate_acceptance(&self) -> &super::CandidateAcceptance {
        static EMPTY: std::sync::OnceLock<super::CandidateAcceptance> = std::sync::OnceLock::new();
        self.candidate_acceptance
            .as_deref()
            .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
    }

    pub(crate) fn candidate_acceptance_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut super::CandidateAcceptance {
        self.candidate_acceptance.get_or_insert_with(Box::default)
    }

    /// Keep what this store recorded when a record imported from another store
    /// replaces it.
    pub(crate) fn keep_candidate_acceptance_from(
        &mut self,
        _: &SealedWrite,
        stored: Option<&Self>,
    ) {
        if let Some(stored) = stored.and_then(|stored| stored.candidate_acceptance.clone()) {
            self.candidate_acceptance = Some(stored);
        }
    }

    pub(crate) fn has_candidate_acceptance(&self) -> bool {
        self.candidate_acceptance.is_some()
    }

    /// What ending or recovering the run left behind; empty when nothing is
    /// recorded.
    pub fn terminal_evidence(&self) -> &super::TerminalEvidence {
        static EMPTY: std::sync::OnceLock<super::TerminalEvidence> = std::sync::OnceLock::new();
        self.terminal_evidence
            .as_deref()
            .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
    }

    pub(crate) fn terminal_evidence_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut super::TerminalEvidence {
        self.terminal_evidence.get_or_insert_with(Box::default)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn terminal_evidence_for_test(&mut self) -> &mut super::TerminalEvidence {
        self.terminal_evidence_mut(&SealedWrite::for_test())
    }

    /// Replace `stored`'s evidence with this record's own, recording an empty
    /// one when it has none.
    pub(crate) fn replace_terminal_evidence_of(&mut self, _: &SealedWrite, stored: Option<&Self>) {
        if stored.is_some_and(Self::has_terminal_evidence) {
            self.terminal_evidence.get_or_insert_with(Box::default);
        }
    }

    pub(crate) fn has_terminal_evidence(&self) -> bool {
        self.terminal_evidence.is_some()
    }

    /// Where the run's source and services were placed; empty when nothing is
    /// recorded.
    pub fn materialization(&self) -> &super::Materialization {
        static EMPTY: std::sync::OnceLock<super::Materialization> = std::sync::OnceLock::new();
        self.materialization
            .as_deref()
            .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
    }

    pub(crate) fn materialization_mut(&mut self, _: &SealedWrite) -> &mut super::Materialization {
        self.materialization.get_or_insert_with(Box::default)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn materialization_for_test(&mut self) -> &mut super::Materialization {
        self.materialization_mut(&SealedWrite::for_test())
    }

    /// Replace `stored`'s materialization with this record's own, recording an
    /// empty one when it has none.
    pub(crate) fn replace_materialization_of(&mut self, _: &SealedWrite, stored: Option<&Self>) {
        if stored.is_some_and(Self::has_materialization) {
            self.materialization.get_or_insert_with(Box::default);
        }
    }

    pub(crate) fn has_materialization(&self) -> bool {
        self.materialization.is_some()
    }

    /// What the controller recorded about the run; empty when nothing is.
    pub fn controller_record(&self) -> &super::ControllerRecord {
        static EMPTY: std::sync::OnceLock<super::ControllerRecord> = std::sync::OnceLock::new();
        self.controller_record
            .as_deref()
            .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
    }

    /// The controller failure that keeps this run from succeeding.
    pub fn controller_failure(&self) -> Option<&super::CookControllerFailure> {
        self.controller_record().failure.as_ref()
    }

    pub(crate) fn controller_record_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut super::ControllerRecord {
        self.controller_record.get_or_insert_with(Box::default)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn controller_record_for_test(&mut self) -> &mut super::ControllerRecord {
        self.controller_record_mut(&SealedWrite::for_test())
    }

    /// Replace `stored`'s controller record with this record's own, recording
    /// an empty one when it has none.
    pub(crate) fn replace_controller_record_of(&mut self, _: &SealedWrite, stored: Option<&Self>) {
        if stored.is_some_and(Self::has_controller_record) {
            self.controller_record.get_or_insert_with(Box::default);
        }
    }

    pub(crate) fn has_controller_record(&self) -> bool {
        self.controller_record.is_some()
    }

    /// Keep who asked for `stored`, refusing another caller.
    pub(crate) fn keep_client_from(&mut self, write: &SealedWrite, stored: &Self) -> Result<()> {
        let Some(client) = &stored.controller_record().client else {
            return Ok(());
        };
        let run_id = self.run_id.clone();
        self.controller_record_mut(write)
            .client
            .get_or_insert_with(Default::default)
            .keep(client, &run_id)
    }

    /// What the Cook's controller last reported, if it still applies.
    pub fn cook_progress(&self) -> Option<&super::CookProgress> {
        self.cook_progress.as_deref()?.current.as_ref()
    }

    pub fn cook_progress_phase(&self) -> Option<&str> {
        self.cook_progress().map(|progress| progress.phase.as_str())
    }

    pub(crate) fn set_cook_progress(
        &mut self,
        _: &SealedWrite,
        progress: Option<super::CookProgress>,
    ) {
        self.cook_progress.get_or_insert_with(Box::default).current = progress;
    }

    /// The recorded progress, starting an empty one that was just updated.
    #[cfg(any(test, feature = "test-support"))]
    pub fn cook_progress_for_test(&mut self) -> &mut super::CookProgress {
        self.cook_progress
            .get_or_insert_with(Box::default)
            .current
            .get_or_insert_with(|| super::CookProgress::at_phase(""))
    }

    /// Keep `stored`'s Cook progress where this record reports none.
    pub(crate) fn keep_cook_progress_from(&mut self, _: &SealedWrite, stored: Option<&Self>) {
        if self.cook_progress().is_none() {
            self.cook_progress = stored.and_then(|stored| stored.cook_progress.clone());
        }
    }

    pub(crate) fn has_cook_progress(&self) -> bool {
        self.cook_progress.is_some()
    }

    pub(crate) fn has_cook_delivery(&self) -> bool {
        self.cook_delivery.is_some()
    }

    /// Load the promotion report this copy of the record holds only by
    /// reference, from the artifact root of the store it was read from.
    pub(crate) fn resolve_promotion_payload(&mut self, root: &std::path::Path) -> Result<()> {
        if let Some(promotion) = self
            .cook_delivery
            .as_deref_mut()
            .and_then(|delivery| delivery.artifacts_mut().promotion.as_mut())
        {
            *promotion =
                homeboy_core::observation::store::metadata_payloads::resolve_metadata_payload(
                    promotion, root,
                )?;
        }
        Ok(())
    }

    pub(crate) fn cook_delivery_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut crate::agent_task_service::CookDeliveryRecord {
        self.cook_delivery.get_or_insert_with(Box::default)
    }

    /// Replace the run's delivery with its stored JSON form.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_cook_delivery_for_test(&mut self, delivery: Value) {
        *self.cook_delivery_for_test() =
            serde_json::from_value(delivery).expect("Cook delivery record");
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn cook_delivery_for_test(&mut self) -> &mut crate::agent_task_service::CookDeliveryRecord {
        self.cook_delivery_mut(&SealedWrite::for_test())
    }

    /// Whether the controller is materializing the run's source checkout.
    pub(crate) fn is_materializing_source(&self) -> bool {
        self.runner_phase().phase.as_deref() == Some("source_materialization")
    }

    pub(crate) fn owner_process_is_running(&self) -> bool {
        self.run_owner(RunOwnerRole::Runner)
            .is_some_and(|owner| owner.liveness() == OwnerLiveness::Live)
    }

    /// Durable step custody replaces the caller's expiring retry lease.
    pub(crate) fn has_live_execution_step_owner(&self) -> bool {
        super::run_owner::has_live_execution_step_owner(self)
    }

    /// Probe the current controller process, not its provider children.
    /// Provider completion does not release the controller's ownership.
    pub fn execution_step_process(&self) -> Option<&ExecutionStepProcess> {
        self.execution_custody.as_ref()?.step.as_ref()
    }

    pub(crate) fn current_execution_step_process(&self) -> Option<&ExecutionStepProcess> {
        let intent = self.current_execution_intent_id()?;
        self.execution_step_process()
            .filter(|step| step.intent_id == intent)
    }

    pub fn execution_supervisor(&self) -> Option<&ExecutionSupervisor> {
        self.execution_custody.as_ref()?.supervisor.as_ref()
    }

    pub fn detached_handoff(&self) -> Option<&DetachedHandoff> {
        self.detached_handoff.as_ref()
    }

    pub fn detached_admission(&self) -> Option<&DetachedAdmission> {
        self.detached_handoff().map(|handoff| &handoff.admission)
    }

    /// The daemon-owned admission this detached root was created from.
    pub fn unmaterialized_admission(&self) -> Option<&UnmaterializedAdmission> {
        self.detached_handoff()?.unmaterialized.as_ref()
    }

    pub(crate) fn unmaterialized_admission_mut(
        &mut self,
        _: &SealedWrite,
    ) -> Option<&mut UnmaterializedAdmission> {
        self.detached_handoff.as_mut()?.unmaterialized.as_mut()
    }

    pub(super) fn detached_handoff_mut(&mut self, _: &SealedWrite) -> Option<&mut DetachedHandoff> {
        self.detached_handoff.as_mut()
    }

    pub(crate) fn set_detached_handoff(
        &mut self,
        _: &SealedWrite,
        handoff: Option<DetachedHandoff>,
    ) {
        self.detached_handoff = handoff;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn detached_handoff_for_test(&mut self) -> &mut DetachedHandoff {
        self.detached_handoff
            .get_or_insert_with(|| DetachedHandoff::new(DetachedAdmission::PreSupervisor))
    }

    /// Make this record an unmaterialized admission root in `state`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_unmaterialized_admission_for_test(
        &mut self,
        state: UnmaterializedAdmissionState,
        reason: &str,
        binding: Value,
    ) {
        let handoff = self.detached_handoff_for_test();
        handoff.admission = DetachedAdmission::Unmaterialized;
        handoff.unmaterialized = Some(UnmaterializedAdmission {
            state,
            requested_state: state,
            reason: reason.to_string(),
            binding,
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_detached_handoff_for_test(&mut self, handoff: Option<DetachedHandoff>) {
        self.detached_handoff = handoff;
    }

    /// What the owning Cook declared for this attempt, or `None` for a run
    /// outside any Cook or registered without a readable recipe.
    pub fn cook_declaration(&self) -> Option<CookDeclaration> {
        self.cook_declaration
    }

    pub(crate) fn set_cook_continuation_deadline_seconds(&mut self, seconds: u64) {
        self.cook_continuation_deadline_seconds = Some(seconds);
    }

    /// Effective execution limit; older records without a snapshot use the default.
    pub fn cook_continuation_deadline_seconds(&self) -> u64 {
        self.cook_continuation_deadline_seconds
            .unwrap_or(super::DEFAULT_COOK_CONTINUATION_DEADLINE_SECONDS)
    }

    pub(crate) fn set_cook_declaration(&mut self, declaration: Option<CookDeclaration>) {
        self.cook_declaration = declaration;
    }

    pub fn cook_continuation(&self) -> Option<&CookContinuation> {
        self.cook_continuation.as_deref()
    }

    pub fn cook_continuation_work(&self) -> Option<&CookContinuationWork> {
        self.cook_continuation()?.work.as_ref()
    }

    /// Store the continuation
    /// [`super::AgentTaskLifecycleStore::advance_cook_continuation`] decided.
    /// An empty continuation is not stored.
    pub(crate) fn set_cook_continuation(
        &mut self,
        _: &SealedWrite,
        continuation: Option<CookContinuation>,
    ) {
        self.store_cook_continuation(continuation);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_cook_continuation_for_test(&mut self, continuation: Option<CookContinuation>) {
        self.store_cook_continuation(continuation);
    }

    fn store_cook_continuation(&mut self, continuation: Option<CookContinuation>) {
        self.cook_continuation = continuation
            .filter(|continuation| !continuation.is_empty())
            .map(Box::new);
    }

    pub fn execution_placement_decision(
        &self,
    ) -> Option<&homeboy_lab_contract::ExecutionPlacementDecision> {
        self.execution_placement_decision.as_ref()
    }

    /// The one rule for whether `candidate` becomes this run's placement
    /// decision. Returns whether the record changed.
    ///
    /// - An empty record adopts any decision.
    /// - A verified outcome, or a completed explicit local continuation,
    ///   freezes the decision for everything but the continuation itself.
    /// - A submission default only refreshes another submission default.
    /// - A Cook mission replaces only a submission default, and not an
    ///   operator's authorized local override unless the mission requires Lab.
    /// - A route may refine any decision, but never moves a Lab placement onto
    ///   the controller.
    pub(crate) fn adopt_execution_placement(
        &mut self,
        _: &SealedWrite,
        candidate: homeboy_lab_contract::ExecutionPlacementDecision,
        source: ExecutionPlacementSource,
    ) -> bool {
        use homeboy_lab_contract::{EffectiveExecutionPlacement, ExecutionPlacementRequirement};

        let Some(current) = self.execution_placement_decision.as_ref() else {
            self.execution_placement_decision = Some(candidate);
            return true;
        };
        if current.decision_id == candidate.decision_id {
            return false;
        }
        let frozen = self.execution_placement_outcome.is_some()
            || self.execution_placement_transition.is_some();
        let current_lab = current.selected == EffectiveExecutionPlacement::Lab
            || current.required == ExecutionPlacementRequirement::Lab;
        let allowed = match source {
            ExecutionPlacementSource::LocalContinuation => true,
            _ if frozen => false,
            ExecutionPlacementSource::Submission => current.is_submission_stamp(),
            ExecutionPlacementSource::CookMission => {
                candidate.is_valid()
                    && current.is_submission_stamp()
                    && (!current.override_authorization.authorized
                        || candidate.required == ExecutionPlacementRequirement::Lab)
            }
            ExecutionPlacementSource::Route => {
                !(current_lab && candidate.selected == EffectiveExecutionPlacement::Local)
            }
        };
        if allowed {
            self.execution_placement_decision = Some(candidate);
        }
        allowed
    }

    pub fn execution_placement_outcome(
        &self,
    ) -> Option<&homeboy_lab_contract::ExecutionPlacementOutcome> {
        self.execution_placement_outcome.as_ref()
    }

    pub(crate) fn set_execution_placement_outcome(
        &mut self,
        _: &SealedWrite,
        outcome: homeboy_lab_contract::ExecutionPlacementOutcome,
    ) {
        self.execution_placement_outcome = Some(outcome);
    }

    /// Record that the run executed on its Lab runner, before a terminal
    /// projection commits this record. The outcome is derived only from the
    /// sealed decision and runner binding, so no caller supplies it.
    pub(super) fn verify_lab_placement_outcome(&mut self) -> Result<()> {
        let refusal = |problem: &str| {
            Error::validation_invalid_argument(
                "execution_placement_outcome",
                problem,
                Some(self.run_id.clone()),
                None,
            )
        };
        // A submission stamp is a placeholder authored in the absence of
        // routing. Reconciliation holds no routing decision to supersede it
        // with, and verifying a Lab result against a placeholder that says
        // "local" would manufacture a contradiction out of missing evidence.
        let Some(decision) = self
            .execution_placement_decision
            .as_ref()
            .filter(|decision| !decision.is_submission_stamp())
        else {
            return Ok(());
        };
        let runner_id = self
            .runner_id()
            .ok_or_else(|| refusal("terminal Lab runner result has no runner identity"))?;
        let outcome = decision
            .outcome(
                homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
                Some(runner_id.to_string()),
            )
            .ok_or_else(|| {
                refusal("terminal Lab runner result contradicts the canonical placement decision")
            })?;
        self.execution_placement_outcome = Some(outcome);
        Ok(())
    }

    pub fn execution_placement_transition(&self) -> Option<&LocalContinuationTransition> {
        self.execution_placement_transition.as_ref()
    }

    /// Move the attempt onto the controller once. Any verified outcome
    /// belonged to the replaced decision.
    pub(crate) fn continue_execution_locally(
        &mut self,
        write: &SealedWrite,
        prior_decision_id: String,
        replacement: homeboy_lab_contract::ExecutionPlacementDecision,
    ) {
        self.execution_placement_transition = Some(LocalContinuationTransition {
            prior_decision_id,
            replacement_decision_id: replacement.decision_id.clone(),
        });
        self.execution_placement_outcome = None;
        self.adopt_execution_placement(
            write,
            replacement,
            ExecutionPlacementSource::LocalContinuation,
        );
    }

    pub fn execution_placement_invalidation(
        &self,
    ) -> Option<&homeboy_lab_contract::ExecutionPlacementInvalidation> {
        self.execution_placement_invalidation.as_deref()
    }

    pub(crate) fn bind_execution_placement_invalidation(
        &mut self,
        _: &SealedWrite,
        invalidation: Option<&homeboy_lab_contract::ExecutionPlacementInvalidation>,
    ) {
        self.execution_placement_invalidation = invalidation.cloned().map(Box::new);
    }

    pub fn admission_wait(&self) -> Option<&super::AdmissionWait> {
        self.admission_wait.as_deref()
    }

    pub(crate) fn set_admission_wait(
        &mut self,
        _: &SealedWrite,
        wait: Option<super::AdmissionWait>,
    ) {
        self.admission_wait = wait.map(Box::new);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_admission_wait_for_test(&mut self, wait: Option<super::AdmissionWait>) {
        self.set_admission_wait(&SealedWrite::for_test(), wait);
    }

    pub fn lab_preacceptance(&self) -> Option<&LabPreacceptanceReceipt> {
        self.lab_preacceptance.as_ref()
    }

    pub(crate) fn set_lab_preacceptance(
        &mut self,
        _: &SealedWrite,
        receipt: Option<LabPreacceptanceReceipt>,
    ) {
        self.lab_preacceptance = receipt;
    }

    pub fn admission_wait_takeover(&self) -> Option<&super::AdmissionWaitTakeover> {
        self.admission_wait_takeover.as_ref()
    }

    pub(crate) fn set_admission_wait_takeover(
        &mut self,
        _: &SealedWrite,
        takeover: super::AdmissionWaitTakeover,
    ) {
        self.admission_wait_takeover = Some(takeover);
    }

    pub fn gate_replacement(&self) -> Option<&super::GateReplacement> {
        self.gate_replacement.as_ref()
    }

    pub(crate) fn set_gate_replacement(
        &mut self,
        _: &SealedWrite,
        replacement: super::GateReplacement,
    ) {
        self.gate_replacement = Some(replacement);
    }

    pub fn cancellation(&self) -> Option<&RunCancellation> {
        self.cancellation.as_deref()
    }

    pub fn cancellation_reason(&self) -> Option<&str> {
        self.cancellation()?.reason.as_deref()
    }

    pub(crate) fn set_cancellation(&mut self, _: &SealedWrite, value: Option<RunCancellation>) {
        self.cancellation = value.map(Box::new);
    }

    pub(crate) fn cancellation_mut(&mut self, _: &SealedWrite) -> &mut RunCancellation {
        self.cancellation.get_or_insert_with(Box::default)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_cancellation_for_test(&mut self, cancellation: RunCancellation) {
        self.cancellation = Some(Box::new(cancellation));
    }

    #[cfg(test)]
    pub(crate) fn clear_cancellation_for_test(&mut self) {
        self.cancellation = None;
    }

    pub(crate) fn delivery_repair_base(
        &self,
    ) -> Option<&crate::agent_task_schedule::DeliveryRepairBase> {
        self.delivery_repair_base.as_deref()
    }

    pub(crate) fn bind_delivery_repair_base(
        &mut self,
        _: &SealedWrite,
        base: Option<&crate::agent_task_schedule::DeliveryRepairBase>,
    ) {
        if self.delivery_repair_base.is_none() {
            self.delivery_repair_base = base.cloned().map(Box::new);
        }
    }

    pub fn promotion_progress(&self) -> Option<&super::PromotionProgress> {
        self.promotion_progress.as_deref()
    }

    pub(crate) fn active_promotion_progress(&self) -> Option<&super::PromotionProgress> {
        self.promotion_progress().filter(|progress| progress.active)
    }

    pub(crate) fn set_promotion_progress(
        &mut self,
        _: &SealedWrite,
        progress: Option<super::PromotionProgress>,
    ) {
        self.promotion_progress = progress.map(Box::new);
    }

    pub(crate) fn promotion_progress_mut(
        &mut self,
        _: &SealedWrite,
    ) -> Option<&mut super::PromotionProgress> {
        self.promotion_progress.as_deref_mut()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_promotion_progress_for_test(&mut self, progress: Option<super::PromotionProgress>) {
        self.set_promotion_progress(&SealedWrite::for_test(), progress);
    }

    pub fn promotion_progress_frames(&self) -> &[super::PromotionProgressFrame] {
        &self.promotion_progress_frames
    }

    pub(crate) fn promotion_progress_frames_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut Vec<super::PromotionProgressFrame> {
        &mut self.promotion_progress_frames
    }

    pub(crate) fn replacement_gate_execution(&self) -> &super::ReplacementGateExecution {
        &self.replacement_gate_execution
    }

    pub(crate) fn replacement_gate_execution_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut super::ReplacementGateExecution {
        &mut self.replacement_gate_execution
    }

    /// The execution step's scheduling intents and receipts.
    pub fn execution_step(&self) -> &super::ExecutionStepState {
        static EMPTY: std::sync::OnceLock<super::ExecutionStepState> = std::sync::OnceLock::new();
        self.execution_custody
            .as_ref()
            .map(|custody| &*custody.intents)
            .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
    }

    pub(crate) fn execution_step_mut(
        &mut self,
        write: &SealedWrite,
    ) -> &mut super::ExecutionStepState {
        &mut self.execution_custody_mut(write).intents
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn execution_step_for_test(&mut self) -> &mut super::ExecutionStepState {
        self.execution_step_mut(&SealedWrite::for_test())
    }

    /// Seed a scheduling fence authorizing `intent_id`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_current_execution_intent_for_test(&mut self, intent_id: &str) {
        self.execution_step_for_test().scheduling = Some(super::ExecutionScheduling {
            current_intent_id: Some(intent_id.to_string()),
            ..Default::default()
        });
    }

    pub fn execution_scheduling(&self) -> Option<&super::ExecutionScheduling> {
        self.execution_step().scheduling.as_ref()
    }

    /// Consume the draft intent the write commits to the outbox.
    pub(crate) fn take_pending_execution_intent(
        &mut self,
        _: &SealedWrite,
    ) -> Option<homeboy_core::observation::WorkIntent> {
        self.execution_custody
            .as_mut()?
            .intents
            .pending_intent
            .take()
    }

    /// The redacted cause of the latest failed or requeued execution step.
    pub fn execution_step_failure(&self) -> Option<&Value> {
        self.execution_step().failure.as_ref()
    }

    /// The execution intent the scheduling fence currently authorizes.
    pub fn current_execution_intent_id(&self) -> Option<&str> {
        self.execution_scheduling()?.current_intent_id()
    }

    /// Keep the stored record's execution custody, detached handoff and Cook
    /// continuation on a record about to replace it. Only a typed transition
    /// changes those, so a replacement that is not one carries them forward.
    pub(crate) fn keep_sealed_state_from(&mut self, write: &SealedWrite, stored: Option<&Self>) {
        // Submission and membership name the run rather than its custody, so
        // an import that creates the record keeps those it arrived with.
        if let Some(stored) = stored {
            self.submission = stored.submission.clone();
            self.cook_membership = stored.cook_membership.clone();
        }
        self.runner_binding = stored.and_then(|stored| stored.runner_binding.clone());
        self.cook_workspace_binding =
            stored.and_then(|stored| stored.cook_workspace_binding.clone());
        self.cook_baseline = stored.and_then(|stored| stored.cook_baseline.clone());
        self.retry_lineage = stored.and_then(|stored| stored.retry_lineage.clone());
        self.execution_custody = stored.and_then(|stored| stored.execution_custody.clone());
        self.detached_handoff = stored.and_then(|stored| stored.detached_handoff.clone());
        self.cook_continuation = stored.and_then(|stored| stored.cook_continuation.clone());
        self.delivery_repair_base = stored.and_then(|stored| stored.delivery_repair_base.clone());
        self.cancellation = stored.and_then(|stored| stored.cancellation.clone());
        self.keep_promotion_state_from(write, stored);
    }

    pub(crate) fn keep_promotion_state_from(&mut self, _: &SealedWrite, stored: Option<&Self>) {
        self.promotion_progress = stored.and_then(|stored| stored.promotion_progress.clone());
        self.promotion_progress_frames = stored
            .map(|stored| stored.promotion_progress_frames.clone())
            .unwrap_or_default();
        self.replacement_gate_execution = stored
            .map(|stored| stored.replacement_gate_execution.clone())
            .unwrap_or_default();
    }

    /// Carry Cook-owned identity across a resubmission of `existing`, which
    /// refreshes only plan-owned fields. A local retry's supervisor is
    /// reserved before the child re-enters submission, and its pinned run
    /// stays the owner through terminalization. The record owns its placement
    /// decision; a resubmission only offers one. An accepted Lab handoff stays
    /// only when `keep_lab_handoff`.
    pub(crate) fn resubmit_sealed_state_from(
        &mut self,
        write: &SealedWrite,
        existing: &Self,
        keep_lab_handoff: bool,
        keep_placement: KeptPlacementEvidence,
    ) {
        if let Some(supervisor) = existing.execution_supervisor() {
            self.execution_custody_mut(write).supervisor = Some(supervisor.clone());
        }
        if let Some(scheduling) = existing.execution_scheduling() {
            self.execution_step_mut(write).scheduling = Some(scheduling.clone());
        }
        if existing.lab_preacceptance.is_some() {
            self.lab_preacceptance = existing.lab_preacceptance.clone();
        }
        self.execution_placement_decision = existing.execution_placement_decision.clone();
        if keep_placement.outcome {
            self.execution_placement_outcome = existing.execution_placement_outcome.clone();
        }
        if keep_placement.transition {
            self.execution_placement_transition = existing.execution_placement_transition.clone();
        }
        self.delivery_repair_base = existing.delivery_repair_base.clone();
        self.cancellation = existing.cancellation.clone();
        self.keep_promotion_state_from(write, Some(existing));
        self.cook_workspace_binding = existing.cook_workspace_binding.clone();
        self.cook_baseline = existing.cook_baseline.clone();
        if existing.cook_membership.is_some() {
            self.cook_membership = existing.cook_membership.clone();
        }
        if existing.retry_lineage.is_some() {
            self.retry_lineage = existing.retry_lineage.clone();
        }
        if keep_lab_handoff {
            self.lab_handoff = existing.lab_handoff.clone();
        }
        // The new execution has delivered nothing yet.
        if existing.cook_delivery.is_some() {
            self.cook_delivery = Some(Box::default());
        }
        // Nor has its candidate been accepted, preserved or dispatched.
        if existing.candidate_acceptance.is_some() {
            self.candidate_acceptance = Some(Box::default());
        }
        self.replace_terminal_evidence_of(write, Some(existing));
        self.replace_materialization_of(write, Some(existing));
        self.replace_controller_record_of(write, Some(existing));
        self.replace_provider_execution_of(write, Some(existing));
        self.replace_provider_executions_of(write, Some(existing));
    }

    pub fn cook_workspace_binding(&self) -> Option<&super::CookWorkspaceBinding> {
        self.cook_workspace_binding.as_deref()
    }

    pub fn cook_baseline(&self) -> Option<&super::CookBaseline> {
        self.cook_baseline.as_deref()
    }

    pub(crate) fn set_cook_baseline(
        &mut self,
        _: &SealedWrite,
        baseline: Option<super::CookBaseline>,
    ) {
        self.cook_baseline = baseline.map(Box::new);
    }

    #[cfg(test)]
    pub(crate) fn set_cook_baseline_for_test(&mut self, baseline: Option<super::CookBaseline>) {
        self.cook_baseline = baseline.map(Box::new);
    }

    /// What the run's submission bound to it.
    pub fn submission(&self) -> Option<&super::RunSubmission> {
        self.submission.as_deref()
    }

    /// The component the run's Cook admission resolved its repository to.
    pub fn repository_component(&self) -> Option<&super::CookRepositoryComponent> {
        self.submission()?.repository.as_ref()
    }

    pub(crate) fn set_submission(
        &mut self,
        _: &SealedWrite,
        submission: Option<super::RunSubmission>,
    ) {
        self.submission = submission.map(Box::new);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn submission_for_test(&mut self) -> &mut super::RunSubmission {
        self.submission.get_or_insert_with(Default::default)
    }

    pub fn cook_membership(&self) -> Option<&super::CookMembership> {
        self.cook_membership.as_deref()
    }

    /// The Cook this run belongs to.
    pub fn cook_id(&self) -> Option<&str> {
        Some(self.cook_membership()?.cook_id.as_str())
    }

    /// Which attempt of its Cook this run is, once registered.
    pub fn cook_attempt(&self) -> Option<u32> {
        self.cook_membership()?.attempt
    }

    pub(crate) fn set_cook_membership(
        &mut self,
        _: &SealedWrite,
        membership: Option<super::CookMembership>,
    ) {
        self.cook_membership = membership.map(Box::new);
    }

    /// Name this run's Cook, keeping any attempt already recorded.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_cook_id_for_test(&mut self, cook_id: &str) {
        self.cook_membership = Some(Box::new(super::CookMembership {
            cook_id: cook_id.to_string(),
            attempt: self.cook_attempt(),
        }));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_cook_membership_for_test(&mut self, cook_id: &str, attempt: u32) {
        self.cook_membership = Some(Box::new(super::CookMembership {
            cook_id: cook_id.to_string(),
            attempt: Some(attempt),
        }));
    }

    pub fn retry_lineage(&self) -> Option<&super::RetryLineage> {
        self.retry_lineage.as_deref()
    }

    /// The run this one retries.
    pub fn retry_of(&self) -> Option<&str> {
        self.retry_lineage()?.retry_of.as_deref()
    }

    pub(crate) fn set_retry_lineage(
        &mut self,
        _: &SealedWrite,
        lineage: Option<super::RetryLineage>,
    ) {
        self.retry_lineage = lineage.map(Box::new);
    }

    #[cfg(test)]
    pub(crate) fn set_retry_lineage_for_test(&mut self, lineage: Option<super::RetryLineage>) {
        self.set_retry_lineage(&SealedWrite::for_test(), lineage);
    }

    pub fn caller_workspace(&self) -> Option<&super::CallerWorkspace> {
        self.cook_workspace_binding()?.caller_workspace.as_ref()
    }

    pub(crate) fn superseded_by_run_id(&self) -> Option<&str> {
        self.cook_workspace_binding()?
            .superseded_by_run_id
            .as_deref()
    }

    pub(crate) fn active_cook_workspace_owner(&self) -> Option<&super::ActiveCookWorkspaceOwner> {
        self.cook_workspace_binding()?
            .superseded_by_active_cook
            .as_ref()
    }

    pub(crate) fn set_cook_workspace_binding(
        &mut self,
        _: &SealedWrite,
        binding: Option<super::CookWorkspaceBinding>,
    ) {
        self.cook_workspace_binding = binding.map(Box::new);
    }

    pub(crate) fn cook_workspace_binding_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut super::CookWorkspaceBinding {
        self.cook_workspace_binding
            .get_or_insert_with(Default::default)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn cook_workspace_binding_for_test(&mut self) -> &mut super::CookWorkspaceBinding {
        self.cook_workspace_binding_mut(&SealedWrite::for_test())
    }

    pub(crate) fn execution_custody_mut(&mut self, _: &SealedWrite) -> &mut ExecutionCustody {
        self.execution_custody
            .get_or_insert_with(ExecutionCustody::default)
    }

    pub(crate) fn clear_execution_step_process(&mut self, _: &SealedWrite) {
        if let Some(custody) = &mut self.execution_custody {
            custody.step = None;
            if custody.supervisor.is_none() && custody.intents.is_empty() {
                self.execution_custody = None;
            }
        }
    }

    pub(crate) fn owner_pid(&self) -> Option<u32> {
        self.run_owner(super::RunOwnerRole::Runner)
            .and_then(super::StoredRunOwner::pid)
    }

    pub fn run_owner(&self, role: super::RunOwnerRole) -> Option<&super::StoredRunOwner> {
        self.run_owners.iter().find(|owner| owner.role == role)
    }

    pub fn daemon_run_owner(&self, role: super::RunOwnerRole) -> Option<&super::DaemonJobOwner> {
        self.run_owner(role)?.job_owner()
    }

    /// Hand `role` to this process, replacing that role's previous owner.
    pub(crate) fn hand_run_owner_to_current_process(
        &mut self,
        write: &SealedWrite,
        role: super::RunOwnerRole,
    ) {
        self.hand_run_owner(write, super::StoredRunOwner::current_process(role));
    }

    /// Hand `owner.role` to `owner`, replacing that role's previous owner.
    pub(crate) fn hand_run_owner(&mut self, write: &SealedWrite, owner: super::StoredRunOwner) {
        self.release_run_owner(write, owner.role);
        self.run_owners.push(owner);
    }

    /// Release `role`: its previous owner is no longer evidence about the run.
    pub(crate) fn release_run_owner(&mut self, _: &SealedWrite, role: super::RunOwnerRole) {
        self.run_owners.retain(|owner| owner.role != role);
    }

    /// Replace the owner of `owner.role`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_run_owner_for_test(&mut self, owner: super::StoredRunOwner) {
        self.hand_run_owner(&SealedWrite::for_test(), owner);
    }

    /// A runner owner recorded without start evidence.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_runner_pid_for_test(&mut self, pid: u32) {
        self.set_run_owner_for_test(super::StoredRunOwner::for_test(
            super::RunOwnerRole::Runner,
            pid,
            None,
        ));
    }

    /// Accepted Lab handoffs own their job identity; runner-local runs own a binding.
    pub fn runner_job_id(&self) -> Option<&str> {
        if CookRunState::accepted_lab_handoff(self) {
            return self.lab_handoff()?.runner_job_id.as_deref();
        }
        self.runner_binding.as_ref()?.job_id.as_deref()
    }

    pub(crate) fn set_runner_binding(
        &mut self,
        _: &SealedWrite,
        runner: Option<&str>,
        job: Option<&str>,
    ) {
        self.replace_runner_binding(runner, job);
    }

    fn replace_runner_binding(&mut self, runner: Option<&str>, job: Option<&str>) {
        self.runner_binding = runner.filter(|id| !id.trim().is_empty()).map(|runner_id| {
            Box::new(RunnerBinding {
                runner_id: runner_id.to_owned(),
                job_id: job.filter(|id| !id.trim().is_empty()).map(str::to_owned),
            })
        });
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_runner_binding_for_test(&mut self, runner: Option<&str>, job: Option<&str>) {
        self.replace_runner_binding(runner, job);
    }

    /// The controller job that owns this attempt's Lab staging, if any.
    pub fn lab_staging_controller_job_id(&self) -> Option<&str> {
        let staging = self.controller_record().staging_job.as_ref()?;
        Some(&staging.job_id)
    }

    /// Whether a runner job or a controller staging job owns execution. Such
    /// an attempt has no local provider owner whose loss could interrupt it.
    pub fn has_remote_execution_owner(&self) -> bool {
        self.runner_job_id().is_some() || self.lab_staging_controller_job_id().is_some()
    }

    /// The runner that owns this run: the valid Lab handoff's runner when the
    /// run has one, otherwise the runner in the local binding.
    pub fn runner_id(&self) -> Option<&str> {
        if let Some(handoff) = self
            .lab_handoff
            .as_ref()
            .filter(|handoff| handoff.is_valid())
        {
            return Some(handoff.runner_id.as_str());
        }
        self.runner_binding
            .as_ref()
            .map(|binding| binding.runner_id.as_str())
    }

    /// Whether this running record reads as stale, derived on read.
    pub(crate) fn is_stale_running(&self) -> bool {
        self.stale_running_reason().is_some()
    }

    /// Why this running record reads as stale, derived from liveness evidence
    /// on every read; a persisted `stale_running` key carries no authority.
    pub(crate) fn stale_running_reason(&self) -> Option<&'static str> {
        if self.lifecycle.execution.state != RunExecutionState::Running {
            return None;
        }
        if self.runner_disconnected() {
            return Some("runner_disconnected");
        }
        if !super::cook_run_state::reads_stale(self) {
            return None;
        }
        Some(if self.runner_job_id().is_some() {
            RunnerJobObservation::HeartbeatStale.reason()
        } else if self.owner_pid().is_some() {
            "owner_process_not_running"
        } else {
            "missing_runner_pid"
        })
    }

    /// Whether the last runner probe recorded the runner as disconnected.
    pub fn runner_disconnected(&self) -> bool {
        self.is_runner_backed()
            && self
                .runner_observation
                .as_ref()
                .is_some_and(|obs| obs.disconnected)
    }

    pub(crate) fn runner_observation_mut(&mut self) -> &mut RunnerObservation {
        self.runner_observation.get_or_insert_with(Box::default)
    }

    pub(crate) fn runner_synchronization(&self) -> Option<RunnerSynchronization> {
        self.runner_observation.as_ref()?.synchronization
    }

    pub fn runner_job_status(&self) -> Option<homeboy_core::api_jobs::JobStatus> {
        self.runner_observation.as_ref()?.status
    }

    pub fn runner_execution_status(&self) -> Option<&str> {
        Some(self.runner_execution()?.status.as_str())
    }

    pub(crate) fn runner_execution(
        &self,
    ) -> Option<&homeboy_core::runner_execution_envelope::RunnerExecutionRecord> {
        self.runner_observation.as_ref()?.execution.as_ref()
    }

    pub fn remote_workspace(&self) -> Option<&str> {
        self.remote_workspace.as_deref()
    }

    pub fn remote_run_id(&self) -> Option<&str> {
        self.remote_run_id.as_deref()
    }

    pub(crate) fn clear_runner_transport(&mut self) {
        self.remote_workspace = None;
        // What was recorded about the provider outlives the transport.
        self.runner_observation = self
            .runner_observation
            .take()
            .and_then(|observation| observation.provider_execution)
            .map(|execution| {
                Box::new(RunnerObservation {
                    provider_execution: Some(execution),
                    ..Default::default()
                })
            });
    }

    /// What is recorded about the provider execution; empty when nothing is.
    pub fn provider_execution(&self) -> &super::ProviderExecution {
        static EMPTY: std::sync::OnceLock<super::ProviderExecution> = std::sync::OnceLock::new();
        self.runner_observation
            .as_ref()
            .and_then(|observation| observation.provider_execution.as_deref())
            .unwrap_or_else(|| EMPTY.get_or_init(Default::default))
    }

    pub(crate) fn provider_execution_mut(
        &mut self,
        _: &SealedWrite,
    ) -> &mut super::ProviderExecution {
        self.runner_observation_mut()
            .provider_execution
            .get_or_insert_with(Box::default)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn provider_execution_for_test(&mut self) -> &mut super::ProviderExecution {
        self.provider_execution_mut(&SealedWrite::for_test())
    }

    /// Replace `stored`'s provider execution with this record's own, recording
    /// an empty one when it has none.
    pub(crate) fn replace_provider_execution_of(
        &mut self,
        write: &SealedWrite,
        stored: Option<&Self>,
    ) {
        if stored.is_some_and(Self::has_provider_execution) {
            self.provider_execution_mut(write);
        }
    }

    pub(crate) fn has_provider_execution(&self) -> bool {
        self.runner_observation
            .as_ref()
            .is_some_and(|observation| observation.provider_execution.is_some())
    }

    /// Whether the runner holds the job in its queue until it has capacity.
    pub fn waiting_for_runner_capacity(&self) -> bool {
        self.provider_execution()
            .runner_queue
            .as_ref()
            .is_some_and(|queue| queue.state == super::RunnerQueueState::WaitingForCapacity)
    }

    pub(crate) fn set_remote_workspace(&mut self, workspace: &str) {
        self.remote_workspace = Some(workspace.to_owned());
    }

    pub(crate) fn set_remote_run_id(&mut self, run_id: &str) {
        self.remote_run_id = Some(run_id.to_owned());
    }

    pub(crate) fn runner_submission_open(&self) -> bool {
        self.lab_handoff().is_some_and(|handoff| {
            handoff.is_valid()
                && handoff.state == AgentTaskLabHandoffState::Pending
                && handoff.submission_key.is_some()
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_runner_status_for_test(&mut self, status: homeboy_core::api_jobs::JobStatus) {
        self.runner_observation_mut().status = Some(status);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_runner_execution_for_test(
        &mut self,
        execution: homeboy_core::runner_execution_envelope::RunnerExecutionRecord,
    ) {
        self.runner_observation_mut().execution = Some(execution);
    }

    /// Whether recorded heartbeat or runner progress is within the shared window.
    pub(crate) fn has_fresh_update(&self) -> bool {
        let fresh = |observed_at: chrono::DateTime<chrono::Utc>| {
            chrono::Utc::now()
                .signed_duration_since(observed_at)
                .num_minutes()
                < homeboy_core::observation::RUNNING_HEARTBEAT_STALE_MINUTES
        };
        self.updated_at
            .as_deref()
            .and_then(parse_rfc3339)
            .is_some_and(fresh)
            || self
                .latest_job_progress()
                .is_some_and(|(_, observed_at)| fresh(observed_at))
    }

    /// The newest progress evidence of the running provider execution, as
    /// recorded by the supervisor on the host that runs it: provider stream
    /// and output files (by modification time), workspace activity, and the
    /// supervisor's throttled progress heartbeat. Returns the evidence source
    /// and when it was observed.
    pub fn latest_job_progress(&self) -> Option<(String, chrono::DateTime<chrono::Utc>)> {
        if self.lifecycle.execution.state != RunExecutionState::Running {
            return None;
        }
        let execution = self.running_provider_execution()?;
        let mut observations = Vec::new();
        if let Some(evidence) = &execution.runtime_evidence {
            for (source, uri) in [
                ("structured_progress", &evidence.structured_progress),
                ("runtime_output", &evidence.stdout),
                ("runtime_output", &evidence.stderr),
            ] {
                if let Some(observed_at) = uri.as_deref().and_then(observed_file_timestamp) {
                    observations.push((source.to_string(), observed_at));
                }
            }
        }
        if let Some(observed_at) = execution.heartbeat_at.as_deref().and_then(parse_rfc3339) {
            let source = execution
                .heartbeat_source
                .unwrap_or(super::ProviderHeartbeatSource::RuntimeOutput);
            observations.push((source.as_str().to_string(), observed_at));
        }
        observations
            .into_iter()
            .max_by_key(|(_, observed_at)| *observed_at)
    }

    pub(crate) fn has_planned_runner_execution(&self) -> bool {
        self.runner_execution().is_some_and(|execution| {
            execution.status == "planned" && self.runner_id() == Some(execution.runner_id.as_str())
        })
    }

    /// Whether Cook is still in the controller-owned phase before runner or
    /// provider execution can supply its own durable identity.
    pub(crate) fn is_controller_pre_provider_phase(&self) -> bool {
        self.runner_job_id().is_none()
            && self.provider_handles.is_empty()
            && (self.is_materializing_source()
                || self
                    .cook_progress_phase()
                    .is_some_and(|phase| CONTROLLER_PRE_PROVIDER_PHASES.contains(&phase)))
    }

    /// A controller-owned pre-provider phase is live only while its heartbeat
    /// is fresh. Once runner submission begins, runner identity remains the
    /// fail-closed ownership boundary.
    pub(crate) fn has_fresh_controller_pre_provider_heartbeat(&self) -> bool {
        if !self.is_controller_pre_provider_phase() {
            return false;
        }
        if self.is_materializing_source() {
            return self.has_fresh_update();
        }
        // Once a Lab target is selected, progress heartbeats may advance
        // without bumping the run-level timestamp. The controller still owns
        // this phase until the runner job identity is durably bound.
        let Some(progress) = self.cook_progress() else {
            return self.has_fresh_update();
        };
        chrono::DateTime::parse_from_rfc3339(&progress.updated_at)
            .ok()
            .is_some_and(|updated_at| {
                chrono::Utc::now()
                    .signed_duration_since(updated_at.with_timezone(&chrono::Utc))
                    .num_minutes()
                    < homeboy_core::observation::RUNNING_HEARTBEAT_STALE_MINUTES
            })
    }

    /// A run is runner-backed when its durable record carries a runner id or
    /// runner job id. For these, the recorded owner pid lives on the *runner*
    /// host, not this controller, so local pid signalling cannot reach the
    /// provider process tree.
    pub(crate) fn is_runner_backed(&self) -> bool {
        self.runner_id().is_some() || self.runner_job_id().is_some()
    }
}

impl AgentTaskLabHandoff {
    pub(crate) fn pending(
        runner_id: &str,
        submitted_at: String,
        acceptance_deadline_at: String,
    ) -> Self {
        Self {
            state: AgentTaskLabHandoffState::Pending,
            runner_id: runner_id.to_string(),
            submission_key: None,
            payload_fingerprint: None,
            runner_job_id: None,
            submitted_at: Some(submitted_at),
            acceptance_deadline_at: Some(acceptance_deadline_at),
            accepted_at: None,
            expired_at: None,
        }
    }

    pub(crate) fn accepted(&self, runner_job_id: &str, accepted_at: String) -> Self {
        Self {
            state: AgentTaskLabHandoffState::Accepted,
            runner_id: self.runner_id.clone(),
            submission_key: self.submission_key.clone(),
            payload_fingerprint: self.payload_fingerprint.clone(),
            runner_job_id: Some(runner_job_id.to_string()),
            submitted_at: self.submitted_at.clone(),
            acceptance_deadline_at: self.acceptance_deadline_at.clone(),
            accepted_at: Some(accepted_at),
            expired_at: None,
        }
    }

    pub(crate) fn expired(&self, expired_at: String) -> Self {
        Self {
            state: AgentTaskLabHandoffState::Expired,
            runner_id: self.runner_id.clone(),
            submission_key: self.submission_key.clone(),
            payload_fingerprint: self.payload_fingerprint.clone(),
            runner_job_id: None,
            submitted_at: self.submitted_at.clone(),
            acceptance_deadline_at: self.acceptance_deadline_at.clone(),
            accepted_at: None,
            expired_at: Some(expired_at),
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.validation_error().is_none()
    }

    pub(crate) fn validation_error(&self) -> Option<&'static str> {
        if self.runner_id.trim().is_empty() {
            return Some("Lab handoff runner_id is blank");
        }
        let valid_optional_timestamp = |timestamp: &Option<String>| {
            timestamp
                .as_deref()
                .is_none_or(|timestamp| parse_rfc3339(timestamp).is_some())
        };
        if !valid_optional_timestamp(&self.submitted_at)
            || !valid_optional_timestamp(&self.acceptance_deadline_at)
            || !valid_optional_timestamp(&self.accepted_at)
            || !valid_optional_timestamp(&self.expired_at)
        {
            return Some("Lab handoff contains an invalid timestamp");
        }
        match self.state {
            AgentTaskLabHandoffState::Pending
                if self.runner_job_id.is_some()
                    || self.submitted_at.is_none()
                    || self.acceptance_deadline_at.is_none()
                    || self.accepted_at.is_some()
                    || self.expired_at.is_some() =>
            {
                Some("pending Lab handoff has invalid job identity or timestamps")
            }
            AgentTaskLabHandoffState::Accepted
                if self
                    .runner_job_id
                    .as_deref()
                    .is_none_or(|job_id| job_id.trim().is_empty())
                    || self.accepted_at.is_none()
                    || self.expired_at.is_some() =>
            {
                Some("accepted Lab handoff has invalid job identity or timestamp")
            }
            AgentTaskLabHandoffState::Expired
                if self.runner_job_id.is_some()
                    || self.expired_at.is_none()
                    || self.accepted_at.is_some() =>
            {
                Some("expired Lab handoff has invalid job identity or timestamp")
            }
            _ => None,
        }
    }
}

/// What reconciliation observed about the exact runner job a durable run names.
///
/// A runner-backed record is only a projection of a job some daemon owns. Its
/// own `updated_at` can age while a long provider attempt keeps the job
/// heartbeating, so staleness of the projection never proves the job is gone.
/// This is the evidence a reconciler must hold before it may cancel such a run,
/// and it names what was seen rather than what was assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerJobObservation {
    /// The job is non-terminal and heartbeated within the liveness window.
    Live,
    /// The job is non-terminal but has not heartbeated within the window. The
    /// owning daemon has not settled it, so it stays suspect, never cancelled.
    HeartbeatStale,
    /// The owning daemon recorded a terminal status for the job.
    Terminal,
    /// The owning daemon's restart reconciliation settled the job because the
    /// daemon generation (lease) that accepted it was lost.
    LostAfterDaemonRestart,
    /// The authoritative job inventory holds no job with this id.
    NotFound,
    /// The runner that owned the job is authoritatively removed.
    RunnerRemoved,
    /// No authority could be consulted for the job.
    Unverifiable,
}

impl RunnerJobObservation {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Live => "runner_job_live",
            Self::HeartbeatStale => "runner_heartbeat_stale",
            Self::Terminal => "runner_job_terminal",
            Self::LostAfterDaemonRestart => "runner_job_lost_after_daemon_restart",
            Self::NotFound => "runner_job_not_found",
            Self::RunnerRemoved => "runner_removed",
            Self::Unverifiable => "runner_job_unverifiable",
        }
    }

    /// Only a job that is verifiably gone or terminal may have its durable run
    /// cancelled by reconciliation.
    pub fn permits_cancellation(self) -> bool {
        matches!(
            self,
            Self::Terminal | Self::LostAfterDaemonRestart | Self::NotFound | Self::RunnerRemoved
        )
    }
}

/// The runner job evidence a reconciliation decision was taken from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RunnerJobEvidence {
    pub runner_job_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
    /// The authority consulted: `local_job_store`, `runner_configuration`, or
    /// `runner_live_job_inventory`.
    pub source: &'static str,
    pub observation: RunnerJobObservation,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_lease_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_stale_reason: Option<String>,
    pub observed_at: String,
}

impl RunnerJobEvidence {
    fn new(
        record: &AgentTaskRunRecord,
        runner_job_id: &str,
        source: &'static str,
        observation: RunnerJobObservation,
    ) -> Self {
        Self {
            runner_job_id: runner_job_id.to_string(),
            runner_id: record.runner_id().map(str::to_string),
            source,
            observation,
            reason: observation.reason(),
            job_status: None,
            last_heartbeat_at_ms: None,
            heartbeat_age_seconds: None,
            daemon_lease_id: None,
            job_stale_reason: None,
            observed_at: now_timestamp(),
        }
    }

    pub fn permits_cancellation(&self) -> bool {
        self.observation.permits_cancellation()
    }

    fn from_job(
        record: &AgentTaskRunRecord,
        source: &'static str,
        job: &homeboy_core::api_jobs::Job,
        events: &[homeboy_core::api_jobs::JobEvent],
        now_ms: u64,
    ) -> Self {
        // The job's own progress evidence (provider stream, output, workspace
        // activity) counts as a heartbeat alongside the job store's events.
        let job_progress_at_ms = record
            .latest_job_progress()
            .and_then(|(_, observed_at)| u64::try_from(observed_at.timestamp_millis()).ok());
        let last_heartbeat_at_ms = events
            .iter()
            .map(|event| event.timestamp_ms)
            .chain(std::iter::once(job.updated_at_ms))
            .chain(job_progress_at_ms)
            .max()
            .unwrap_or(job.updated_at_ms);
        let heartbeat_age_ms = now_ms.saturating_sub(last_heartbeat_at_ms);
        let window_ms =
            u64::try_from(homeboy_core::observation::RUNNING_HEARTBEAT_STALE_MINUTES.max(0))
                .unwrap_or_default()
                .saturating_mul(60_000);
        let observation = if job.status.is_terminal() {
            if job
                .stale_reason
                .as_deref()
                .is_some_and(is_daemon_generation_loss_reason)
            {
                RunnerJobObservation::LostAfterDaemonRestart
            } else {
                RunnerJobObservation::Terminal
            }
        } else if heartbeat_age_ms < window_ms {
            RunnerJobObservation::Live
        } else {
            RunnerJobObservation::HeartbeatStale
        };
        let mut evidence = Self::new(record, &job.id.to_string(), source, observation);
        evidence.job_status = serde_json::to_value(job.status)
            .ok()
            .and_then(|status| status.as_str().map(str::to_string));
        evidence.last_heartbeat_at_ms = Some(last_heartbeat_at_ms);
        evidence.heartbeat_age_seconds = Some(heartbeat_age_ms / 1000);
        evidence.daemon_lease_id = job.daemon_lease_id.clone();
        evidence.job_stale_reason = job.stale_reason.clone();
        evidence
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Daemon restart reconciliation settles every job whose accepting daemon
/// generation (lease) is gone with one of these reasons. They are the only
/// evidence that justifies naming a daemon restart.
fn is_daemon_generation_loss_reason(reason: &str) -> bool {
    reason.contains("control plane lost")
        || reason.contains("daemon lost")
        || reason.contains("daemon lease owner process was not running")
}

/// Observe the exact job a runner-backed run names, from the job store of the
/// daemon that owns it. Returns `None` for a record without a runner job.
///
/// The local daemon job store (the store below this lifecycle root) is
/// consulted first: a runner daemon reconciling its own runs, or a controller
/// that dispatched a targeted job, holds the job there. A record naming a
/// remote runner that is not in this store relies on that runner's
/// configuration and live-job inventory; anything short of authoritative
/// removal or idle evidence is unverifiable and must not be cancelled.
pub fn observe_runner_job_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Option<RunnerJobEvidence> {
    let runner_job_id = record.runner_job_id()?.to_string();
    let local = observe_local_runner_job(lifecycle_store, record, &runner_job_id);
    if let Some(evidence) = local
        .as_ref()
        .filter(|evidence| evidence.observation != RunnerJobObservation::NotFound)
    {
        return Some(evidence.clone());
    }
    let Some(runner_id) = record.runner_id() else {
        // A runner-local record: this host's daemon job store is the only
        // authority for its job, and it either answered or was unreadable.
        return Some(local.unwrap_or_else(|| {
            RunnerJobEvidence::new(
                record,
                &runner_job_id,
                "local_job_store",
                RunnerJobObservation::Unverifiable,
            )
        }));
    };
    if super::runner_authority(runner_id) == super::RunnerAuthority::Removed {
        return Some(RunnerJobEvidence::new(
            record,
            &runner_job_id,
            "runner_configuration",
            RunnerJobObservation::RunnerRemoved,
        ));
    }
    if record.is_locally_reconcilable_after_runner_idle() {
        return Some(RunnerJobEvidence::new(
            record,
            &runner_job_id,
            "runner_live_job_inventory",
            RunnerJobObservation::NotFound,
        ));
    }
    Some(RunnerJobEvidence::new(
        record,
        &runner_job_id,
        "runner_live_job_inventory",
        RunnerJobObservation::Unverifiable,
    ))
}

/// The bound runner job as this host's daemon job store last saw it: a
/// bounded local read with no runner contact, for status projection (#19554).
/// `None` without a bound job, or when the local store has no such job.
pub fn observe_local_runner_job_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Option<RunnerJobEvidence> {
    let runner_job_id = record.runner_job_id()?.to_string();
    observe_local_runner_job(lifecycle_store, record, &runner_job_id)
        .filter(|evidence| evidence.observation != RunnerJobObservation::NotFound)
}

/// `None` when the local job store exists but cannot be read.
fn observe_local_runner_job(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    runner_job_id: &str,
) -> Option<RunnerJobEvidence> {
    let not_found = || {
        RunnerJobEvidence::new(
            record,
            runner_job_id,
            "local_job_store",
            RunnerJobObservation::NotFound,
        )
    };
    let path = lifecycle_store.observation_db_path();
    if !homeboy_core::api_jobs::JobStore::exists_at_path(&path) {
        return Some(not_found());
    }
    let store = homeboy_core::api_jobs::JobStore::open_without_reconciliation(&path).ok()?;
    let Ok(job_id) = uuid::Uuid::parse_str(runner_job_id) else {
        return Some(not_found());
    };
    let Ok(job) = store.get(job_id) else {
        return Some(not_found());
    };
    let events = store.events(job_id).unwrap_or_default();
    let now_ms = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default();
    Some(RunnerJobEvidence::from_job(
        record,
        "local_job_store",
        &job,
        &events,
        now_ms,
    ))
}

/// Modification time of a `file://` evidence stream. Only metadata is read.
pub(crate) fn observed_file_timestamp(uri: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let path = uri.strip_prefix("file://")?;
    let modified = std::fs::metadata(std::path::Path::new(path))
        .ok()?
        .modified()
        .ok()?;
    Some(chrono::DateTime::<chrono::Utc>::from(modified))
}

fn parse_rfc3339(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record_with_metadata(metadata: Value) -> AgentTaskRunRecord {
        serde_json::from_value(json!({
            "schema": schemas::RUN,
            "run_id": "handoff",
            "plan_id": "plan",
            "state": "queued",
            "submitted_at": "2026-01-01T00:00:00+00:00",
            "plan_path": "plan.json",
            "metadata": metadata,
        }))
        .expect("record parses")
    }

    /// The handoff state is the authority: an accepted handoff owns the run's
    /// runner and job identity; a typed local binding answers only when no
    /// handoff owns that identity.
    #[test]
    fn handoff_state_decides_runner_identity_owner() {
        let pending = AgentTaskLabHandoff::pending(
            "handoff-runner",
            "2026-01-01T00:00:00+00:00".to_string(),
            "2026-01-01T00:02:00+00:00".to_string(),
        );
        let accepted = pending.accepted("handoff-job", "2026-01-01T00:01:00+00:00".to_string());
        let expired = pending.expired("2026-01-01T00:03:00+00:00".to_string());
        for (handoff, local_binding, runner_id, runner_job_id, accepted_by_runner) in [
            (None, true, Some("local-runner"), Some("local-job"), false),
            (None, false, None, None, false),
            (Some(pending), false, Some("handoff-runner"), None, false),
            (
                Some(accepted.clone()),
                false,
                Some("handoff-runner"),
                Some("handoff-job"),
                true,
            ),
            (
                Some(accepted),
                true,
                Some("handoff-runner"),
                Some("handoff-job"),
                true,
            ),
            (Some(expired), false, Some("handoff-runner"), None, false),
        ] {
            let mut record = record_with_metadata(Value::Null);
            if local_binding {
                record.set_runner_binding_for_test(Some("local-runner"), Some("local-job"));
            }
            record.lab_handoff = handoff;
            assert_eq!(record.runner_id(), runner_id, "{record:?}");
            assert_eq!(record.runner_job_id(), runner_job_id, "{record:?}");
            assert_eq!(
                CookRunState::accepted_lab_handoff(&record),
                accepted_by_runner,
                "{record:?}"
            );
            assert!(
                record.lab_handoff_validation_error().is_none(),
                "{record:?}"
            );
        }
    }

    #[test]
    fn malformed_typed_handoff_variants_fail_closed() {
        let pending = AgentTaskLabHandoff::pending(
            "homeboy-lab",
            "2026-01-01T00:00:00+00:00".to_string(),
            "2026-01-01T00:02:00+00:00".to_string(),
        );
        let accepted = pending.accepted("job-1", "2026-01-01T00:01:00+00:00".to_string());
        let expired = pending.expired("2026-01-01T00:03:00+00:00".to_string());
        let malformed = vec![
            AgentTaskLabHandoff {
                runner_id: " ".to_string(),
                ..pending.clone()
            },
            AgentTaskLabHandoff {
                runner_job_id: Some("job-1".to_string()),
                ..pending.clone()
            },
            AgentTaskLabHandoff {
                submitted_at: Some("invalid".to_string()),
                ..pending
            },
            AgentTaskLabHandoff {
                runner_job_id: Some(" ".to_string()),
                ..accepted.clone()
            },
            AgentTaskLabHandoff {
                accepted_at: None,
                ..accepted
            },
            AgentTaskLabHandoff {
                runner_job_id: Some("job-1".to_string()),
                ..expired.clone()
            },
            AgentTaskLabHandoff {
                expired_at: Some("invalid".to_string()),
                ..expired
            },
        ];
        for handoff in malformed {
            let mut record = record_with_metadata(Value::Null);
            record.lab_handoff = Some(handoff);
            assert!(record.lab_handoff_validation_error().is_some());
            assert!(!CookRunState::accepted_lab_handoff(&record));
        }
    }

    #[test]
    fn acceptance_record_is_candidate_and_base_bound() {
        let requirement = AgentTaskAcceptanceRequirement {
            authority: "independent-review".to_string(),
            policy: "release-v1".to_string(),
        };
        let acceptance = AgentTaskAcceptanceRecord::pending(
            requirement,
            acceptance_candidate("candidate-a", "candidate-a-tree"),
            "base-a".to_string(),
        );
        assert!(acceptance.matches_candidate(
            &acceptance_candidate("candidate-a", "candidate-a-tree"),
            "base-a"
        ));
        assert!(!acceptance.matches_candidate(
            &acceptance_candidate("candidate-a", "replacement-tree"),
            "base-a"
        ));
        assert!(!acceptance.matches_candidate(
            &acceptance_candidate("candidate-a", "candidate-a-tree"),
            "base-b"
        ));
    }

    #[test]
    fn acceptance_history_preserves_rejected_evidence_before_invalidation() {
        let mut acceptance = AgentTaskAcceptanceRecord::pending(
            AgentTaskAcceptanceRequirement {
                authority: "review-service".to_string(),
                policy: "release".to_string(),
            },
            acceptance_candidate("candidate-a", "candidate-a-tree"),
            "base-a".to_string(),
        );
        acceptance.verdict = AgentTaskAcceptanceVerdict::Rejected;
        acceptance.actor = Some("reviewer-1".to_string());
        acceptance.recorded_at = Some("2026-07-30T00:00:00Z".to_string());
        acceptance.evidence_refs = vec!["review://finding/1".to_string()];
        acceptance.archive();
        acceptance.verdict = AgentTaskAcceptanceVerdict::Pending;
        acceptance.candidate = acceptance_candidate("candidate-b", "candidate-b-tree");

        assert_eq!(acceptance.history.len(), 1);
        assert_eq!(
            acceptance.history[0].verdict,
            AgentTaskAcceptanceVerdict::Rejected
        );
        assert_eq!(acceptance.history[0].candidate.head, "candidate-a");
        assert_eq!(
            acceptance.history[0].evidence_refs,
            vec!["review://finding/1"]
        );
    }

    fn acceptance_candidate(
        head: &str,
        tree: &str,
    ) -> crate::agent_task_promotion::AgentTaskCandidateFingerprint {
        crate::agent_task_promotion::AgentTaskCandidateFingerprint {
            schema: "test".to_string(),
            target_path: "/repo".to_string(),
            head: head.to_string(),
            changed_files: vec!["src/lib.rs".to_string()],
            tree: tree.to_string(),
        }
    }
}

/// The single definition of an aggregate's status, always a terminal
/// state. Any cancelled outcome cancels the run; a run whose outcomes are
/// all recoverable candidates is `CandidateRecoverable`; otherwise a
/// recoverable candidate counts as not failed. An aggregate with no
/// outcomes has no succeeded work and is `Failed`.
pub fn run_state_from_outcomes(
    outcomes: &[crate::agent_task::AgentTaskOutcome],
) -> RunExecutionState {
    use crate::agent_task::AgentTaskOutcomeStatus::{
        Cancelled, CandidateRecoverable, NoOp, Succeeded,
    };
    if outcomes.iter().any(|outcome| outcome.status == Cancelled) {
        return RunExecutionState::Cancelled;
    }
    if !outcomes.is_empty()
        && outcomes
            .iter()
            .all(|outcome| outcome.status == CandidateRecoverable)
    {
        return RunExecutionState::CandidateRecoverable;
    }
    let failed = outcomes
        .iter()
        .any(|outcome| !matches!(outcome.status, Succeeded | NoOp | CandidateRecoverable));
    let succeeded = outcomes
        .iter()
        .any(|outcome| matches!(outcome.status, Succeeded | NoOp));
    match (succeeded, failed) {
        (true, false) => RunExecutionState::Succeeded,
        (true, true) => RunExecutionState::PartialFailure,
        _ => RunExecutionState::Failed,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentTaskRunTask {
    pub task_id: String,
    /// The task state. Private for the same reason as
    /// [`AgentTaskRunRecord::state`]; read it through [`Self::state`].
    state: ControlPlaneState,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref: Option<String>,
}

impl AgentTaskRunTask {
    /// A task that has not started: every task enters a run `Queued`.
    pub fn queued(task_id: impl Into<String>, backend: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            state: ControlPlaneState::Queued,
            backend: backend.into(),
            selector: None,
            model: None,
            provider_ref: None,
        }
    }

    /// The task state.
    pub fn state(&self) -> ControlPlaneState {
        self.state
    }

    /// Assign the task state; gated like [`AgentTaskRunRecord::write_state`].
    pub(crate) fn write_state(&mut self, state: ControlPlaneState, _: StateWriteAuthority) {
        self.state = state;
    }

    /// Fixture-only state assignment; see
    /// [`AgentTaskRunRecord::set_state_for_test`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_state_for_test(&mut self, state: ControlPlaneState) {
        self.state = state;
    }

    /// Builder form of [`Self::set_state_for_test`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_state_for_test(mut self, state: ControlPlaneState) -> Self {
        self.state = state;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct AgentTaskArtifactRef {
    pub task_id: String,
    pub kind: String,
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskRunProviderHandle {
    #[serde(
        default,
        skip_serializing_if = "AgentTaskExecutionHandleKind::is_provider_run"
    )]
    pub kind: AgentTaskExecutionHandleKind,
    pub task_id: String,
    pub backend: String,
    pub provider_run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ControlPlaneState>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub(super) metadata: Value,
}

impl AgentTaskRunProviderHandle {
    /// The model the provider reported for this run.
    pub(crate) fn model(&self) -> Option<&str> {
        self.metadata.get("model").and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentTaskRunArtifacts {
    pub schema: String,
    pub run_id: String,
    pub artifacts: Vec<AgentTaskArtifact>,
    pub evidence_refs: Vec<AgentTaskEvidenceRef>,
}
