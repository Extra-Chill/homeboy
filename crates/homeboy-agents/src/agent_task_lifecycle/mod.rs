use homeboy_control_plane_contract::ControlPlaneState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::agent_task::{
    AgentTaskArtifact, AgentTaskComponentContract, AgentTaskDiagnostic, AgentTaskEvidenceRef,
    AgentTaskExecutionHandle, AgentTaskExecutionHandleKind, AgentTaskExecutor,
    AgentTaskFailureClassification, AgentTaskLimits, AgentTaskOutcome, AgentTaskOutcomeStatus,
    AgentTaskPolicy, AgentTaskRequest, AgentTaskSourceRef, AgentTaskWorkflowEvidence,
    AgentTaskWorkspace, AgentTaskWorkspaceMode, AGENT_TASK_OUTCOME_SCHEMA,
    AGENT_TASK_REQUEST_SCHEMA,
};
use crate::agent_task_scheduler::{
    AgentTaskAggregate, AgentTaskAggregateTotals, AgentTaskPlan, AgentTaskProgressEvent,
    AgentTaskQueueStatus, AGENT_TASK_AGGREGATE_SCHEMA,
};
use homeboy_core::run_lifecycle_record::{
    ArtifactRetentionLifecycle, ArtifactRetentionStatus, CleanupLifecycle, CleanupState,
    ExternalRuntimeId, ProviderRuntimeLifecycle, ProviderRuntimeState, RunExecutionState,
    RunLifecycleRecord, RUN_LIFECYCLE_RECORD_SCHEMA,
};
use homeboy_core::{paths, Error, ErrorCode, Result};

#[path = "../lifecycle_store.rs"]
mod lifecycle_store;

use lifecycle_store as store;

mod acceptance_verifier;
mod action_eligibility;
mod admission_wait_owner;
pub mod agent_task_handoff_event;
pub mod agent_task_lifecycle_event;
mod aggregate_transition;
pub(crate) mod artifact_materialization;
mod cancellation;
mod candidate_acceptance;
mod control_plane_identities;
mod conversion;
mod cook_baselines;
mod cook_continuation;
mod cook_delivery_writer;
mod cook_effects;
mod cook_liveness;
pub(crate) mod cook_run_state;
mod cook_workspace_restore;
pub use cook_baselines::live_cook_baseline_paths;
pub(crate) use cook_baselines::{live_cook_use, LiveCookPlans, LiveCookUse};
mod detached_handoff;
mod durable_progress;
#[cfg(any(test, feature = "test-support"))]
mod durable_state_probe;
mod execution_step_state;
mod failure_recording;
pub(crate) mod gate_logs;
mod gate_replacement;
mod health;
mod lab_handoff_reconciliation;
mod lab_offload;
mod lifecycle_candidate_adoption;
mod lifecycle_ops;
mod lifecycle_record_ops;
mod lifecycle_runner_projection;
mod lifecycle_transport_proxy;
mod logs_projection;
mod private_attachment;
mod promotion_state;
mod record_rebase;
mod records;
mod run_annotations;
mod run_cancellation;
pub use run_annotations::RunAnnotation;
use run_annotations::RunAnnotations;
pub(crate) mod run_owner;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod run_processes;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) mod run_processes {
    pub(crate) fn release(_: &str) {}
}
pub mod runner_continuation;
mod runner_exec;
mod runner_job_terminal;
mod runner_phase;
mod terminal_transition;
mod workspace_authority;
mod workspace_claims;

