//! Pure serializable job-model types.
//!
//! `Job`, `JobStatus`, `JobEvent`, and their runner/daemon companions describe
//! the shape of a homeboy API job as it crosses process boundaries between the
//! controller, daemon, and runner. They are behavior-free serde data types; the
//! job store, persistence, and remote-runner dispatch live beside them in
//! `api_jobs`.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use homeboy_runner_contract::source_snapshot::SourceSnapshot;
use homeboy_runner_contract::{
    JobArtifactMetadata, PathMaterializationPlan, RunnerJobLifecycleMetadata, RunnerLifecycleOwner,
};

/// Stable identity of the daemon that owns a job: its resolved daemon state
/// directory (`--state-dir` / `HOMEBOY_DAEMON_STATE_DIR`, or the default
/// daemon state directory). Every daemon of one Unix user shares one job
/// ledger, so startup recovery, expiry, adoption, delivery, and stop/idle
/// counts act only on jobs of their own scope (#16104). Unlike the daemon
/// lease id, the scope survives a restart in place, so a restarted daemon
/// still re-adopts its own work.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DaemonScope(String);

impl DaemonScope {
    pub fn from_state_dir(state_dir: &std::path::Path) -> Self {
        Self(state_dir.to_string_lossy().into_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    /// This status projected onto the observation/run-listing vocabulary,
    /// where a finished job reads `pass`/`fail`.
    ///
    /// A different vocabulary, not a different format of [`JobStatus::as_str`]:
    /// `RunStatus` spells its terminal states `Pass`/`Fail`, and
    /// `homeboy runs list --status pass` filters on these strings. Merging the
    /// two breaks that filter with no compile error.
    ///
    /// Partial in the other direction — `queued` and `cancelled` have no
    /// `RunStatus` counterpart and pass through as themselves, so the output is
    /// not parseable into `RunStatus`.
    pub fn run_status_label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "pass",
            Self::Failed => "fail",
            Self::Cancelled => "cancelled",
        }
    }

    /// This status as its own canonical wire string. Tests independently pin
    /// serde and this helper to fixed wire labels.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobEventKind {
    Status,
    Stdout,
    Stderr,
    Progress,
    Result,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: Uuid,
    pub operation: String,
    pub status: JobStatus,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    pub event_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_snapshot: Option<SourceSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_materialization_plan: Option<PathMaterializationPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
    /// Daemon lease that accepted this job. Absent when no daemon lease was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_lease_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_runner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by_runner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<JobArtifactMetadata>,
    /// Canonical typed identity for a daemon-accepted execution job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_job_projection: Option<RunnerJobProjection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerJobProjection {
    pub runner_id: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub source: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<RunnerJobLifecycleMetadata>,
}

/// Shared lease/claim identity fields carried by jobs that can be claimed by a
/// runner. Flattened into the owning structs so the on-wire JSON shape is
/// identical to the previously inlined fields (each field keeps its
/// `skip_serializing_if`/`default` attrs verbatim).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobClaimMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by_runner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_expires_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveRunnerJobSummary {
    pub runner_id: String,
    pub job_id: String,
    pub operation: String,
    pub source: String,
    pub kind: String,
    pub status: JobStatus,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub started_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub heartbeat_age_ms: u64,
    #[serde(flatten)]
    pub claim: JobClaimMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_expires_in_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<RunnerJobLifecycleMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_child_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_cell_count: Option<u64>,
    /// The daemon that owns this job can be restarted in place without losing
    /// it: a restarted daemon on the same state directory re-adopts it. Set
    /// from typed store facts only — a running runner exec job whose child
    /// identity was recorded, or a resumable step job. A daemon that does not
    /// report it is treated as not re-adoptable.
    #[serde(default)]
    pub re_adoptable: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunnerJobSource {
    Broker,
    Daemon,
    #[serde(rename = "runner-daemon")]
    RunnerDaemon,
    #[serde(rename = "direct-daemon")]
    DirectDaemon,
    #[serde(rename = "reverse-broker")]
    ReverseBroker,
    Unknown,
}

impl RunnerJobSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Broker => "broker",
            Self::Daemon => "daemon",
            Self::RunnerDaemon => "runner-daemon",
            Self::DirectDaemon => "direct-daemon",
            Self::ReverseBroker => "reverse-broker",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_metadata(value: &str) -> Self {
        match value {
            "broker" => Self::Broker,
            "daemon" => Self::Daemon,
            "runner-daemon" | "runner_daemon" => Self::RunnerDaemon,
            "direct-daemon" | "direct_daemon" => Self::DirectDaemon,
            "reverse-broker" | "reverse_broker" => Self::ReverseBroker,
            _ => Self::Unknown,
        }
    }

    /// Which side of the exchange owns this job's lifecycle.
    ///
    /// Broker-driven kinds are broker-owned; every other kind is
    /// controller-owned.
    pub fn lifecycle_owner(self) -> RunnerLifecycleOwner {
        match self {
            Self::Broker | Self::ReverseBroker => RunnerLifecycleOwner::Broker,
            _ => RunnerLifecycleOwner::Controller,
        }
    }
}

