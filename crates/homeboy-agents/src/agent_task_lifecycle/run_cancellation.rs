//! Durable cancellation state. Transport and receipt payloads are retained as
//! evidence; decisions use the typed request fields, not run metadata.

use homeboy_core::api_jobs::JobStatus;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunCancellation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<SupersededCancellation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Value>,
    /// The immutable `run.cancelled` receipt payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancelled_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_unsupported: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_pending: Option<RunnerCancellationPending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_submission: Option<CancellationRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_job: Option<ControllerJobCancellation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_status_error: Option<ControllerCancellationStatusError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_for_terminal_provider: Option<CancellationRequest>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancellationRequest {
    pub requested_at: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SupersededCancellation {
    pub requested_at: String,
    pub reason: String,
    pub provenance: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunnerCancellationPending {
    pub runner_id: String,
    pub runner_job_id: String,
    pub runner_job_status: JobStatus,
    pub requested_at: String,
    pub reason: String,
    pub recovery_action: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerCancellationPhase {
    Requesting,
    Requested,
    Cancelled,
    Settled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControllerJobCancellation {
    pub controller_job_id: String,
    pub phase: ControllerCancellationPhase,
    pub status: Option<JobStatus>,
    pub request: CancellationRequest,
    pub last_checked_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControllerCancellationStatusError {
    pub checked_at: String,
    pub error: String,
}