pub(crate) use acceptance_verifier::revalidate_durable_attestation;
#[cfg(any(test, feature = "test-support"))]
pub use acceptance_verifier::{clear_acceptance_verifier_for_test, AcceptanceVerifierTestGuard};
pub use acceptance_verifier::{
    register_acceptance_verifier, register_acceptance_verifier_from_config,
    AgentTaskAcceptanceAttestation, AgentTaskAcceptanceVerificationRequest,
    AgentTaskAcceptanceVerifier, AgentTaskAcceptanceVerifierProvenance,
};
pub(crate) use action_eligibility::*;
pub use admission_wait_owner::*;
pub(crate) use aggregate_transition::*;
pub use cancellation::*;
pub(crate) use control_plane_identities::canonical_fanout_mission;
pub use control_plane_identities::{
    canonical_control_plane_identities, canonical_control_plane_identities_for_run,
    canonical_mission, split_transport_retry_suffix, CanonicalControlPlaneIdentities,
};
pub(crate) use conversion::legacy_remote_run_id;
pub use cook_continuation::*;
pub use cook_effects::*;
pub use cook_liveness::*;
pub use cook_run_state::{
    legal_actions, live_gate_owner, CookDeclaration, CookRunEvent, CookRunPhase, CookRunState,
    CookRunStatus, LiveGateOwner, LivePublication, PublicationReverification, UnsettledSuccess,
    LIVE_GATE_HEARTBEAT_WINDOW_SECONDS,
};
pub use detached_handoff::*;
pub(crate) use durable_progress::{
    begin_publication_reverification_in_store, durable_progress_gate_supervision,
    end_promotion_progress_in_store, orphaned_promotion_progress, with_durable_promotion_progress,
};
pub use durable_progress::{
    record_promotion_gate_start_in_store, record_promotion_progress_in_store, PromotionGatePosition,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use durable_state_probe::{
    durable_state_for_test, seed_status_purity_fixtures_for_test, StatusPurityFixture,
};
pub use execution_step_state::{
    ExecutionScheduling, ExecutionStepResumeProbe, ExecutionStepState, RecoveryStepTerminal,
};
pub use failure_recording::canonical_runner_artifact_ref;
pub use failure_recording::*;
pub use gate_replacement::*;
pub(crate) use health::*;
pub use lab_handoff_reconciliation::*;
pub use lab_offload::*;
pub use lifecycle_candidate_adoption::*;
pub use lifecycle_ops::*;
pub use lifecycle_record_ops::cook_attempt_run_id;
pub use lifecycle_runner_projection::*;
pub use lifecycle_store::{cook_index_from_observations, AgentTaskLifecycleStore, RecordMutation};
#[cfg(any(test, feature = "test-support"))]
pub use lifecycle_store::{observation_opens_for_test, record_reads_for_test};
#[cfg(test)]
pub(crate) use lifecycle_store::{plan_reads_for_test, records_decoded_during_for_test};
pub(crate) use lifecycle_store::{
    record_from_observations, record_keyset_page_from_observations, run_state_from_observations,
    AgentTaskRecordPageRecord, SealedWrite,
};
pub use lifecycle_transport_proxy::*;
pub use logs_projection::*;
pub use private_attachment::*;
mod cook_baseline;
pub use cook_baseline::{CookBaseline, PriorAttemptCandidate};
mod controller_record;
mod cook_membership;
mod cook_progress;
mod cook_workspace_binding;
mod materialization;
mod provider_execution;
mod provider_ledger;
mod retry_lineage;
mod run_submission;
mod terminal_evidence;
pub use candidate_acceptance::{
    CandidateAcceptance, DispatchAcceptance, DispatchAcceptanceReceipt,
};
pub(crate) use candidate_acceptance::{InfrastructureWaiver, OperatorAcceptance, WaivedGate};
pub use controller_record::{
    ClientContext, ControllerRecord, CookControllerFailure, LabStagingJob, RecoveredBy,
    RegisteredReference, RunnerResultProjection, RunnerResultSource,
};
pub use cook_membership::CookMembership;
pub use cook_progress::CookProgress;
pub use cook_workspace_binding::*;
pub use materialization::{
    LabSourceCheckout, Materialization, ServiceSupervisor, SourceCheckout,
    LAB_SOURCE_CHECKOUT_SCHEMA,
};
pub use promotion_state::{PromotionProgress, PromotionProgressFrame};
pub(crate) use promotion_state::{
    ReplacementGateExecution, ReplacementGateFence, ReplacementGateFenceSupersession,
    ReplacementGateJob, ReplacementGateJobAdoption,
};
pub use provider_execution::{
    LocalProviderOwnership, LocalProviderOwnershipState, ProviderExecution, ProviderState,
    RunnerQueue, RunnerQueueState,
};
pub use provider_ledger::{
    provider_executions_of_run, ProviderExecutionEntry, ProviderExecutionState,
    ProviderHeartbeatSource, ProviderRuntimeEvidence,
};
pub use records::*;
pub use retry_lineage::RetryLineage;
pub use run_cancellation::*;
pub use run_owner::{DaemonJobOwner, ProcessOwner, RunOwnerRole, StoredRunOwner};
pub use run_submission::{ControlPlaneSubmission, CookRepositoryComponent, RunSubmission};
#[cfg(any(test, feature = "test-support"))]
pub use runner_continuation::{
    clear_runner_continuation_provider_for_test, RunnerContinuationTestGuard,
};
pub use runner_continuation::{
    register_runner_continuation_provider, runner_authority, runner_live_job_authority,
    RunnerAuthority, RunnerContinuationProvider, RunnerJobReconciliation, RunnerLiveJobAuthority,
};
pub use runner_exec::*;
pub(crate) use runner_job_terminal::RunnerJobTerminal;
pub(crate) use runner_phase::{
    LabExecutionIdentity, LabPreExecutionCircuit, RemoteDispatchCommand,
};
pub use runner_phase::{LabRecordKind, ManagedRecovery, RunnerPhase};
pub use terminal_evidence::{
    ArtifactProjection, ArtifactProjectionFailure, ArtifactRecoveryAction,
    DetachedHandoffCancellation, InterruptedCandidate, InterruptedOwner, PreExecutionRecovery,
    TerminalEvidence,
};
pub(crate) use terminal_transition::{
    project_task_state, reset_for_requeue, set_run_state, settle_run, start_run,
    StateWriteAuthority,
};
pub use terminal_transition::{
    AgentTaskAdvance, AgentTaskTransition, AgentTaskTransitionConflict, AgentTaskTransitionError,
    AGENT_TASK_ILLEGAL_TRANSITION, AGENT_TASK_TRANSITION_CONFLICT,
};
pub use workspace_authority::*;
pub use workspace_claims::*;

pub(crate) use conversion::*;
pub(crate) use cook_delivery_writer::{record_cook_delivery, CookDeliveryCommit};
pub(crate) use lifecycle_record_ops::*;
pub(crate) use runner_continuation::with_runner_continuation;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fail_next_record_write_for_test() {
    store::fail_next_record_write_for_test();
}

pub(crate) use cancellation::is_already_terminal_cancel_error;
#[cfg(test)]
pub(crate) use cancellation::{
    install_before_resolved_cancellation_for_test, install_resolved_cancel_error_for_test,
};

#[cfg(test)]
pub(crate) mod tests;
