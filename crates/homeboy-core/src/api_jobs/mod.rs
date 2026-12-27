pub mod agent_task_terminal_recovery;
pub(crate) mod persistence;
mod remote_runner;
mod runner_job_preparation;
pub(crate) mod sql_store;
#[cfg(test)]
pub(crate) use sql_store::{ACTIVE_JOBS_QUERY, PENDING_STEP_DELIVERY_COUNT_QUERY};
mod runner_job_terminal;
pub use runner_job_terminal::{
    record_runner_guard_diagnostic, RunnerJobTerminal, RUNNER_GUARD_METADATA_KEY,
};
mod store;
mod summary;
mod types;

pub use crate::runner_job_execution_context::RunnerJobExecutionContext;
pub(crate) use persistence::timestamp_ms;
pub(crate) use remote_runner::canonical_run_ref_metadata;
pub use remote_runner::{
    runner_api_submission_payload_fingerprint, JobArtifactMetadata, RemoteRunnerJobRequest,
    RemoteRunnerJobResult, RemoteRunnerObservationRunDetail, RemoteRunnerPreSpawnFailure,
    RemoteRunnerTerminalResult, RunnerJobCancelRequest, RunnerJobLifecycleMetadata,
    RunnerJobProjectionCancelRequest,
};
pub(crate) use runner_job_preparation::with_runner_job_preparation;
pub use runner_job_preparation::{
    register_runner_job_preparation_provider, RunnerJobPreparationProvider,
};
pub use store::queued_observers::{
    ATTACHED_EXEC_DEADLINE_MS, QUEUED_OWNER_DEADLINE_MS, QUEUED_OWNER_HEARTBEAT_METADATA,
};
pub(crate) use store::ControllerJobState;
pub(crate) use store::ControllerJobSubmissionOutcome;
pub(crate) use store::LocalChildStartDiscriminator;
pub(crate) use store::LocalRunnerJob;
pub(crate) use store::LocalRunnerJobRequest;
pub(crate) use store::{ControllerJobStartOutcome, ControllerRestart};
pub use store::{
    JobHandle, JobLedgerReader, JobRunner, JobStore, LabWorkspaceJob, RecoveredTerminalJob,
};
pub use summary::{active_runner_job_run_summary, active_runner_job_run_summary_if_durable};
pub use types::{
    ActiveRunnerJobRunSummary, ActiveRunnerJobSummary, DaemonActiveJobRecoveryDisposition,
    DaemonActiveJobRecoveryEvidence, DaemonLeaseJobDiagnostics, DaemonLinkedDurableRunState,
    DaemonScope, Job, JobEvent, JobEventKind, JobStatus, RunnerJobLiveOutput, RunnerJobLogSnapshot,
    RunnerJobProjection, RunnerJobSource,
};

/// Read-only projection for inspecting one durable daemon job without exposing
/// the store's private request payload or mutating lifecycle state.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DaemonJobInspection {
    pub job: Job,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_durable_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_identity: Option<DaemonJobChildIdentity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_disposition: Option<String>,
    /// Driver-owned checkpoint retained for explicit full evidence requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<serde_json::Value>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DaemonJobChildIdentity {
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_group_id: Option<u32>,
}

#[cfg(test)]
mod tests;