impl fmt::Display for RunnerJobSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRunnerJobRunSummary {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub started_at: String,
    pub command: String,
    pub cwd: Option<String>,
    pub status_note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEvent {
    pub sequence: u64,
    pub job_id: Uuid,
    pub kind: JobEventKind,
    pub timestamp_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// A durable snapshot of a job together with its recorded event log.
///
/// This is the read model the agent-task lifecycle consumes when
/// reconstructing a run's outcome from a runner's job log. It carries only
/// core job types (`Job` + `JobEvent`), so it lives in `api_jobs` rather than
/// the optional runner subsystem.
#[derive(Debug, Clone)]
pub struct RunnerJobLogSnapshot {
    pub job: Job,
    pub events: Vec<JobEvent>,
}

/// Redacted, bounded tails of a running runner exec job's output, served by
/// the daemon's `GET /jobs/:id/output` while the child is still supervised. A
/// finished job carries its output in its result event instead.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunnerJobLiveOutput {
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct DaemonLeaseJobDiagnostics {
    /// Every active in-scope job of a dead generation that was examined.
    pub matching_job_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_job_ids: Vec<Uuid>,
    /// Broker-owned jobs preserved for the replacement daemon. These never
    /// represent a local process that can block daemon replacement.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserved_remote_job_ids: Vec<Uuid>,
    /// Dead supervised work is resumed by its controller driver, never failed
    /// by generic child reconciliation before its retained outcome is observed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserved_controller_job_ids: Vec<Uuid>,
    /// Running jobs with no recorded child identity, left untouched until an
    /// operator runs `homeboy daemon recover --attest-absent`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub needs_attestation_job_ids: Vec<Uuid>,
}

/// Read-only recovery evidence for one active daemon job.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DaemonActiveJobRecoveryEvidence {
    pub job_id: Uuid,
    pub operation: String,
    pub status: JobStatus,
    pub daemon_lease_id: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub started_at_ms: Option<u64>,
    pub terminal_evidence: Option<JobStatus>,
    pub child_pid: Option<u32>,
    pub child_started_at: Option<String>,
    /// Controller work must recover through its driver, including when its
    /// process evidence cannot be projected. It is never operator PID-less work.
    pub controller_owned: bool,
    pub linked_durable_run_id: Option<String>,
    pub linked_durable_run_state: Option<DaemonLinkedDurableRunState>,
    pub linked_durable_run_terminal_status: Option<JobStatus>,
    pub disposition: DaemonActiveJobRecoveryDisposition,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DaemonLinkedDurableRunState {
    Terminal,
    Active,
    Unresolved,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DaemonActiveJobRecoveryDisposition {
    TerminalEvidence,
    DeadChild,
    ReusedChildPid,
    /// The controller driver resumes this job from its durable checkpoint:
    /// either no external execution remains, or the driver re-adopts the live
    /// detached process it supervises.
    DriverRecovery,
    MissingChildIdentityRecoverable,
    /// A dead generation's job with no recorded child identity. Nothing in
    /// process can prove its workload is gone, so it waits for
    /// `homeboy daemon recover --attest-absent <job-id>`.
    NeedsAttestation,
    ProtectedLive,
    BlockingAmbiguous,
    /// Admitted while its daemon drained and held in
    /// `pending_resource_admission`: nothing has started, and the replacement
    /// daemon's startup admission starts it.
    QueuedForReplacement,
}

impl DaemonActiveJobRecoveryDisposition {
    /// Whether a job with this disposition protects its daemon from being
    /// replaced. Durable terminal evidence proves no workload remains; a job
    /// awaiting attestation is left untouched by a replacement exactly as by
    /// this daemon; and a driver-recovery job resumes in the successor's
    /// startup recovery, which re-adopts any live process it supervises.
    pub fn blocks_daemon_replacement(self) -> bool {
        !matches!(
            self,
            Self::TerminalEvidence
                | Self::NeedsAttestation
                | Self::DriverRecovery
                | Self::QueuedForReplacement
        )
    }

    /// Whether this job is work in flight on its daemon: anything but durable
    /// terminal evidence, a dead generation awaiting attestation, or a root
    /// queued for the replacement. A driver-recovery job is in flight; it is
    /// only restart-safe if a successor actually resumes it.
    pub fn in_flight(self) -> bool {
        !matches!(
            self,
            Self::TerminalEvidence | Self::NeedsAttestation | Self::QueuedForReplacement
        )
    }
}

impl DaemonLeaseJobDiagnostics {
    pub fn matching_count(&self) -> usize {
        self.matching_job_ids.len()
    }
    pub fn protected_count(&self) -> usize {
        self.protected_job_ids.len()
    }

    pub fn terminalized_count(&self) -> usize {
        self.matching_count()
            .saturating_sub(self.protected_count())
            .saturating_sub(self.preserved_remote_job_ids.len())
            .saturating_sub(self.preserved_controller_job_ids.len())
            .saturating_sub(self.needs_attestation_job_ids.len())
    }
}

#[cfg(test)]
mod job_status_label_tests {
    use super::JobStatus;

    #[test]
    fn job_status_uses_fixed_wire_and_run_listing_labels() {
        for (status, wire_label, run_label) in [
            (JobStatus::Queued, "queued", "queued"),
            (JobStatus::Running, "running", "running"),
            (JobStatus::Succeeded, "succeeded", "pass"),
            (JobStatus::Failed, "failed", "fail"),
            (JobStatus::Cancelled, "cancelled", "cancelled"),
        ] {
            assert_eq!(
                serde_json::to_value(status).expect("serialize"),
                serde_json::json!(wire_label),
                "{status:?}"
            );
            assert_eq!(status.as_str(), wire_label);
            assert_eq!(status.run_status_label(), run_label);
        }
    }
}
