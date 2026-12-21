use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::pending_admission::PendingAdmission;
use crate::process::{self, ProcessIdentityState, ProcessStartIdentity};
use fs4::fs_std::FileExt;
use homeboy_lab_contract::lab::execution_envelope::lab_runner_workload_from_execution_envelope;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;
use uuid::Uuid;

#[cfg(test)]
use super::persistence::reconcile_stale_jobs;
use super::persistence::{
    apply_event_retention, compact_terminal_jobs, expire_submission_keys, job_not_found,
    lookup_tombstone, recovered_terminal_from_result, timestamp_ms, tombstone_store_report,
    validate_transition, JobStoreCompactionEvidence, ReplayTombstoneKind,
    DEFAULT_EVENT_RETENTION_LIMIT, DEFAULT_TERMINAL_JOB_RETENTION_BYTES,
    DEFAULT_TERMINAL_JOB_RETENTION_LIMIT,
};
use super::remote_runner;
use super::remote_runner::JobArtifactMetadata;
use super::sql_store::{self, SqlSyncState};
use super::types::{DaemonScope, Job, JobEvent, JobEventKind, JobStatus, RunnerJobProjection};
use crate::error::{Error, Result};
use crate::runner_execution_envelope::PathMaterializationPlan;
use crate::source_snapshot::SourceSnapshot;

mod admission_host;
mod controller_completion;
#[cfg(test)]
mod daemon_scope_tests;
#[cfg(test)]
mod gate_reserve_tests;
mod gate_weight;
#[cfg(test)]
mod gate_weight_tests;
pub(super) mod queued_observers;
mod readiness_lane;
#[cfg(test)]
mod readiness_lane_tests;
mod reconciliation;
mod restart_disposition;
#[cfg(test)]
mod retention_io_tests;

pub(crate) use restart_disposition::ControllerRestart;
pub(super) mod terminal_delivery;

/// A reservation bounds the silence between durable admission and persisting a
/// child identity. Each pre-spawn progress event the worker records renews it,
/// so a slow store under load cannot expire a worker that is still advancing.
/// The deadline only reaps orphans: while this daemon's worker for the job is
/// alive, reconciliation renews the lease instead of failing the job (#18318).
const LOCAL_CHILD_RESERVATION_LEASE_MS: u64 = 60_000;
/// Admissions protect the controller-to-daemon handoff window. A stopped
/// controller must eventually stop consuming daemon replacement capacity.
pub(crate) const ADMISSION_RESERVATION_LEASE_MS: u64 = 30_000;
const LOCAL_CHILD_CANCELLATION_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub(crate) struct AdmissionReservation {
    pub(crate) job: Job,
    pub(crate) token: String,
    pub(crate) expires_at_ms: u64,
    pub(crate) created: bool,
}

#[derive(Debug, Clone, Default)]
pub struct JobStore {
    pub(super) inner: Arc<Mutex<JobStoreInner>>,
    pub(super) next_event_sequence: Arc<AtomicU64>,
    pub(super) persistence: Option<Arc<JobStorePersistence>>,
    pub(super) daemon_lease_id: Option<String>,
    /// Health evidence refreshed outside request workers.
    pub(crate) daemon_freshness_snapshot: Arc<Mutex<Option<crate::daemon::DaemonFreshnessReport>>>,
    pub(crate) health_revision: Arc<AtomicU64>,
    /// The daemon scope this store acts for; see [`JobStore::owns`].
    pub(super) daemon_scope: Option<DaemonScope>,
    /// Jobs whose capacity-queued local child worker thread is alive in this
    /// process. Shared by every clone, so the reservation reconciler can tell
    /// a slow, live worker from an orphaned reservation (#18318).
    pub(super) live_local_child_workers: Arc<Mutex<HashSet<Uuid>>>,
    /// Last owner heartbeat for each queued job whose waiting client opted in
    /// to queued-owner liveness; see the `queued_observers` module (#18601).
    pub(super) queued_observers: Arc<Mutex<HashMap<Uuid, u64>>>,
    #[cfg(test)]
    terminal_write_failures: Arc<AtomicU64>,
    #[cfg(test)]
    durable_write_failures: Arc<AtomicU64>,
}

/// One read-only connection to the durable job ledger at a path, shared by
/// every job a caller reads in one pass. Never loads the live mirror, opens a
/// writer, or reads events. An uninitialized ledger has no jobs.
pub struct JobLedgerReader {
    path: PathBuf,
    connection: Option<rusqlite::Connection>,
}

impl JobLedgerReader {
    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            connection: sql_store::open_sql_store_readonly(path)?,
        })
    }

    /// Read one durable job.
    pub fn job(&self, job_id: Uuid) -> Result<Option<Job>> {
        let Some(connection) = self.connection.as_ref() else {
            return Ok(None);
        };
        Ok(
            sql_store::read_job_readonly(connection, &self.path, job_id, false)?
                .map(|stored| stored.job),
        )
    }

    /// Read one durable job with the daemon scope that admitted it.
    pub(crate) fn scoped_job(&self, job_id: Uuid) -> Result<Option<(Job, Option<DaemonScope>)>> {
        let Some(connection) = self.connection.as_ref() else {
            return Ok(None);
        };
        Ok(
            sql_store::read_job_readonly(connection, &self.path, job_id, false)?
                .map(|stored| (stored.job, stored.daemon_scope)),
        )
    }
}

/// Minimal read-only inventory for observation-schema replacement admission.
#[derive(Debug)]
pub struct UpgradeJobWork {
    pub job: Job,
    pub linked_run_id: Option<String>,
    pub in_flight: bool,
}

impl JobStore {
    pub fn upgrade_work_at_path(path: &Path) -> Result<Vec<UpgradeJobWork>> {
        let mut jobs = sql_store::read_active_jobs_readonly(path)?.unwrap_or_default();
        jobs.sort_by_key(|stored| (stored.job.created_at_ms, stored.job.id));
        Ok(jobs
            .into_iter()
            .map(|stored| UpgradeJobWork {
                linked_run_id: stored_job_durable_run_id(&stored),
                in_flight: stored.job.status != JobStatus::Queued
                    || stored.job.claim_id.is_some()
                    || stored.admission_lease.is_some()
                    || stored.local_child.is_some(),
                job: stored.job,
            })
            .collect())
    }

    /// Inspect one exact controller driver generation. An active match blocks
    /// pruning rather than silently excluding work that could resume later.
    pub fn terminal_controller_job_ids(&self, job_type: &str, version: u32) -> Result<Vec<Uuid>> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let snapshot = JobStoreInner {
            jobs: self.jobs_with_history(
                &inner,
                sql_store::TerminalJobs::ControllerType {
                    job_type,
                    omit: &[],
                },
            )?,
            ..JobStoreInner::default()
        };
        terminal_controller_job_ids_in(&snapshot, job_type, version)
    }

    /// Prune only an operator-reviewed set of terminal jobs for one driver
    /// generation. Recheck the complete identity set under the durable lock and
    /// preserve replay tombstones exactly as automatic compaction does.
    pub fn prune_terminal_controller_jobs(
        &self,
        job_type: &str,
        version: u32,
        expected_ids: &[Uuid],
    ) -> Result<Vec<Uuid>> {
        if expected_ids.is_empty()
            || expected_ids.iter().copied().collect::<HashSet<_>>().len() != expected_ids.len()
        {
            return Err(Error::validation_invalid_argument(
                "expected_ids",
                "provide a non-empty list of distinct exact job ids",
                None,
                None,
            ));
        }
        self.durable_transaction(|inner| {
            self.load_full_history(inner)?;
            let ids = terminal_controller_job_ids_in(inner, job_type, version)?;
            let mut expected = expected_ids.to_vec();
            expected.sort_unstable();
            if ids != expected {
                return Err(Error::validation_invalid_argument(
                    "expected_ids",
                    "controller job inventory changed; re-inspect before pruning",
                    None,
                    None,
                ));
            }
            let removed = ids.iter().copied().collect::<HashSet<_>>();
            let terminal_jobs = ids
                .iter()
                .map(|id| (*id, inner.jobs[id].job.clone()))
                .collect::<HashMap<_, _>>();
            expire_submission_keys(
                &mut inner.submission_keys,
                &mut inner.expired_submission_keys,
                &mut inner.controller_submissions,
                &mut inner.expired_controller_submissions,
                &removed,
                &terminal_jobs,
            );
            inner.jobs.retain(|id, _| !removed.contains(id));
            Ok(ids)
        })
    }

    /// Stable process-local ownership key for runtime state associated with this
    /// durable queue. Independent test stores must never share supervisors.
    pub(crate) fn runtime_registry_scope(&self) -> String {
        match &self.persistence {
            Some(persistence) => std::fs::canonicalize(&persistence.path)
                .unwrap_or_else(|_| persistence.path.clone())
                .to_string_lossy()
                .into_owned(),
            None => format!("memory:{:p}", std::sync::Arc::as_ptr(&self.inner)),
        }
    }
}

fn terminal_controller_job_ids_in(
    inner: &JobStoreInner,
    job_type: &str,
    version: u32,
) -> Result<Vec<Uuid>> {
    if job_type.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "job_type",
            "require an exact controller job type",
            None,
            None,
        ));
    }
    let mut ids = Vec::new();
    for (id, stored) in &inner.jobs {
        if !stored.controller_job.as_ref().is_some_and(|controller| {
            controller.job_type == job_type && controller.version == version
        }) {
            continue;
        }
        if !stored.job.status.is_terminal()
            || stored.job.operation != format!("controller.{job_type}")
        {
            return Err(Error::validation_invalid_argument(
                "job_type",
                format!(
                    "controller job {id} is active or has inconsistent ownership; refusing prune"
                ),
                Some(job_type.to_string()),
                None,
            ));
        }
        ids.push(*id);
    }
    ids.sort_unstable();
    Ok(ids)
}

#[derive(Debug)]
pub(super) struct JobStorePersistence {
    pub(super) path: PathBuf,
    pub(super) event_retention_limit: usize,
    pub(super) terminal_job_retention_limit: usize,
    pub(super) terminal_job_retention_bytes: usize,
    pub(super) terminal_job_collection_window_ms: u64,
    /// What this process last read from or wrote to the SQL store, kept under
    /// the transaction lock. While the database still reports the recorded
    /// generation the in-memory snapshot is authoritative and the reload is
    /// skipped; the per-job digests let a commit write only changed rows.
    pub(super) synced: Mutex<SqlSyncState>,
    connection: Mutex<Option<rusqlite::Connection>>,
}

impl JobStorePersistence {
    pub(super) fn new(
        path: PathBuf,
        event_retention_limit: usize,
        terminal_job_retention_limit: usize,
        terminal_job_retention_bytes: usize,
    ) -> Self {
        Self {
            path,
            event_retention_limit,
            terminal_job_retention_limit,
            terminal_job_retention_bytes,
            terminal_job_collection_window_ms: 86_400_000,
            synced: Mutex::new(SqlSyncState::default()),
            connection: Mutex::new(None),
        }
    }

    fn connection(&self) -> Result<MutexGuard<'_, Option<rusqlite::Connection>>> {
        let mut connection = self
            .connection
            .lock()
            .expect("store connection mutex poisoned");
        if connection.is_none() {
            *connection = Some(sql_store::open_sql_store(&self.path)?);
        }
        Ok(connection)
    }

    fn synced_generation(&self) -> Option<i64> {
        self.synced
            .lock()
            .expect("store sync mutex poisoned")
            .generation
    }

    fn forget_synced_state(&self) {
        *self.synced.lock().expect("store sync mutex poisoned") = SqlSyncState::default();
    }

    fn record_synced_state(&self, state: SqlSyncState) {
        *self.synced.lock().expect("store sync mutex poisoned") = state;
    }
}

/// The advisory lock held for one authoritative durable-store transaction.
///
/// Keep this private: callers must use [`JobStore::durable_transaction`] so
/// they cannot mutate a stale in-memory snapshot between reload and commit.
pub(super) struct DurableStoreTransaction {
    // `flock` is process-wide on some targets but is not reentrant across file
    // descriptors. Serialize local stores before taking the cross-process lock.
    _process_guard: MutexGuard<'static, ()>,
    _file: File,
}

#[derive(Debug, Clone, Default)]
pub(super) struct JobStoreInner {
    pub(super) jobs: HashMap<Uuid, StoredJob>,
    pub(super) submission_keys: HashMap<String, RemoteRunnerSubmission>,
    pub(super) expired_submission_keys: HashMap<String, RemoteRunnerSubmission>,
    pub(super) controller_submissions: HashMap<String, ControllerJobSubmission>,
    pub(super) expired_controller_submissions: HashMap<String, ControllerJobSubmission>,
    pub(super) compaction: Option<JobStoreCompactionEvidence>,
    /// Terminal history a retention pass measured in SQL but left unloaded,
    /// as `(jobs, bytes)`. It counts against the budgets in the next commit,
    /// then resets.
    pub(super) unloaded_terminal_history: (usize, usize),
}

/// A durable, caller-owned admission identity. The fingerprint makes reuse of a
/// key with different work fail closed instead of silently selecting a job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RemoteRunnerSubmission {
    pub(super) fingerprint: String,
    pub(super) job_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ControllerJobState {
    pub(crate) job_type: String,
    pub(crate) version: u32,
    /// Private daemon-store state. It is never copied into `JobEvent` data.
    pub(crate) request: Value,
    /// Driver-owned safe projection exposed in the queued event and API logs.
    pub(crate) public_request: Value,
    pub(crate) request_digest: String,
    /// Optional semantic identity that coalesces matching work only while its
    /// durable job remains nonterminal. The caller's idempotency key still
    /// permanently identifies this particular submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) active_idempotency_key: Option<String>,
    /// The controller-minted durable run this job executes for, declared by
    /// the driver from its typed request and persisted at admission — before
    /// any driver work can escape the daemon lifecycle. Recovery reconciles
    /// this job from the linked run's terminal state without parsing the
    /// opaque request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) linked_durable_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) checkpoint: Option<Value>,
    #[serde(default)]
    pub(crate) cancellation_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cancellation_reason: Option<String>,
    /// The workflow timeout won cancellation of this child, not an operator.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) workflow_timeout: bool,
    /// A durable owner marker is written before a daemon dispatches this job.
    /// Startup replaces an abandoned marker with one recovery claim before it
    /// invokes the driver's recovery entry point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) execution_claim_id: Option<String>,
    #[serde(default)]
    pub(crate) recovery_attempted: bool,
    /// The controller job that submitted this one (a workflow instance for its
    /// step jobs). Cancelling a parent cancels its active children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_job_id: Option<Uuid>,
    /// Why this admitted job waits in `pending_resource_admission` instead of
    /// starting (`daemon_draining`). A draining lease never starts it; the
    /// replacement daemon's startup admission clears it and starts the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_admission_reason: Option<String>,
}

impl ControllerJobState {
    pub(crate) fn workflow_timeout_error(&self, status: JobStatus) -> Option<&str> {
        self.cancellation_reason
            .as_deref()
            .filter(|_| self.workflow_timeout && status == JobStatus::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ControllerJobSubmission {
    pub(super) fingerprint: String,
    pub(super) job_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) terminal_job: Option<Job>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredJob {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) attached_exec_heartbeat_ms: Option<u64>,
    /// Durable admission state for direct exec and gate jobs, owned by the executing daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_admission_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_execution_envelope:
        Option<crate::runner_execution_envelope::RunnerExecutionEnvelope>,
    pub(super) job: Job,
    /// Rows of their own in the SQL store, so a job row deserializes without
    /// them.
    #[serde(default)]
    pub(super) events: Vec<JobEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) admission_idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) controller_job: Option<ControllerJobState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) admission_lease: Option<AdmissionLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) remote_runner: Option<remote_runner::StoredRemoteRunnerJob>,
    /// Typed execution identity for a daemon-local child submitted on behalf of
    /// a remote runner. This lets `/jobs` project the accepted runner job without
    /// inventing a synthetic durable run ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) local_runner: Option<LocalRunnerJob>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) local_child: Option<LocalChildExecution>,
    /// Daemon scope that created or admitted this job (#16104). Records
    /// persisted before scopes existed carry none. Startup adopts every
    /// non-terminal scope-less controller under the exclusive owner lock,
    /// regardless of lease identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) daemon_scope: Option<DaemonScope>,
}

impl StoredJob {
    /// The recorded PID and kernel start identity a restarted daemon re-adopts
    /// this job's child by. A platform without a start discriminator records
    /// none, and such a child cannot be re-adopted.
    fn recorded_child_start(&self) -> Option<(u32, ProcessStartIdentity)> {
        let child = self.local_child.as_ref()?.process.as_ref()?;
        Some((child.pid, child.discriminator.start_identity()?))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AdmissionLease {
    token: String,
    expires_at_ms: u64,
    #[serde(default)]
    renewals: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LocalRunnerJob {
    pub(crate) runner_id: String,
    pub(crate) command: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) lifecycle: Option<super::remote_runner::RunnerJobLifecycleMetadata>,
    /// Exact direct-daemon authority required to execute this queued job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace_owner_lease: Option<crate::workspace_claim::WorkspaceOwnerLease>,
}

/// Marks a local child worker live in this process until dropped.
struct LocalChildWorkerLiveness {
    workers: Arc<Mutex<HashSet<Uuid>>>,
    job_id: Uuid,
}

impl LocalChildWorkerLiveness {
    fn register(store: &JobStore, job_id: Uuid) -> Self {
        store
            .live_local_child_workers
            .lock()
            .expect("live local child workers mutex poisoned")
            .insert(job_id);
        Self {
            workers: Arc::clone(&store.live_local_child_workers),
            job_id,
        }
    }
}

impl Drop for LocalChildWorkerLiveness {
    fn drop(&mut self) {
        if let Ok(mut workers) = self.workers.lock() {
            workers.remove(&self.job_id);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct LocalChildExecution {
    reservation_id: String,
    reservation_expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gate_slot: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) process: Option<LocalChildProcessIdentity>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct LocalChildProcessIdentity {
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_group_id: Option<u32>,
    discriminator: LocalChildStartDiscriminator,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum LocalChildStartDiscriminator {
    ProcessStartIdentity {
        identity: ProcessStartIdentity,
    },
    LinuxProcStatStarttimeTicks {
        ticks: u64,
    },
    Unsupported {
        evidence: String,
    },
    /// A newer daemon wrote a discriminator this binary cannot interpret.
    #[serde(other)]
    Unknown,
}

impl From<ProcessStartIdentity> for LocalChildStartDiscriminator {
    fn from(identity: ProcessStartIdentity) -> Self {
        match identity {
            // Keep writing the discriminator understood by older Lab binaries.
            ProcessStartIdentity::Linux { starttime_ticks } => Self::LinuxProcStatStarttimeTicks {
                ticks: starttime_ticks,
            },
            identity @ ProcessStartIdentity::Macos { .. } => {
                Self::ProcessStartIdentity { identity }
            }
        }
    }
}

impl LocalChildStartDiscriminator {
    fn start_identity(&self) -> Option<ProcessStartIdentity> {
        match self {
            Self::ProcessStartIdentity { identity } => Some(identity.clone()),
            Self::LinuxProcStatStarttimeTicks { ticks } => Some(ProcessStartIdentity::Linux {
                starttime_ticks: *ticks,
            }),
            Self::Unsupported { .. } | Self::Unknown => None,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct DurableJobStore {
    pub(super) jobs: Vec<StoredJob>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) submission_keys: HashMap<String, RemoteRunnerSubmission>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) expired_submission_keys: HashMap<String, RemoteRunnerSubmission>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) controller_submissions: HashMap<String, ControllerJobSubmission>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) expired_controller_submissions: HashMap<String, ControllerJobSubmission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) compaction: Option<JobStoreCompactionEvidence>,
}

#[derive(Debug)]
pub struct JobRunner {
    pub job_id: Uuid,
    pub handle: JoinHandle<()>,
}

/// Durable inputs shared by local-runner job creation and capacity admission.
#[derive(Clone)]
pub(crate) struct LocalRunnerJobRequest {
    pub(crate) operation: String,
    pub(crate) source_snapshot: Option<SourceSnapshot>,
    pub(crate) metadata: Option<Value>,
    pub(crate) path_materialization_plan: Option<PathMaterializationPlan>,
    pub(crate) local_runner: Option<LocalRunnerJob>,
    pub(crate) admission_idempotency_key: Option<String>,
}

/// The durable result of a controller submission lookup or admission.
pub(crate) enum ControllerJobSubmissionOutcome {
    Submitted(Uuid),
    Existing(Box<Job>),
}

pub(crate) enum ControllerJobStartOutcome {
    Claimed(ControllerJobState),
    Existing,
}

#[derive(Debug, Clone)]
pub struct JobHandle {
    store: JobStore,
    job_id: Uuid,
}

impl JobStore {
    pub(super) fn begin_durable_transaction(&self) -> Result<Option<DurableStoreTransaction>> {
        let Some(persistence) = &self.persistence else {
            return Ok(None);
        };
        static DURABLE_STORE_PROCESS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let process_guard = DURABLE_STORE_PROCESS_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .expect("durable store process mutex poisoned");
        let parent = persistence
            .path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create {}", parent.display())),
            )
        })?;
        let name = persistence
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("daemon-jobs");
        let path = parent.join(format!(".{name}.transaction.lock"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // This persistent lock has no payload; opening it must retain any existing bytes.
            .truncate(false)
            .open(&path)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(format!("open {}", path.display())))
            })?;
        file.lock_exclusive().map_err(|error| {
            Error::internal_io(error.to_string(), Some(format!("lock {}", path.display())))
        })?;
        Ok(Some(DurableStoreTransaction {
            _process_guard: process_guard,
            _file: file,
        }))
    }

    pub(super) fn reload_durable_snapshot_already_locked(
        &self,
        path: &std::path::Path,
        inner: &mut JobStoreInner,
    ) -> Result<()> {
        let persistence = self
            .persistence
            .as_ref()
            .filter(|persistence| persistence.path == path);
        let persistence =
            persistence.ok_or_else(|| Error::internal_unexpected("missing store persistence"))?;
        let connection_guard = persistence.connection()?;
        let connection = connection_guard
            .as_ref()
            .expect("initialized store connection");
        let persistence = Some(persistence);
        let generation = sql_store::read_store_generation(connection).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!(
                    "read daemon job store generation {}",
                    path.display()
                )),
            )
        })?;
        if let (Some(persistence), Some(generation)) = (persistence, generation) {
            if persistence.synced_generation() == Some(generation) {
                return Ok(());
            }
        }
        // The caller holds the transaction lock, so no writer can commit
        // between the generation read above and this load.
        let (durable, state) = match sql_store::load_sql_store(connection, path) {
            Ok(loaded) => loaded,
            Err(error) => {
                if let Some(persistence) = persistence {
                    persistence.forget_synced_state();
                }
                return Err(error);
            }
        };
        if let Some(persistence) = persistence {
            persistence.record_synced_state(state);
        }
        self.install_durable_snapshot(inner, durable);
        Ok(())
    }

    fn install_durable_snapshot(&self, inner: &mut JobStoreInner, durable: DurableJobStore) {
        let next_sequence = durable
            .jobs
            .iter()
            .flat_map(|stored| stored.events.iter().map(|event| event.sequence))
            .max()
            .unwrap_or_default();
        inner.jobs = durable
            .jobs
            .into_iter()
            .map(|stored| (stored.job.id, stored))
            .collect();
        inner.submission_keys = durable.submission_keys;
        inner.expired_submission_keys = durable.expired_submission_keys;
        inner.controller_submissions = durable.controller_submissions;
        inner.expired_controller_submissions = durable.expired_controller_submissions;
        inner.compaction = durable.compaction;
        self.next_event_sequence
            .fetch_max(next_sequence, Ordering::SeqCst);
    }

    /// Apply one mutation to the current durable snapshot and commit it before
    /// releasing the inter-process lock. The closure is the only supported path
    /// for a durable whole-snapshot mutation.
    pub(super) fn durable_transaction<T>(
        &self,
        mutation: impl FnOnce(&mut JobStoreInner) -> Result<T>,
    ) -> Result<T> {
        let transaction = self.begin_durable_transaction()?;
        let mut inner = self.inner.lock().expect("job store mutex poisoned");
        if let Some(persistence) = &self.persistence {
            self.reload_durable_snapshot_already_locked(&persistence.path, &mut inner)?;
        }
        let prior = inner.clone();
        let output = match mutation(&mut inner) {
            Ok(output) => output,
            Err(error) => {
                *inner = prior;
                if let Some(persistence) = &self.persistence {
                    persistence.forget_synced_state();
                }
                return Err(error);
            }
        };
        if transaction.is_some() {
            if let Err(error) = self.persist_inner_already_locked(&mut inner) {
                *inner = prior;
                if let Some(persistence) = &self.persistence {
                    persistence.forget_synced_state();
                }
                return Err(error);
            }
        }
        drop(inner);
        drop(transaction);
        self.health_revision.fetch_add(1, Ordering::Release);
        Ok(output)
    }

    /// Compact retained terminal history when it exceeds its budget.
    ///
    /// Indexed deadline probes skip the budget calculation when nothing can
    /// be collected. Keep the calculation and collection on the maintenance
    /// tick so neither runs inside a job write.
    pub(crate) fn compact_retained_history(&self) -> Result<()> {
        self.durable_transaction(|inner| {
            let Some(persistence) = &self.persistence else {
                return Ok(());
            };
            let due = sql_store::retention_due(
                persistence
                    .connection()?
                    .as_ref()
                    .expect("initialized store connection"),
                &persistence.path,
                persistence.terminal_job_retention_limit,
                persistence.terminal_job_retention_bytes,
                persistence.terminal_job_collection_window_ms,
                inner,
            )?;
            if due {
                self.load_history_for_compaction(inner)?;
            }
            Ok(())
        })
    }

    /// An exact operator prune checks its expected set against every terminal
    /// row, so it reads the whole history.
    fn load_full_history(&self, inner: &mut JobStoreInner) -> Result<()> {
        if let Some(persistence) = &self.persistence {
            let connection_guard = persistence.connection()?;
            if let Some(connection) = connection_guard.as_ref() {
                let (durable, baseline) =
                    sql_store::load_sql_store_for_prune(connection, &persistence.path)?;
                for stored in durable.jobs {
                    inner.jobs.entry(stored.job.id).or_insert(stored);
                }
                persistence.record_synced_state(baseline);
            }
        }
        Ok(())
    }

    /// Load only terminal rows a retention pass can change. The remaining
    /// ordinary terminal history is represented by the ledger's totals.
    pub(super) fn load_history_for_compaction(&self, inner: &mut JobStoreInner) -> Result<()> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        let now = super::persistence::timestamp_ms();
        let collection_deadline = now.saturating_sub(persistence.terminal_job_collection_window_ms);
        let workflow_deadline = now.saturating_sub(
            crate::defaults::load_config()
                .retention
                .workflow_instance_days
                .saturating_mul(86_400_000),
        );
        let connection_guard = persistence.connection()?;
        let Some(connection) = connection_guard.as_ref() else {
            return Ok(());
        };
        let mut unloaded = sql_store::terminal_totals(connection, &persistence.path)?;
        for (job_id, bytes) in sql_store::collectible_history(
            connection,
            &persistence.path,
            collection_deadline,
            workflow_deadline,
        )? {
            let Some(mut stored) =
                sql_store::read_job_readonly(connection, &persistence.path, job_id, true)?
            else {
                continue;
            };
            if let Some(bytes) = bytes {
                unloaded = unloaded
                    .0
                    .checked_sub(1)
                    .zip(unloaded.1.checked_sub(bytes))
                    .ok_or_else(|| {
                        Error::internal_unexpected("inconsistent daemon terminal totals")
                    })?;
            }
            persistence
                .synced
                .lock()
                .expect("store sync mutex poisoned")
                .include_job(&mut stored)?;
            inner.jobs.entry(job_id).or_insert(stored);
        }
        inner.unloaded_terminal_history = unloaded;
        Ok(())
    }

    /// Mutate one exact job, loading retained history only for this operation.
    pub(super) fn durable_job_transaction<T>(
        &self,
        job_id: Uuid,
        mutation: impl FnOnce(&mut JobStoreInner) -> Result<T>,
    ) -> Result<T> {
        self.durable_transaction(|inner| {
            if !inner.jobs.contains_key(&job_id) {
                let mut stored = self.read_stored_job(inner, job_id, true)?.into_owned();
                if let Some(persistence) = &self.persistence {
                    persistence
                        .synced
                        .lock()
                        .expect("store sync mutex poisoned")
                        .include_job(&mut stored)?;
                }
                inner.jobs.insert(job_id, stored);
            }
            mutation(inner)
        })
    }

    /// Commit the supplied authoritative in-memory state. The caller holds the
    /// durable transaction lock and `inner` mutex; this helper never reloads or
    /// acquires either lock.
    pub(super) fn persist_inner_already_locked(&self, inner: &mut JobStoreInner) -> Result<()> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        #[cfg(test)]
        if self
            .durable_write_failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(Error::internal_io(
                "injected durable store write failure",
                None,
            ));
        }
        // Move the view out instead of cloning it: compaction and the commit
        // work on the owned snapshot, and it is moved back whatever happens.
        // Callers restore their pre-mutation copy when this returns an error.
        // Capture terminal evidence before compaction can remove a newly
        // reconciled row. It commits in the same transaction as that removal.
        let mut terminal_deliveries = Vec::new();
        for stored in inner
            .jobs
            .values()
            .filter(|stored| stored.job.status.is_terminal())
        {
            let Some(controller) = &stored.controller_job else {
                continue;
            };
            if controller.job_type != crate::daemon::step_job::STEP_JOB_TYPE {
                continue;
            }
            let error = (stored.job.status == JobStatus::Failed).then(|| {
                stored.events.iter().rev().find(|event| event.kind == JobEventKind::Error)
                    .map(|event| serde_json::json!({"message": event.message, "data": event.data}))
                    .unwrap_or_else(|| serde_json::json!({"message": "step failed during recovery", "stale_reason": stored.job.stale_reason}))
            });
            if let Some(delivery) = crate::daemon::step_job::terminal_delivery(
                &stored.job.id.to_string(),
                &controller.request,
                controller.checkpoint.as_ref(),
                Some(stored.job.status),
                error,
                controller.cancellation_requested || stored.job.status == JobStatus::Cancelled,
                stored.daemon_scope.as_ref(),
            )? {
                terminal_deliveries.push(delivery);
            }
        }
        let mut durable = DurableJobStore {
            jobs: std::mem::take(&mut inner.jobs).into_values().collect(),
            submission_keys: std::mem::take(&mut inner.submission_keys),
            expired_submission_keys: std::mem::take(&mut inner.expired_submission_keys),
            controller_submissions: std::mem::take(&mut inner.controller_submissions),
            expired_controller_submissions: std::mem::take(
                &mut inner.expired_controller_submissions,
            ),
            compaction: inner.compaction.take(),
        };
        compact_terminal_jobs(
            &mut durable,
            std::mem::take(&mut inner.unloaded_terminal_history),
            persistence.event_retention_limit,
            persistence.terminal_job_retention_limit,
            persistence.terminal_job_retention_bytes,
            persistence.terminal_job_collection_window_ms,
        );
        let committed = sql_store::commit_sql_store(
            persistence
                .connection()?
                .as_mut()
                .expect("initialized store connection"),
            &persistence.path,
            &mut durable,
            &persistence.synced,
            &terminal_deliveries,
        );
        inner.jobs = durable
            .jobs
            .into_iter()
            .filter(|stored| committed.is_err() || !stored.job.status.is_terminal())
            .map(|stored| (stored.job.id, stored))
            .collect();
        inner.submission_keys = durable.submission_keys;
        inner.expired_submission_keys = durable.expired_submission_keys;
        inner.controller_submissions = durable.controller_submissions;
        inner.expired_controller_submissions = durable.expired_controller_submissions;
        inner.compaction = durable.compaction;
        if committed.is_ok() {
            self.health_revision.fetch_add(1, Ordering::Release);
        }
        committed
    }

    /// The durable file this store persists to, if any.
    pub(crate) fn persistence_path(&self) -> Option<PathBuf> {
        self.persistence
            .as_ref()
            .map(|persistence| persistence.path.clone())
    }

    /// Whether the observation store at `path` holds a durable job ledger.
    /// Never creates one.
    pub fn exists_at_path(path: &Path) -> bool {
        sql_store::sql_store_initialized(path).unwrap_or(false)
    }

    /// Exact private controller authorization, read without migration or writes.
    pub fn controller_checkpoint_at_path(
        path: &Path,
        job_id: Uuid,
    ) -> Result<Option<(JobStatus, bool, Value)>> {
        let Some((Some(stored), _)) = sql_store::read_job_and_controller_submissions(path, job_id)?
        else {
            return Ok(None);
        };
        let Some(controller) = stored.controller_job else {
            return Ok(None);
        };
        Ok(controller.checkpoint.map(|checkpoint| {
            (
                stored.job.status,
                controller.cancellation_requested,
                checkpoint,
            )
        }))
    }

    /// The durable job ledger rendered as one JSON document, without
    /// initializing or reconciling it, for test assertions; it is not a
    /// persistence format.
    #[cfg(test)]
    pub(crate) fn ledger_snapshot_at_path(path: &Path) -> Result<Vec<u8>> {
        sql_store::ledger_snapshot(path)
    }

    /// Read non-terminal jobs across all daemon scopes without migrating or
    /// reconciling the ledger.
    pub fn active_jobs_at_path(path: &Path) -> Result<Vec<Job>> {
        Ok(sql_store::read_active_jobs_readonly(path)?
            .unwrap_or_default()
            .into_iter()
            .map(|stored| stored.job)
            .filter(|job| !job.status.is_terminal())
            .collect())
    }

    /// Count non-terminal jobs without opening or reconciling the durable store.
    ///
    /// Daemon status runs in a separate CLI process, so using [`Self::open`]
    /// here would reconcile live jobs as though the daemon had restarted.
    /// Only jobs and pending deliveries of `daemon_scope` count: another
    /// scope's work neither keeps this daemon alive nor blocks its stop.
    pub(crate) fn active_count_at_path(
        path: impl Into<PathBuf>,
        daemon_scope: Option<&DaemonScope>,
    ) -> Result<usize> {
        let path = path.into();
        let Some(active) = sql_store::read_active_jobs_readonly(&path)? else {
            return Ok(0);
        };
        let now = timestamp_ms();
        let pending_deliveries =
            sql_store::pending_step_delivery_count_readonly(&path, daemon_scope)?;
        Ok(active
            .into_iter()
            .filter(|stored| matches!(stored.job.status, JobStatus::Queued | JobStatus::Running))
            .filter(|stored| stored.daemon_scope.as_ref() == daemon_scope)
            // Status commands run outside the daemon and must not persist a
            // lifecycle transition, but an expired admission is no longer an
            // owner of daemon capacity. Startup/the daemon reconciler records
            // the terminal transition durably.
            .filter(|stored| {
                stored.job.operation != "runner.admission"
                    || stored
                        .admission_lease
                        .as_ref()
                        .is_none_or(|lease| lease.expires_at_ms > now)
            })
            .count()
            + pending_deliveries)
    }

    /// Report the durable owners that a daemon would retain after opening this
    /// store. Tombstone identities remain on disk and are deliberately excluded
    /// from resident owner counts.
    pub fn retained_owner_report_at_path(path: impl Into<PathBuf>) -> Result<Value> {
        let path = path.into();
        let Some(durable) = sql_store::read_durable_store_readonly(&path)? else {
            return Ok(serde_json::json!({
                "jobs": { "count": 0, "bytes": 0, "active_count": 0, "terminal_count": 0 },
                "live_submission_keys": { "count": 0, "bytes": 0 },
                "legacy_expired_submission_keys": { "count": 0, "bytes": 0 },
                "replay_tombstone_journal": { "count": 0, "bytes": 0, "resident": false },
            }));
        };
        let job_bytes = durable
            .jobs
            .iter()
            .map(|job| {
                serde_json::to_vec(job)
                    .map(|bytes| bytes.len())
                    .unwrap_or(0)
            })
            .sum::<usize>();
        let active_count = durable
            .jobs
            .iter()
            .filter(|job| !job.job.status.is_terminal())
            .count();
        let terminal_count = durable.jobs.len() - active_count;
        let live_submission_keys =
            durable.submission_keys.len() + durable.controller_submissions.len();
        let live_submission_bytes = serde_json::to_vec(&durable.submission_keys)
            .unwrap_or_default()
            .len()
            + serde_json::to_vec(&durable.controller_submissions)
                .unwrap_or_default()
                .len();
        let legacy_count =
            durable.expired_submission_keys.len() + durable.expired_controller_submissions.len();
        let legacy_bytes = serde_json::to_vec(&durable.expired_submission_keys)
            .unwrap_or_default()
            .len()
            + serde_json::to_vec(&durable.expired_controller_submissions)
                .unwrap_or_default()
                .len();
        let (journal_count, journal_bytes) = tombstone_store_report(&path)?;
        let controller_completions = controller_completion::pending_completion_report(&path)?;
        Ok(serde_json::json!({
            "jobs": { "count": durable.jobs.len(), "bytes": job_bytes, "active_count": active_count, "terminal_count": terminal_count },
            "live_submission_keys": { "count": live_submission_keys, "bytes": live_submission_bytes },
            "legacy_expired_submission_keys": { "count": legacy_count, "bytes": legacy_bytes },
            "replay_tombstone_journal": { "count": journal_count, "bytes": journal_bytes, "resident": false },
            "controller_completion_ledger": controller_completions,
        }))
    }

    #[cfg(test)]
    pub(crate) fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with_retention(
            path,
            DEFAULT_EVENT_RETENTION_LIMIT,
            DEFAULT_TERMINAL_JOB_RETENTION_LIMIT,
        )
    }

    #[cfg(test)]
    pub(crate) fn open_with_event_retention(
        path: impl Into<PathBuf>,
        event_retention_limit: usize,
    ) -> Result<Self> {
        Self::open_with_retention(
            path,
            event_retention_limit,
            DEFAULT_TERMINAL_JOB_RETENTION_LIMIT,
        )
    }

    #[cfg(test)]
    pub(crate) fn open_with_retention(
        path: impl Into<PathBuf>,
        event_retention_limit: usize,
        terminal_job_retention_limit: usize,
    ) -> Result<Self> {
        Self::open_with_retention_and_terminal_byte_limit(
            path,
            event_retention_limit,
            terminal_job_retention_limit,
            DEFAULT_TERMINAL_JOB_RETENTION_BYTES,
        )
    }

    #[cfg(test)]
    pub(crate) fn open_with_retention_and_terminal_byte_limit(
        path: impl Into<PathBuf>,
        event_retention_limit: usize,
        terminal_job_retention_limit: usize,
        terminal_job_retention_bytes: usize,
    ) -> Result<Self> {
        let path = path.into();
        let event_retention_limit = event_retention_limit.max(1);
        let terminal_job_retention_limit = terminal_job_retention_limit.max(1);
        let terminal_job_retention_bytes = terminal_job_retention_bytes.max(1);
        let store = Self {
            inner: Arc::new(Mutex::new(JobStoreInner::default())),
            next_event_sequence: Arc::new(AtomicU64::new(0)),
            persistence: Some(Arc::new(JobStorePersistence::new(
                path,
                event_retention_limit,
                terminal_job_retention_limit,
                terminal_job_retention_bytes,
            ))),
            daemon_lease_id: None,
            daemon_scope: None,
            live_local_child_workers: Arc::default(),
            queued_observers: Arc::default(),
            #[cfg(test)]
            terminal_write_failures: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            durable_write_failures: Arc::new(AtomicU64::new(0)),
            daemon_freshness_snapshot: Arc::default(),
            health_revision: Arc::default(),
        };

        let mut store = store;
        Arc::get_mut(store.persistence.as_mut().expect("persistent store"))
            .expect("unshared store")
            .terminal_job_collection_window_ms = 0;
        store.durable_transaction(|inner| {
            let mut durable = DurableJobStore {
                jobs: inner.jobs.values().cloned().collect(),
                submission_keys: inner.submission_keys.clone(),
                expired_submission_keys: inner.expired_submission_keys.clone(),
                controller_submissions: inner.controller_submissions.clone(),
                expired_controller_submissions: inner.expired_controller_submissions.clone(),
                compaction: inner.compaction.clone(),
            };
            let next_sequence = reconcile_stale_jobs(&mut durable, event_retention_limit);
            inner.jobs = durable
                .jobs
                .into_iter()
                .map(|stored| (stored.job.id, stored))
                .collect();
            inner.submission_keys = durable.submission_keys;
            inner.expired_submission_keys = durable.expired_submission_keys;
            inner.controller_submissions = durable.controller_submissions;
            inner.expired_controller_submissions = durable.expired_controller_submissions;
            inner.compaction = durable.compaction;
            store
                .next_event_sequence
                .fetch_max(next_sequence, Ordering::SeqCst);
            Ok(())
        })?;
        Ok(store)
    }

    /// Open durable jobs without treating active records as an implicit daemon
    /// restart. Daemon lifecycle recovery must select ownership explicitly.
    pub fn open_without_reconciliation(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with_collection_window(
            path,
            DEFAULT_EVENT_RETENTION_LIMIT,
            DEFAULT_TERMINAL_JOB_RETENTION_LIMIT,
            DEFAULT_TERMINAL_JOB_RETENTION_BYTES,
            86_400_000,
        )
    }

    #[cfg(test)]
    pub(crate) fn open_without_reconciliation_with_retention(
        path: impl Into<PathBuf>,
        event_retention_limit: usize,
        terminal_job_retention_limit: usize,
    ) -> Result<Self> {
        Self::open_without_reconciliation_with_retention_and_terminal_byte_limit(
            path,
            event_retention_limit,
            terminal_job_retention_limit,
            DEFAULT_TERMINAL_JOB_RETENTION_BYTES,
        )
    }

    #[cfg(test)]
    pub(crate) fn open_without_reconciliation_with_retention_and_terminal_byte_limit(
        path: impl Into<PathBuf>,
        event_retention_limit: usize,
        terminal_job_retention_limit: usize,
        terminal_job_retention_bytes: usize,
    ) -> Result<Self> {
        Self::open_with_collection_window(
            path,
            event_retention_limit,
            terminal_job_retention_limit,
            terminal_job_retention_bytes,
            0,
        )
    }

    fn open_with_collection_window(
        path: impl Into<PathBuf>,
        event_retention_limit: usize,
        terminal_job_retention_limit: usize,
        terminal_job_retention_bytes: usize,
        collection_window_ms: u64,
    ) -> Result<Self> {
        let path = path.into();
        let event_retention_limit = event_retention_limit.max(1);
        let terminal_job_retention_limit = terminal_job_retention_limit.max(1);
        let terminal_job_retention_bytes = terminal_job_retention_bytes.max(1);
        let store = Self {
            inner: Arc::new(Mutex::new(JobStoreInner::default())),
            next_event_sequence: Arc::new(AtomicU64::new(0)),
            persistence: Some(Arc::new(JobStorePersistence::new(
                path,
                event_retention_limit,
                terminal_job_retention_limit,
                terminal_job_retention_bytes,
            ))),
            daemon_lease_id: None,
            daemon_scope: None,
            live_local_child_workers: Arc::default(),
            queued_observers: Arc::default(),
            #[cfg(test)]
            terminal_write_failures: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            durable_write_failures: Arc::new(AtomicU64::new(0)),
            daemon_freshness_snapshot: Arc::default(),
            health_revision: Arc::default(),
        };
        let mut store = store;
        Arc::get_mut(store.persistence.as_mut().expect("persistent store"))
            .expect("unshared store")
            .terminal_job_collection_window_ms = collection_window_ms;
        // Load without the writer slot: readers (status, diagnose, action
        // admission) must not queue behind writers or commit, and a reader
        // inside another connection's write transaction must not deadlock
        // (#17381). Every mutation reloads under the transaction lock.
        let path = &store.persistence.as_ref().expect("persistent store").path;
        if let Some(connection) = sql_store::open_sql_store_readonly(path)? {
            let (durable, state) = sql_store::load_sql_store(&connection, path)?;
            let mut inner = store.inner.lock().expect("job store mutex poisoned");
            store.install_durable_snapshot(&mut inner, durable);
            store
                .persistence
                .as_ref()
                .expect("persistent store")
                .record_synced_state(state);
        }
        Ok(store)
    }

    pub(crate) fn with_daemon_lease(mut self, daemon_lease_id: String) -> Self {
        self.daemon_lease_id = Some(daemon_lease_id);
        self
    }

    /// The daemon lease this store acts for, when it acts for one.
    pub(crate) fn daemon_lease_id(&self) -> Option<&str> {
        self.daemon_lease_id.as_deref()
    }

    /// Act for one daemon scope: jobs this store creates are stamped with it,
    /// and its scoped sweeps see only jobs stamped with it.
    pub fn with_daemon_scope(mut self, daemon_scope: DaemonScope) -> Self {
        self.daemon_scope = Some(daemon_scope);
        self
    }

    /// Whether a stored job belongs to this store's daemon scope (#16104).
    /// Every daemon of one Unix user shares one ledger, so a daemon never
    /// expires, recovers, adopts, delivers, or waits on another scope's job.
    /// Startup adopts every non-terminal scope-less controller into this scope
    /// under the exclusive owner lock, regardless of lease identity. A store
    /// opened without a scope acts only for scope-less records.
    pub(super) fn owns(&self, stored: &StoredJob) -> bool {
        stored.daemon_scope == self.daemon_scope
    }

    /// Snapshot-less job creation convenience. Production code creates jobs via
    /// [`JobStore::run_background_with_source_snapshot`] →
    /// [`JobStore::create_with_source_snapshot`]; this shorthand is only used by
    /// the store's unit tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create(&self, operation: impl Into<String>) -> Job {
        self.create_with_source_snapshot(operation, None)
    }

    /// Create an already-running fixture in one durable write, without exposing
    /// a queued job to a live daemon's startup recovery.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_running(&self, operation: impl Into<String>) -> Job {
        self.durable_transaction(|inner| {
            let (job, _) = self.create_or_reuse_active_local_runner_job_inner(
                inner,
                LocalRunnerJobRequest {
                    operation: operation.into(),
                    source_snapshot: None,
                    metadata: None,
                    path_materialization_plan: None,
                    local_runner: None,
                    admission_idempotency_key: None,
                },
            )?;
            let stored = inner
                .jobs
                .get_mut(&job.id)
                .expect("newly-created job exists");
            let now = timestamp_ms();
            stored.job.status = JobStatus::Running;
            stored.job.updated_at_ms = now;
            stored.job.started_at_ms = Some(now);
            Self::append_event_already_locked(
                self,
                inner,
                job.id,
                JobEventKind::Status,
                Some("job started".to_string()),
                Some(serde_json::json!({ "status": JobStatus::Running })),
            )?;
            Ok(inner
                .jobs
                .get(&job.id)
                .expect("newly-created job exists")
                .job
                .clone())
        })
        .expect("running fixture job creation must persist")
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn create_with_source_snapshot(
        &self,
        operation: impl Into<String>,
        source_snapshot: Option<SourceSnapshot>,
    ) -> Job {
        self.create_with_source_snapshot_metadata_and_path_materialization_plan(
            operation,
            source_snapshot,
            None,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn create_with_source_snapshot_and_metadata(
        &self,
        operation: impl Into<String>,
        source_snapshot: Option<SourceSnapshot>,
        metadata: Option<Value>,
    ) -> Job {
        self.create_with_source_snapshot_metadata_and_path_materialization_plan(
            operation,
            source_snapshot,
            metadata,
            None,
        )
    }

    pub(crate) fn create_with_source_snapshot_metadata_and_path_materialization_plan(
        &self,
        operation: impl Into<String>,
        source_snapshot: Option<SourceSnapshot>,
        metadata: Option<Value>,
        path_materialization_plan: Option<PathMaterializationPlan>,
    ) -> Job {
        self.create_with_source_snapshot_metadata_path_materialization_and_local_runner(
            operation,
            source_snapshot,
            metadata,
            path_materialization_plan,
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn create_test_local_runner_job(&self, local_runner: Option<LocalRunnerJob>) -> Job {
        self.create_with_source_snapshot_metadata_path_materialization_and_local_runner(
            "runner.exec",
            None,
            None,
            None,
            local_runner,
        )
    }

    fn create_with_source_snapshot_metadata_path_materialization_and_local_runner(
        &self,
        operation: impl Into<String>,
        source_snapshot: Option<SourceSnapshot>,
        metadata: Option<Value>,
        path_materialization_plan: Option<PathMaterializationPlan>,
        local_runner: Option<LocalRunnerJob>,
    ) -> Job {
        self.create_or_reuse_active_local_runner_job(LocalRunnerJobRequest {
            operation: operation.into(),
            source_snapshot,
            metadata,
            path_materialization_plan,
            local_runner,
            admission_idempotency_key: None,
        })
        .0
    }

    /// Create or renew a caller-owned admission under one store lock. Replays
    /// renew the live reservation. A key an execution already consumed is
    /// refused; a reservation released or expired before any execution fenced
    /// nothing, so the same caller reserves afresh instead of being refused
    /// forever.
    pub(crate) fn create_or_renew_admission_at(
        &self,
        metadata: Value,
        idempotency_key: &str,
        now: u64,
        workspace_owner_lease: Option<crate::workspace_claim::WorkspaceOwnerLease>,
    ) -> Result<AdmissionReservation> {
        self.durable_transaction(|inner| {
            let keyed = |stored: &StoredJob| {
                stored.admission_idempotency_key.as_deref() == Some(idempotency_key)
            };
            if inner
                .jobs
                .values()
                .any(|stored| keyed(stored) && stored.job.operation != "runner.admission")
            {
                return Err(Error::validation_invalid_argument(
                    "idempotency_key",
                    "admission idempotency key was consumed by a runner execution",
                    Some(idempotency_key.to_string()),
                    None,
                ));
            }
            if let Some(stored) = inner
                .jobs
                .values_mut()
                .filter(|stored| keyed(stored) && !stored.job.status.is_terminal())
                .min_by_key(|stored| (stored.job.created_at_ms, stored.job.id))
            {
                if stored
                    .local_runner
                    .as_ref()
                    .and_then(|runner| runner.workspace_owner_lease.as_ref())
                    != workspace_owner_lease.as_ref()
                {
                    return Err(Error::validation_invalid_argument(
                        "workspace_owner_lease",
                        "admission idempotency key belongs to a differently leased reservation",
                        Some(idempotency_key.to_string()),
                        None,
                    ));
                }
                let lease = stored.admission_lease.as_mut().ok_or_else(|| {
                    Error::internal_unexpected("active admission reservation is missing its lease")
                })?;
                lease.expires_at_ms = now.saturating_add(ADMISSION_RESERVATION_LEASE_MS);
                lease.renewals = lease.renewals.saturating_add(1);
                stored.job.updated_at_ms = now;
                let reservation = AdmissionReservation {
                    job: stored.job.clone(),
                    token: lease.token.clone(),
                    expires_at_ms: lease.expires_at_ms,
                    created: false,
                };
                return Ok(reservation);
            }
            self.create_admission_inner(
                inner,
                metadata,
                Some(idempotency_key.to_string()),
                now,
                workspace_owner_lease,
            )
        })
    }

    pub(crate) fn create_admission_at(
        &self,
        metadata: Value,
        now: u64,
        workspace_owner_lease: Option<crate::workspace_claim::WorkspaceOwnerLease>,
    ) -> Result<AdmissionReservation> {
        self.durable_transaction(|inner| {
            self.create_admission_inner(inner, metadata, None, now, workspace_owner_lease)
        })
    }

    fn create_admission_inner(
        &self,
        inner: &mut JobStoreInner,
        metadata: Value,
        idempotency_key: Option<String>,
        now: u64,
        workspace_owner_lease: Option<crate::workspace_claim::WorkspaceOwnerLease>,
    ) -> Result<AdmissionReservation> {
        let (job, created) = self.create_or_reuse_active_local_runner_job_inner(
            inner,
            LocalRunnerJobRequest {
                operation: "runner.admission".to_string(),
                source_snapshot: None,
                metadata: Some(metadata),
                path_materialization_plan: None,
                local_runner: Some(LocalRunnerJob {
                    runner_id: "admission".to_string(),
                    command: Vec::new(),
                    cwd: None,
                    lifecycle: None,
                    workspace_owner_lease: workspace_owner_lease.clone(),
                }),
                admission_idempotency_key: idempotency_key.clone(),
            },
        )?;
        let stored = inner.jobs.get_mut(&job.id).expect("admission exists");
        if !created {
            let (token, expires_at_ms) = {
                let lease = stored.admission_lease.as_mut().ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "idempotency_key",
                        "admission idempotency key belongs to a reservation without a lease",
                        idempotency_key.clone(),
                        None,
                    )
                })?;
                lease.expires_at_ms = now.saturating_add(ADMISSION_RESERVATION_LEASE_MS);
                lease.renewals = lease.renewals.saturating_add(1);
                (lease.token.clone(), lease.expires_at_ms)
            };
            stored.job.updated_at_ms = now;
            let reservation = AdmissionReservation {
                job: stored.job.clone(),
                token,
                expires_at_ms,
                created: false,
            };
            return Ok(reservation);
        }
        let lease = AdmissionLease {
            token: Uuid::new_v4().to_string(),
            expires_at_ms: now.saturating_add(ADMISSION_RESERVATION_LEASE_MS),
            renewals: 0,
        };
        stored.admission_lease = Some(lease.clone());
        Ok(AdmissionReservation {
            job,
            token: lease.token,
            expires_at_ms: lease.expires_at_ms,
            created,
        })
    }

    /// Commit an admission renewal and its exact direct workspace authority in
    /// one durable-store transaction. The daemon renews the owner lease first;
    /// callers must retain the returned lease as the only valid cleanup token.
    pub(crate) fn renew_admission_with_workspace_owner_lease_at(
        &self,
        job_id: Uuid,
        token: &str,
        expected_owner_lease: Option<&crate::workspace_claim::WorkspaceOwnerLease>,
        renewed_owner_lease: Option<crate::workspace_claim::WorkspaceOwnerLease>,
        now: u64,
    ) -> Result<AdmissionReservation> {
        self.durable_transaction(|inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            let current_owner_lease = stored.local_runner.as_ref().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "job_id",
                    "job is not an admission reservation",
                    Some(job_id.to_string()),
                    None,
                )
            })?;
            if current_owner_lease.workspace_owner_lease.as_ref() != expected_owner_lease {
                return Err(Error::validation_invalid_argument(
                    "workspace_owner_lease",
                    "admission renewal lease does not match the durable reservation",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            let (reservation_token, expires_at_ms) = {
                let lease = Self::admission_lease_for_live_job(stored, token, now)?;
                lease.expires_at_ms = now.saturating_add(ADMISSION_RESERVATION_LEASE_MS);
                lease.renewals = lease.renewals.saturating_add(1);
                (lease.token.clone(), lease.expires_at_ms)
            };
            stored.job.updated_at_ms = now;
            stored
                .local_runner
                .as_mut()
                .expect("admission local runner was checked")
                .workspace_owner_lease = renewed_owner_lease;
            Ok(AdmissionReservation {
                job: stored.job.clone(),
                token: reservation_token,
                expires_at_ms,
                created: false,
            })
        })
    }

    /// Check the exact live admission capability and owner lease before an
    /// authority renewal. The replacement transaction below repeats this check
    /// as its CAS predicate because another request may win in the meantime.
    pub(crate) fn authorize_admission_renewal_with_workspace_owner_lease_at(
        &self,
        job_id: Uuid,
        token: &str,
        expected_owner_lease: Option<&crate::workspace_claim::WorkspaceOwnerLease>,
        now: u64,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("job store mutex poisoned");
        let stored = inner
            .jobs
            .get_mut(&job_id)
            .ok_or_else(|| job_not_found(job_id))?;
        let current_owner_lease = stored.local_runner.as_ref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "job_id",
                "job is not an admission reservation",
                Some(job_id.to_string()),
                None,
            )
        })?;
        if current_owner_lease.workspace_owner_lease.as_ref() != expected_owner_lease {
            return Err(Error::validation_invalid_argument(
                "workspace_owner_lease",
                "admission renewal lease does not match the durable reservation",
                Some(job_id.to_string()),
                None,
            ));
        }
        Self::admission_lease_for_live_job(stored, token, now)?;
        Ok(())
    }

    /// Fail closed when authority renewal succeeded but its replacement lease
    /// could not be durably recorded. The expected lease keeps a concurrent
    /// successful renewal from being overwritten or terminalized.
    pub(crate) fn fail_admission_renewal_after_owner_replacement_failure(
        &self,
        job_id: Uuid,
        token: &str,
        expected_owner_lease: Option<&crate::workspace_claim::WorkspaceOwnerLease>,
        error: &Error,
        now: u64,
    ) -> Result<()> {
        self.durable_transaction(|inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            let current_owner_lease = stored.local_runner.as_ref().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "job_id",
                    "job is not an admission reservation",
                    Some(job_id.to_string()),
                    None,
                )
            })?;
            if current_owner_lease.workspace_owner_lease.as_ref() != expected_owner_lease {
                return Err(Error::validation_invalid_argument(
                    "workspace_owner_lease",
                    "admission renewal lease no longer matches the durable reservation",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            Self::admission_lease_for_live_job(stored, token, now)?;
            stored
                .local_runner
                .as_mut()
                .expect("admission local runner was checked")
                .workspace_owner_lease = None;
            Self::append_event_already_locked(
                self,
                inner,
                job_id,
                JobEventKind::Error,
                Some("workspace owner lease renewal could not be persisted".to_string()),
                Some(serde_json::json!({
                    "schema": "homeboy/workspace-owner-lease-renewal-failure/v1",
                    "error_code": error.code.as_str(),
                    "error": error.to_string(),
                })),
            )?;
            let stored = inner.jobs.get_mut(&job_id).expect("admission job exists");
            stored.job.status = JobStatus::Failed;
            stored.job.updated_at_ms = now;
            stored.job.finished_at_ms = Some(now);
            stored.job.stale_reason =
                Some("workspace owner lease renewal could not be persisted".to_string());
            Ok(())
        })
    }

    pub(crate) fn release_admission_at(&self, job_id: Uuid, token: &str, now: u64) -> Result<Job> {
        self.durable_transaction(|inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            let lease = stored.admission_lease.as_ref().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "job_id",
                    "job is not an admission reservation",
                    Some(job_id.to_string()),
                    None,
                )
            })?;
            if lease.token != token {
                return Err(Error::validation_invalid_argument(
                    "admission_token",
                    "admission reservation token does not match",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            if !stored.job.status.is_terminal() {
                stored.job.status = JobStatus::Cancelled;
                stored.job.updated_at_ms = now;
                stored.job.finished_at_ms = Some(now);
                stored.job.stale_reason = Some("admission reservation released".to_string());
            }
            let job = stored.job.clone();
            Ok(job)
        })
    }

    pub(crate) fn admission_workspace_owner_lease(
        &self,
        job_id: Uuid,
    ) -> Result<Option<crate::workspace_claim::WorkspaceOwnerLease>> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let stored = inner
            .jobs
            .get(&job_id)
            .ok_or_else(|| job_not_found(job_id))?;
        if stored.job.operation != "runner.admission" {
            return Err(Error::validation_invalid_argument(
                "job_id",
                "job is not an admission reservation",
                Some(job_id.to_string()),
                None,
            ));
        }
        Ok(stored
            .local_runner
            .as_ref()
            .and_then(|runner| runner.workspace_owner_lease.clone()))
    }

    /// Fail this scope's expired admissions; another scope's admissions are
    /// its own daemon's handoff window.
    pub(crate) fn reconcile_expired_admissions_at(&self, now: u64) -> Result<Vec<Uuid>> {
        self.durable_transaction(|inner| {
            let expired = inner
                .jobs
                .values_mut()
                .filter(|stored| self.owns(stored))
                .filter_map(|stored| {
                    let lease = stored.admission_lease.as_ref()?;
                    if !stored.job.status.is_terminal() && lease.expires_at_ms <= now {
                        stored.job.status = JobStatus::Failed;
                        stored.job.updated_at_ms = now;
                        stored.job.finished_at_ms = Some(now);
                        stored.job.stale_reason =
                            Some("admission reservation lease expired".to_string());
                        Some(stored.job.id)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            Ok(expired)
        })
    }

    pub(crate) fn reconcile_expired_admissions(&self) -> Result<Vec<Uuid>> {
        self.reconcile_expired_admissions_at(timestamp_ms())
    }

    /// Insert a new queued local-runner job, or reuse the existing non-terminal
    /// job for the same controller-minted `durable_run_id`.
    ///
    /// The dedup lookup and the insert happen under one lock, so two
    /// near-simultaneous first submissions of the same durable run id cannot
    /// both create a job — the enqueue-time race the daemon's transport-layer
    /// idempotency check cannot close. Returns `(job, created)`; `created` is
    /// `false` when an existing active job was reused, letting the caller skip
    /// spawning a duplicate worker for it.
    pub(super) fn create_or_reuse_active_local_runner_job(
        &self,
        request: LocalRunnerJobRequest,
    ) -> (Job, bool) {
        self.durable_transaction(|inner| {
            self.create_or_reuse_active_local_runner_job_inner(inner, request)
        })
        .expect("local runner job creation must persist")
    }

    fn create_or_reuse_active_local_runner_job_inner(
        &self,
        inner: &mut JobStoreInner,
        request: LocalRunnerJobRequest,
    ) -> Result<(Job, bool)> {
        let now = timestamp_ms();
        let LocalRunnerJobRequest {
            operation,
            source_snapshot,
            metadata,
            path_materialization_plan,
            local_runner,
            admission_idempotency_key,
        } = request;
        let runner_job_projection = metadata
            .as_ref()
            .and_then(|metadata| metadata.get("runner_job_projection"))
            .cloned()
            .and_then(|projection| serde_json::from_value::<RunnerJobProjection>(projection).ok());
        let durable_run_id = local_runner
            .as_ref()
            .and_then(|local| local.lifecycle.as_ref())
            .and_then(|lifecycle| lifecycle.durable_run_id.clone())
            .filter(|run_id| !run_id.trim().is_empty());
        let job = Job {
            id: Uuid::new_v4(),
            operation: operation.clone(),
            status: JobStatus::Queued,
            created_at_ms: now,
            updated_at_ms: now,
            started_at_ms: None,
            finished_at_ms: None,
            event_count: 0,
            source_snapshot,
            path_materialization_plan,
            stale_reason: None,
            daemon_lease_id: self.daemon_lease_id.clone(),
            target_runner_id: None,
            target_project_id: None,
            claim_id: None,
            claimed_by_runner_id: None,
            claimed_at_ms: None,
            claim_expires_at_ms: None,
            artifacts: Vec::new(),
            runner_job_projection,
        };

        if let Some(idempotency_key) = admission_idempotency_key.as_deref() {
            if let Some(existing) = inner
                .jobs
                .values()
                .filter(|stored| {
                    matches!(stored.job.status, JobStatus::Queued | JobStatus::Running)
                })
                .filter(|stored| {
                    (local_runner.is_none() || stored.job.operation != "runner.admission")
                        && stored.admission_idempotency_key.as_deref() == Some(idempotency_key)
                })
                .min_by_key(|stored| (stored.job.created_at_ms, stored.job.id))
                .map(|stored| stored.job.clone())
            {
                return Ok((existing, false));
            }
        } else if let Some(durable_run_id) = durable_run_id.as_deref() {
            if let Some(existing) = inner
                .jobs
                .values()
                .filter(|stored| {
                    matches!(stored.job.status, JobStatus::Queued | JobStatus::Running)
                })
                .filter(|stored| {
                    stored_job_durable_run_id(stored).as_deref() == Some(durable_run_id)
                })
                .min_by_key(|stored| (stored.job.created_at_ms, stored.job.id))
                .map(|stored| stored.job.clone())
            {
                return Ok((existing, false));
            }
        }
        // Admissions carry LocalRunnerJob solely to persist direct workspace
        // authority. Only a real runner execution consumes an admission.
        let consumes_admission = local_runner.is_some() && operation != "runner.admission";
        let pending_execution_envelope = metadata
            .as_ref()
            .and_then(|value| value.get("pending_execution_envelope"))
            .and_then(|value| serde_json::from_value(value.clone()).ok());
        inner.jobs.insert(
            job.id,
            StoredJob {
                attached_exec_heartbeat_ms: None,
                // The worker's first admission probe records any wait.
                pending_admission_reason: None,
                pending_execution_envelope,
                job: job.clone(),
                events: Vec::new(),
                admission_idempotency_key: admission_idempotency_key.clone(),
                controller_job: None,
                admission_lease: None,
                remote_runner: None,
                local_runner,
                local_child: None,
                daemon_scope: self.daemon_scope.clone(),
            },
        );
        if let (Some(idempotency_key), true) =
            (admission_idempotency_key.as_deref(), consumes_admission)
        {
            for stored in inner.jobs.values_mut() {
                if stored.job.operation == "runner.admission"
                    && matches!(stored.job.status, JobStatus::Queued | JobStatus::Running)
                    && stored.admission_idempotency_key.as_deref() == Some(idempotency_key)
                {
                    stored.job.status = JobStatus::Cancelled;
                    stored.job.updated_at_ms = now;
                    stored.job.finished_at_ms = Some(now);
                    stored.job.stale_reason =
                        Some("admission reservation consumed by runner execution".to_string());
                }
            }
        }
        let data = metadata.unwrap_or_else(|| serde_json::json!({ "status": JobStatus::Queued }));
        Self::append_event_already_locked(
            self,
            inner,
            job.id,
            JobEventKind::Status,
            Some("job queued".to_string()),
            Some(data),
        )?;
        Ok((
            inner
                .jobs
                .get(&job.id)
                .expect("newly-created job exists")
                .job
                .clone(),
            true,
        ))
    }

    fn admission_lease_for_live_job<'a>(
        stored: &'a mut StoredJob,
        token: &str,
        now: u64,
    ) -> Result<&'a mut AdmissionLease> {
        let lease = stored.admission_lease.as_mut().ok_or_else(|| {
            Error::validation_invalid_argument(
                "job_id",
                "job is not an admission reservation",
                Some(stored.job.id.to_string()),
                None,
            )
        })?;
        if lease.token != token {
            return Err(Error::validation_invalid_argument(
                "admission_token",
                "admission reservation token does not match",
                Some(stored.job.id.to_string()),
                None,
            ));
        }
        if stored.job.status.is_terminal() || lease.expires_at_ms <= now {
            return Err(Error::validation_invalid_argument(
                "job_id",
                "admission reservation is terminal or expired",
                Some(stored.job.id.to_string()),
                None,
            ));
        }
        Ok(lease)
    }

    /// Number of jobs retained in the process-local live mirror.
    pub fn mirrored_job_count(&self) -> usize {
        self.inner
            .lock()
            .expect("job store mutex poisoned")
            .jobs
            .len()
    }

    /// One job from the live mirror, or its terminal row from SQL. Events are
    /// read from SQL only when `with_events` asks for them; mirror entries are
    /// borrowed, never cloned.
    pub(super) fn read_stored_job<'a>(
        &self,
        inner: &'a JobStoreInner,
        job_id: Uuid,
        with_events: bool,
    ) -> Result<std::borrow::Cow<'a, StoredJob>> {
        self.find_stored_job(inner, job_id, with_events)?
            .ok_or_else(|| job_not_found(job_id))
    }

    /// Unlike a scoped mirror miss, `None` proves absence from the shared ledger.
    pub(super) fn find_stored_job<'a>(
        &self,
        inner: &'a JobStoreInner,
        job_id: Uuid,
        with_events: bool,
    ) -> Result<Option<std::borrow::Cow<'a, StoredJob>>> {
        if let Some(stored) = inner.jobs.get(&job_id) {
            return Ok(Some(std::borrow::Cow::Borrowed(stored)));
        }
        if let Some(persistence) = &self.persistence {
            if let Some(stored) = sql_store::read_job_readonly(
                persistence
                    .connection()?
                    .as_ref()
                    .expect("initialized store connection"),
                &persistence.path,
                job_id,
                with_events,
            )? {
                return Ok(Some(std::borrow::Cow::Owned(stored)));
            }
        }
        Ok(None)
    }

    /// The live mirror plus the terminal history `filter` selects, read as job
    /// rows without events. Live entries win over their SQL rows.
    fn jobs_with_history(
        &self,
        inner: &JobStoreInner,
        filter: sql_store::TerminalJobs<'_>,
    ) -> Result<HashMap<Uuid, StoredJob>> {
        let mut jobs = HashMap::new();
        if let Some(persistence) = &self.persistence {
            jobs.extend(
                sql_store::read_terminal_jobs_readonly(
                    persistence
                        .connection()?
                        .as_ref()
                        .expect("initialized store connection"),
                    &persistence.path,
                    filter,
                )?
                .into_iter()
                .map(|stored| (stored.job.id, stored)),
            );
        }
        jobs.extend(inner.jobs.iter().map(|(id, stored)| (*id, stored.clone())));
        Ok(jobs)
    }

    pub fn get(&self, job_id: Uuid) -> Result<Job> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        Ok(self.read_stored_job(&inner, job_id, false)?.job.clone())
    }

    pub fn terminal_controller_job(&self, job_id: Uuid) -> Result<Option<Job>> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        if let Ok(stored) = self.read_stored_job(&inner, job_id, false) {
            if stored.controller_job.is_some() && stored.job.status.is_terminal() {
                super::persistence::validate_terminal_controller_identity(&stored.job, job_id)?;
                return Ok(Some(stored.job.clone()));
            }
            return Ok(None);
        }
        for submission in inner
            .controller_submissions
            .values()
            .chain(inner.expired_controller_submissions.values())
        {
            if submission.job_id == job_id {
                if let Some(job) = &submission.terminal_job {
                    super::persistence::validate_terminal_controller_identity(job, job_id)?;
                    return Ok(Some(job.clone()));
                }
            }
        }
        drop(inner);
        match &self.persistence {
            Some(persistence) => {
                super::persistence::lookup_terminal_controller_job(&persistence.path, job_id)
            }
            None => Ok(None),
        }
    }

    pub(crate) fn handle(&self, job_id: Uuid) -> JobHandle {
        JobHandle {
            store: self.clone(),
            job_id,
        }
    }

    pub fn list(&self) -> Vec<Job> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let mut jobs: Vec<Job> = self
            .jobs_with_history(&inner, sql_store::TerminalJobs::All)
            .unwrap_or_else(|_| inner.jobs.clone())
            .into_values()
            .map(|stored| stored.job)
            .collect();
        jobs.sort_by_key(|job| (job.created_at_ms, job.id));
        jobs
    }

    /// Return a safe, non-reconciling projection for daemon-job inspection.
    pub fn inspection(&self, job_id: Uuid) -> Result<super::DaemonJobInspection> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let stored = self.read_stored_job(&inner, job_id, false)?;
        let linked_durable_run_id = stored
            .controller_job
            .as_ref()
            .and_then(|controller| controller.linked_durable_run_id.clone())
            .or_else(|| {
                stored.events.iter().find_map(|event| {
                    event.data.as_ref().and_then(|data| {
                        ["durable_run_id", "run_id", "agent_task_run_id"]
                            .iter()
                            .find_map(|key| data.get(*key)?.as_str().map(str::to_string))
                    })
                })
            });
        let child_identity = stored
            .local_child
            .as_ref()
            .and_then(|child| child.process.as_ref())
            .map(|process| super::DaemonJobChildIdentity {
                pid: process.pid,
                process_group_id: process.process_group_id,
            });
        let terminal_disposition = stored.job.status.is_terminal().then(|| {
            stored
                .job
                .stale_reason
                .clone()
                .unwrap_or_else(|| stored.job.status.as_str().to_string())
        });
        let checkpoint = stored
            .controller_job
            .as_ref()
            .and_then(|controller| controller.checkpoint.clone());
        Ok(super::DaemonJobInspection {
            job: stored.job.clone(),
            linked_durable_run_id,
            child_identity,
            terminal_disposition,
            checkpoint,
        })
    }

    pub fn events(&self, job_id: Uuid) -> Result<Vec<JobEvent>> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        Ok(self.read_stored_job(&inner, job_id, true)?.events.clone())
    }

    pub fn start(&self, job_id: Uuid) -> Result<Job> {
        self.transition(job_id, JobStatus::Running, "job started")
    }

    pub(crate) fn complete(&self, job_id: Uuid, result: Option<Value>) -> Result<Job> {
        self.ensure_transition(job_id, JobStatus::Succeeded)?;
        if let Some(data) = result {
            self.append_event(job_id, JobEventKind::Result, None, Some(data))?;
        }
        self.transition(job_id, JobStatus::Succeeded, "job succeeded")
    }

    pub(crate) fn fail(&self, job_id: Uuid, error: impl Into<String>) -> Result<Job> {
        self.fail_with_data(job_id, error, None)
    }

    pub(crate) fn fail_with_data(
        &self,
        job_id: Uuid,
        error: impl Into<String>,
        data: Option<Value>,
    ) -> Result<Job> {
        self.ensure_transition(job_id, JobStatus::Failed)?;
        let error = error.into();
        self.append_event(job_id, JobEventKind::Error, Some(error.clone()), data)?;
        self.transition(job_id, JobStatus::Failed, error)
    }

    pub fn cancel(&self, job_id: Uuid, reason: impl Into<String>) -> Result<Job> {
        if self.controller_job_state(job_id).is_ok() {
            return Err(Error::validation_invalid_argument(
                "job_id",
                "controller jobs must be cancelled through POST /controller/jobs/{id}/cancel so the controller driver can stop owned work",
                Some(job_id.to_string()),
                Some(vec![format!("POST /controller/jobs/{job_id}/cancel")]),
            ));
        }
        let child = self.local_child_process(job_id)?;
        let job = self.transition(job_id, JobStatus::Cancelled, reason.into())?;
        reap_cancelled_local_child(child.as_ref())?;
        Ok(job)
    }

    #[cfg(test)]
    pub(crate) fn fail_next_durable_writes(&self, count: u64) {
        self.durable_write_failures.store(count, Ordering::SeqCst);
    }

    /// Whether another thread holds the in-memory store lock, as a durable
    /// write does while it waits for the SQLite writer.
    #[cfg(test)]
    pub(crate) fn state_lock_held(&self) -> bool {
        self.inner.try_lock().is_err()
    }

    pub(crate) fn controller_job_state(&self, job_id: Uuid) -> Result<ControllerJobState> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        self.read_stored_job(&inner, job_id, false)?
            .controller_job
            .clone()
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "job_id",
                    "job is not a controller job",
                    Some(job_id.to_string()),
                    None,
                )
            })
    }

    pub(crate) fn request_controller_cancellation(
        &self,
        job_id: Uuid,
        reason: String,
    ) -> Result<Job> {
        self.durable_job_transaction(job_id, |inner| {
            self.request_controller_cancellation_locked(inner, job_id, reason, false)
        })
    }

    fn request_controller_cancellation_locked(
        &self,
        inner: &mut JobStoreInner,
        job_id: Uuid,
        reason: String,
        workflow_timeout: bool,
    ) -> Result<Job> {
        {
            let ownership = inner
                .jobs
                .get(&job_id)
                .map(|stored| stored_job_execution_liveness(stored, &local_child_liveness))
                .ok_or_else(|| job_not_found(job_id))?;
            let no_external_work = (ownership.driver_owned
                && ownership.pid.is_none()
                && matches!(ownership.state, Some(LocalChildLiveness::Dead)))
                || (!ownership.driver_owned && ownership.state.is_none());
            // `ControllerJobExecutionOwner::None` reports `Dead` with no pid: it
            // means in-process work with no external launcher, not a dead worker.
            // Only a recorded owner process proven gone permits inline settlement.
            let proven_dead = ownership.driver_owned
                && ownership.pid.is_some()
                && matches!(
                    ownership.state,
                    Some(LocalChildLiveness::Dead | LocalChildLiveness::IdentityMismatch)
                );
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            let controller = stored.controller_job.as_mut().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "job_id",
                    "job is not a controller job",
                    Some(job_id.to_string()),
                    None,
                )
            })?;
            if stored.job.status == JobStatus::Cancelled
                || (controller.cancellation_requested && !proven_dead)
            {
                return Ok(stored.job.clone());
            }
            if self.controller_completion_pending(job_id)? {
                return Err(Error::validation_invalid_argument(
                    "job_id", "controller execution already completed; its terminal projection is pending persistence",
                    Some(job_id.to_string()), None,
                ));
            }
            // A settled job owns no work left to stop: its terminal projection
            // is the answer, so the caller can settle whatever it owns.
            if stored.job.status.is_terminal() {
                return Ok(stored.job.clone());
            }
            // Persist the intent before releasing this lock. Dispatchers only observe
            // cancellation through this durable state, never through a transient flag.
            if !controller.cancellation_requested {
                controller.workflow_timeout = workflow_timeout;
                controller.cancellation_reason = Some(reason.clone());
            }
            controller.cancellation_requested = true;
            let claimless = stored.job.status == JobStatus::Queued
                && controller.execution_claim_id.is_none()
                && controller.checkpoint.is_none()
                && no_external_work;
            let settle_inline = claimless || proven_dead;
            let now = timestamp_ms();
            stored.job.updated_at_ms = now;
            if settle_inline {
                // Only proven absence permits inline cancellation. An admitted
                // external launcher is owned even before a worker/checkpoint exists.
                stored.job.status = JobStatus::Cancelled;
                stored.job.finished_at_ms = Some(now);
            }
            if settle_inline {
                // No worker remains to advance its cancellation checkpoint. Fence
                // the parent first, then request cancellation of every owned child.
                let children: Vec<_> = inner
                    .jobs
                    .iter()
                    .filter_map(|(id, child)| {
                        (!child.job.status.is_terminal()
                            && child
                                .controller_job
                                .as_ref()
                                .and_then(|state| state.parent_job_id)
                                == Some(job_id))
                        .then_some(*id)
                    })
                    .collect();
                for child in children {
                    self.request_controller_cancellation_locked(
                        inner,
                        child,
                        reason.clone(),
                        false,
                    )?;
                }
                Self::append_event_already_locked(
                    self,
                    inner,
                    job_id,
                    JobEventKind::Status,
                    Some(reason),
                    Some(serde_json::json!({ "status": JobStatus::Cancelled })),
                )?;
            } else {
                Self::append_event_already_locked(
                    self,
                    inner,
                    job_id,
                    JobEventKind::Progress,
                    Some("controller job cancellation requested".to_string()),
                    Some(
                        serde_json::json!({ "phase": "cancellation_requested", "reason": reason }),
                    ),
                )?;
            }
            Ok(inner
                .jobs
                .get(&job_id)
                .expect("controller job exists")
                .job
                .clone())
        }
    }

    /// Commit one workflow decision atomically: the parent's new checkpoint,
    /// every child it submits (job rows plus submission keys), and every
    /// child it cancels. A parent whose cancellation is already durable admits
    /// nothing more, so a cancellation cascade cannot miss a late child.
    pub(crate) fn commit_controller_advance(
        &self,
        job_id: Uuid,
        checkpoint: Value,
        admissions: Vec<(String, String, ControllerJobState)>,
        cancellations: Vec<(String, String, bool)>,
    ) -> Result<Vec<Uuid>> {
        self.durable_transaction(|inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            let controller = stored.controller_job.as_mut().ok_or_else(|| {
                Error::internal_unexpected("controller worker lost its typed state")
            })?;
            if stored.job.status.is_terminal() || controller.cancellation_requested {
                return Err(Error::validation_invalid_argument(
                    "job_id",
                    "controller job is cancelled or terminal; it admits no more work",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            controller.checkpoint = Some(checkpoint);
            let mut admitted = Vec::new();
            for (operation, key, mut state) in admissions {
                state.parent_job_id = Some(job_id);
                admitted.push(
                    match self.admit_controller_job_locked(inner, operation, key, state)? {
                        ControllerJobSubmissionOutcome::Submitted(id) => id,
                        ControllerJobSubmissionOutcome::Existing(job) => job.id,
                    },
                );
            }
            for (key, reason, timed_out) in cancellations {
                let Some(child) = inner
                    .controller_submissions
                    .get(&key)
                    .map(|submission| submission.job_id)
                else {
                    continue;
                };
                let active = inner
                    .jobs
                    .get(&child)
                    .is_some_and(|stored| !stored.job.status.is_terminal());
                if active {
                    self.request_controller_cancellation_locked(inner, child, reason, timed_out)?;
                }
            }
            Ok(admitted)
        })
    }

    /// The job admitted under a controller submission key. A job compacted
    /// out of the store is answered from its durable replay tombstone, so a
    /// parent awaiting it still observes its terminal status.
    pub(crate) fn controller_job_for_key(&self, idempotency_key: &str) -> Option<Job> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        if let Some(submission) = inner.controller_submissions.get(idempotency_key) {
            if let Ok(stored) = self.read_stored_job(&inner, submission.job_id, false) {
                return Some(stored.job.clone());
            }
            return submission.terminal_job.clone();
        }
        if let Some(submission) = inner.expired_controller_submissions.get(idempotency_key) {
            return submission.terminal_job.clone();
        }
        drop(inner);
        let persistence = self.persistence.as_ref()?;
        lookup_tombstone(
            &persistence.path,
            ReplayTombstoneKind::Controller,
            idempotency_key,
        )
        .ok()
        .flatten()
        .and_then(|tombstone| tombstone.terminal_job)
    }

    /// Snapshot the requested step jobs once, including terminal event history.
    /// Missing/compacted records retain their replay status where available.
    pub(crate) fn controller_job_timings(&self, keys: &[String]) -> HashMap<String, Value> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let submissions = keys
            .iter()
            .filter_map(|key| {
                inner
                    .controller_submissions
                    .get(key)
                    .or_else(|| inner.expired_controller_submissions.get(key))
                    .map(|submission| (key, submission))
            })
            .collect::<Vec<_>>();
        let ids = submissions
            .iter()
            .map(|(_, submission)| submission.job_id)
            .collect::<Vec<_>>();
        let mut records = HashMap::new();
        if let Some(persistence) = &self.persistence {
            if let Ok(guard) = persistence.connection() {
                if let Some(connection) = guard.as_ref() {
                    for stored in sql_store::read_jobs_with_events_readonly(
                        connection,
                        &persistence.path,
                        &ids,
                    )
                    .unwrap_or_default()
                    {
                        records.insert(stored.job.id, stored);
                    }
                }
            }
        }
        for id in &ids {
            if let Some(stored) = inner.jobs.get(id) {
                records.insert(*id, stored.clone());
            }
        }
        submissions
            .into_iter()
            .filter_map(|(key, submission)| {
                let stored = records.get(&submission.job_id);
                let job = stored
                    .map(|stored| &stored.job)
                    .or(submission.terminal_job.as_ref())?;
                let mut value = serde_json::json!({"job_id": job.id, "status": job.status});
                if let Some(error) = stored
                    .and_then(|stored| stored.controller_job.as_ref())
                    .and_then(|controller| controller.workflow_timeout_error(job.status))
                {
                    value["timeout_error"] = serde_json::json!(error);
                }
                let events = stored.map_or(&[][..], |stored| stored.events.as_slice());
                // Controller admission is not child execution: only the step's
                // running progress event proves that the command actually started.
                if let Some(started) = events
                    .iter()
                    .find(|event| {
                        event
                            .data
                            .as_ref()
                            .is_some_and(|data| data["phase"] == "running")
                    })
                    .map(|event| event.timestamp_ms)
                {
                    let timestamp = |ms: u64| {
                        chrono::DateTime::from_timestamp_millis(ms as i64)
                            .map(|time| time.to_rfc3339())
                    };
                    value["queued_at"] = serde_json::json!(timestamp(job.created_at_ms));
                    value["started_at"] = serde_json::json!(timestamp(started));
                    value["queued_ms"] =
                        serde_json::json!(started.saturating_sub(job.created_at_ms));
                    if let Some(finished) = job.finished_at_ms {
                        value["finished_at"] = serde_json::json!(timestamp(finished));
                        value["elapsed_ms"] = serde_json::json!(finished.saturating_sub(started));
                    }
                }
                Some((key.clone(), value))
            })
            .collect()
    }

    /// When the step job for an exact key spawned its child: the first
    /// progress event that reports the supervised child running.
    pub(crate) fn step_spawned_at_ms(&self, key: &str) -> Option<u64> {
        self.step_job_spawned_at_ms(self.controller_job_for_key(key)?.id)
    }

    pub(crate) fn step_job_spawned_at_ms(&self, job_id: Uuid) -> Option<u64> {
        self.events(job_id)
            .ok()?
            .into_iter()
            .find(|event| {
                event
                    .data
                    .as_ref()
                    .is_some_and(|data| data["phase"] == "running")
            })
            .map(|event| event.timestamp_ms)
    }

    /// Read the latest live runner-eligibility wait for an exact step key.
    pub fn step_runner_wait(&self, key: &str) -> Result<Option<Value>> {
        let Some(job) = self
            .controller_job_for_key(key)
            .filter(|job| !job.status.is_terminal())
        else {
            return Ok(None);
        };
        let events = self.events(job.id)?;
        let latest = events
            .iter()
            .rev()
            .filter_map(|event| event.data.as_ref().map(|data| (event, data)))
            .find(|(_, data)| data.get("phase").is_some());
        let Some((event, data)) = latest.filter(|(_, data)| {
            data["phase"] == "waiting"
                && data["runner_eligible"].is_string()
                && data["reason"].is_string()
        }) else {
            return Ok(None);
        };
        let mut wait = data.clone();
        if !wait["next_attempt_at"].is_string() {
            let inner = self.inner.lock().expect("job store mutex poisoned");
            if let Some(controller) = inner
                .jobs
                .get(&job.id)
                .and_then(|stored| stored.controller_job.as_ref())
            {
                wait["next_attempt_at"] = controller.request["wait"]["not_before"].clone();
            }
        }
        if !wait["waiting_since"].is_string() {
            wait["waiting_since"] = serde_json::json!(chrono::DateTime::from_timestamp_millis(
                event.timestamp_ms as i64
            )
            .map(|time| time.to_rfc3339()));
        }
        wait["job_id"] = serde_json::json!(job.id);
        Ok(Some(wait))
    }

    /// Explicit resume uses the live daemon probe and publishes its verdict.
    /// The supervisor remains the sole authority allowed to spawn the child.
    pub fn recheck_step_runner_wait(&self, key: &str) -> Result<Option<Value>> {
        let Some(mut wait) = self.step_runner_wait(key)? else {
            return Ok(None);
        };
        let runner = wait["runner_eligible"].as_str().expect("validated runner");
        let reason = crate::daemon::step_job::runner_wait_reason(runner);
        wait["builds"] = crate::daemon::step_job::step_runner_wait_context(runner);
        wait["reason"] = serde_json::json!(reason);
        wait["phase"] = serde_json::json!(if reason.is_some() {
            "waiting"
        } else {
            "eligible"
        });
        if let Some(job) = self.controller_job_for_key(key) {
            self.handle(job.id).progress(wait.clone())?;
        }
        Ok(Some(wait))
    }

    /// Nonterminal controller jobs a parent submitted.
    pub(crate) fn active_controller_children(&self, parent_job_id: Uuid) -> Vec<Uuid> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let mut children = inner
            .jobs
            .values()
            .filter(|stored| !stored.job.status.is_terminal())
            .filter(|stored| {
                stored
                    .controller_job
                    .as_ref()
                    .and_then(|controller| controller.parent_job_id)
                    == Some(parent_job_id)
            })
            .map(|stored| stored.job.id)
            .collect::<Vec<_>>();
        children.sort();
        children
    }

    /// Controller jobs of one type, oldest first, with their private typed
    /// state. A listing passes the bulky JSON paths it does not read as
    /// `omit` (SQLite syntax, e.g. `$.controller_job.checkpoint.steps`):
    /// SQLite drops them from terminal history before it is parsed, so a list
    /// costs its summary, not every retained body. Live jobs are whole.
    pub(crate) fn controller_jobs_of_type(
        &self,
        job_type: &str,
        omit: &[&str],
    ) -> Vec<(Job, ControllerJobState)> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let mut entries = HashMap::new();
        if let Some(persistence) = &self.persistence {
            let terminal = persistence.connection().and_then(|connection| {
                sql_store::read_terminal_jobs_readonly(
                    connection.as_ref().expect("initialized store connection"),
                    &persistence.path,
                    sql_store::TerminalJobs::ControllerType { job_type, omit },
                )
            });
            for stored in terminal.unwrap_or_default() {
                if let Some(controller) = stored.controller_job {
                    entries.insert(stored.job.id, (stored.job, controller));
                }
            }
        }
        for stored in inner.jobs.values() {
            if let Some(controller) = stored
                .controller_job
                .as_ref()
                .filter(|controller| controller.job_type == job_type)
            {
                entries.insert(stored.job.id, (stored.job.clone(), controller.clone()));
            }
        }
        let mut jobs = entries.into_values().collect::<Vec<_>>();
        jobs.sort_by_key(|(job, _)| job.created_at_ms);
        jobs
    }

    /// Controller jobs of one type whose request has `field == value`, oldest
    /// first. Terminal history is filtered in SQL, so a lookup such as a
    /// workflow's children never parses unrelated history.
    pub(crate) fn controller_jobs_with_request(
        &self,
        job_type: &str,
        field: &str,
        value: &str,
    ) -> Vec<(Job, ControllerJobState)> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let entries = self
            .jobs_with_history(
                &inner,
                sql_store::TerminalJobs::ControllerRequest {
                    job_type,
                    field,
                    value,
                },
            )
            .unwrap_or_else(|_| inner.jobs.clone());
        let mut jobs = entries
            .values()
            .filter_map(|stored| {
                let controller = stored.controller_job.as_ref()?;
                (controller.job_type == job_type
                    && controller.request.get(field).and_then(Value::as_str) == Some(value))
                .then(|| (stored.job.clone(), controller.clone()))
            })
            .collect::<Vec<_>>();
        jobs.sort_by_key(|(job, _)| job.created_at_ms);
        jobs
    }

    pub(crate) fn controller_cancellation_requested(&self, job_id: Uuid) -> bool {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        self.read_stored_job(&inner, job_id, false)
            .ok()
            .is_some_and(|stored| {
                stored
                    .controller_job
                    .as_ref()
                    .is_some_and(|controller| controller.cancellation_requested)
            })
    }

    pub(crate) fn record_controller_prepared(&self, job_id: Uuid, prepared: Value) -> Result<()> {
        self.durable_transaction(|inner| {
            let controller = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?
                .controller_job
                .as_mut()
                .ok_or_else(|| {
                    Error::internal_unexpected("controller worker lost its typed state")
                })?;
            controller.checkpoint = Some(prepared);
            Ok(())
        })
    }

    /// Amend a live controller job's private request (a workflow upgrade).
    /// The submission fingerprint is unchanged, so its key still names the job.
    pub(crate) fn replace_controller_request(&self, job_id: Uuid, request: Value) -> Result<()> {
        self.durable_transaction(|inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            let terminal = stored.job.status.is_terminal();
            let controller = stored.controller_job.as_mut().ok_or_else(|| {
                Error::internal_unexpected("controller worker lost its typed state")
            })?;
            if terminal || controller.cancellation_requested {
                return Err(Error::validation_invalid_argument(
                    "job_id",
                    "controller job is cancelled or terminal; its request is final",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            controller.request = request;
            Ok(())
        })
    }

    pub(crate) fn complete_controller_cancellation(&self, job_id: Uuid) -> Result<Job> {
        let state = self.controller_job_state(job_id)?;
        let current = self.get(job_id)?;
        if current.status.is_terminal() {
            return Ok(current);
        }
        if !state.cancellation_requested {
            return Err(Error::internal_unexpected(
                "controller cancellation completed without a recorded request",
            ));
        }
        self.terminalize_controller_job(
            job_id,
            JobStatus::Cancelled,
            JobEventKind::Status,
            state
                .cancellation_reason
                .unwrap_or_else(|| "controller job cancellation completed".to_string()),
            serde_json::json!({ "status": JobStatus::Cancelled }),
        )
    }

    pub(crate) fn fail_controller_cancellation(
        &self,
        job_id: Uuid,
        message: String,
        data: Value,
    ) -> Result<Job> {
        self.terminalize_controller_job(
            job_id,
            JobStatus::Failed,
            JobEventKind::Error,
            message,
            serde_json::json!({ "phase": "cancellation_failed", "error": data }),
        )
    }

    pub(crate) fn fail_controller_error(
        &self,
        job_id: Uuid,
        message: String,
        data: Value,
    ) -> Result<Job> {
        self.terminalize_controller_job(
            job_id,
            JobStatus::Failed,
            JobEventKind::Error,
            message,
            data,
        )
    }

    /// Commit controller terminal evidence, status, and the idempotency projection
    /// in one durable write. Failed writes restore the entire in-memory snapshot.
    pub(crate) fn complete_controller_success(&self, job_id: Uuid, result: Value) -> Result<Job> {
        self.terminalize_controller_job(
            job_id,
            JobStatus::Succeeded,
            JobEventKind::Result,
            "job succeeded".to_string(),
            result,
        )
    }

    pub(crate) fn append_event(
        &self,
        job_id: Uuid,
        kind: JobEventKind,
        message: Option<String>,
        data: Option<Value>,
    ) -> Result<JobEvent> {
        self.durable_job_transaction(job_id, |inner| {
            Self::append_event_already_locked(self, inner, job_id, kind, message, data)
        })
    }

    pub(crate) fn run_background<T, F>(&self, operation: impl Into<String>, run: F) -> JobRunner
    where
        T: Serialize + Send + 'static,
        F: FnOnce(JobHandle) -> Result<T> + Send + 'static,
    {
        self.run_background_with_source_snapshot(operation, None, run)
    }

    /// Persist a controller-owned typed envelope before spawning its driver.
    /// A key identifies the request permanently, including its terminal result.
    pub(crate) fn admit_controller_job(
        &self,
        operation: String,
        idempotency_key: String,
        controller_job: ControllerJobState,
    ) -> Result<ControllerJobSubmissionOutcome> {
        self.durable_transaction(|inner| {
            self.admit_controller_job_locked(inner, operation, idempotency_key, controller_job)
        })
    }

    fn admit_controller_job_locked(
        &self,
        inner: &mut JobStoreInner,
        operation: String,
        idempotency_key: String,
        mut controller_job: ControllerJobState,
    ) -> Result<ControllerJobSubmissionOutcome> {
        if let Some(reservation) = crate::daemon::reservation::holding(
            controller_job
                .request
                .get("reservation")
                .and_then(Value::as_str),
        )? {
            controller_job.pending_admission_reason =
                Some(format!("reservation:{}", reservation.id));
        }
        let fingerprint = controller_submission_fingerprint(&controller_job);
        let now = timestamp_ms();
        {
            if let Some(existing) = inner.controller_submissions.get(&idempotency_key) {
                if existing.fingerprint != fingerprint {
                    return Err(controller_idempotency_conflict(&idempotency_key));
                }
                let job = self.read_stored_job(inner, existing.job_id, false)?;
                return Ok(ControllerJobSubmissionOutcome::Existing(Box::new(
                    job.job.clone(),
                )));
            }
            if inner
                .expired_controller_submissions
                .contains_key(&idempotency_key)
            {
                let submission = inner
                    .expired_controller_submissions
                    .get(&idempotency_key)
                    .expect("submission exists");
                if submission.fingerprint != fingerprint {
                    return Err(controller_idempotency_conflict(&idempotency_key));
                }
                if let Some(job) = submission.terminal_job.clone() {
                    return Ok(ControllerJobSubmissionOutcome::Existing(Box::new(job)));
                }
                return Err(Error::validation_invalid_argument(
                "idempotency_key",
                "controller idempotency key belongs to compacted terminal work; choose a new key for a new attempt",
                Some(idempotency_key),
                None,
            ));
            }
            if let Some(tombstone) = self
                .persistence
                .as_ref()
                .map(|persistence| {
                    lookup_tombstone(
                        &persistence.path,
                        ReplayTombstoneKind::Controller,
                        &idempotency_key,
                    )
                })
                .transpose()?
                .flatten()
            {
                if tombstone.fingerprint != fingerprint {
                    return Err(controller_idempotency_conflict(&idempotency_key));
                }
                if let Some(job) = tombstone.terminal_job {
                    return Ok(ControllerJobSubmissionOutcome::Existing(Box::new(job)));
                }
                return Err(Error::validation_invalid_argument(
                "idempotency_key",
                "controller idempotency key belongs to compacted terminal work; choose a new key for a new attempt",
                Some(idempotency_key),
                None,
            ));
            }
            if let Some(active_idempotency_key) = controller_job.active_idempotency_key.as_deref() {
                let active = inner.jobs.values().find(|stored| {
                    !stored.job.status.is_terminal()
                        && stored
                            .controller_job
                            .as_ref()
                            .and_then(|state| state.active_idempotency_key.as_deref())
                            == Some(active_idempotency_key)
                });
                if let Some(active) = active {
                    let active_state = active
                        .controller_job
                        .as_ref()
                        .expect("active controller submission has controller state");
                    if controller_submission_fingerprint(active_state) != fingerprint {
                        return Err(controller_idempotency_conflict(active_idempotency_key));
                    }
                    return Ok(ControllerJobSubmissionOutcome::Existing(Box::new(
                        active.job.clone(),
                    )));
                }
            }
            let job = Job {
                id: Uuid::new_v4(),
                operation,
                status: JobStatus::Queued,
                created_at_ms: now,
                updated_at_ms: now,
                started_at_ms: None,
                finished_at_ms: None,
                event_count: 0,
                source_snapshot: None,
                path_materialization_plan: None,
                stale_reason: None,
                daemon_lease_id: self.daemon_lease_id.clone(),
                target_runner_id: None,
                target_project_id: None,
                claim_id: None,
                claimed_by_runner_id: None,
                claimed_at_ms: None,
                claim_expires_at_ms: None,
                artifacts: Vec::new(),
                runner_job_projection: None,
            };
            let job_id = job.id;
            let mut event_data =
                serde_json::json!({ "controller_job": controller_job.public_request });
            if let Some(run_id) = event_data["controller_job"]["durable_run_id"]
                .as_str()
                .filter(|run_id| !run_id.trim().is_empty())
            {
                event_data["durable_run_id"] = serde_json::json!(run_id);
            }
            let initial_event = JobEvent {
                sequence: self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1,
                job_id,
                kind: JobEventKind::Status,
                timestamp_ms: now,
                message: Some("job queued".to_string()),
                data: Some(event_data),
            };
            let mut stored = StoredJob {
                attached_exec_heartbeat_ms: None,
                pending_admission_reason: None,
                pending_execution_envelope: None,
                job,
                events: vec![initial_event],
                admission_idempotency_key: None,
                controller_job: Some(controller_job),
                admission_lease: None,
                remote_runner: None,
                local_runner: None,
                local_child: None,
                daemon_scope: self.daemon_scope.clone(),
            };
            stored.job.event_count = stored.events.len();
            inner.jobs.insert(job_id, stored);
            inner.controller_submissions.insert(
                idempotency_key.clone(),
                ControllerJobSubmission {
                    fingerprint,
                    job_id,
                    terminal_job: None,
                },
            );
            Ok(ControllerJobSubmissionOutcome::Submitted(job_id))
        }
    }

    /// The daemon that claims a controller job's execution owns it from then
    /// on. A job admitted by an earlier lease of this store (a daemon restarted
    /// in place, #15830) is attributed to the lease now executing it, so status
    /// and lifecycle planning see live work rather than a dead lease's orphan.
    fn stamp_executing_lease(&self, job: &mut Job) {
        if let Some(lease_id) = &self.daemon_lease_id {
            job.daemon_lease_id = Some(lease_id.clone());
        }
    }

    /// Claim a controller job before starting a worker. This is intentionally a
    /// durable transition: a failed HTTP response leaves a queued, claimless job.
    pub(crate) fn claim_controller_execution(
        &self,
        job_id: Uuid,
        recovery: bool,
    ) -> Result<ControllerJobState> {
        self.durable_job_transaction(job_id, |inner| {
            if self.controller_completion_pending(job_id)? {
                return Err(Error::validation_invalid_argument("job_id", "completed controller execution is awaiting terminal persistence; refusing replay", Some(job_id.to_string()), None));
            }
            let repeat_recovery_is_safe = recovery
                && inner.jobs.get(&job_id).is_some_and(|stored| {
                    let ownership = stored_job_execution_liveness(stored, &local_child_liveness);
                    ownership.allows_repeat_recovery(stored.local_child.is_some())
                });
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            let controller = stored.controller_job.as_mut().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "job_id",
                    "job is not a controller job",
                    Some(job_id.to_string()),
                    None,
                )
            })?;
            // Startup recovery can race a queued job started by another driver
            // before that worker publishes its process-local runtime entry.
            // A durable claim by this lease is already a live execution fence.
            if recovery && controller.execution_claim_id.is_some()
                && self.daemon_lease_id.as_ref().is_some_and(|lease| stored.job.daemon_lease_id.as_ref() == Some(lease)) {
                return Err(Error::validation_invalid_argument("job_id", "current daemon already owns controller execution", Some(job_id.to_string()), None));
            }
            if stored.job.status.is_terminal()
                || (!recovery && controller.execution_claim_id.is_some())
            {
                return Err(Error::validation_invalid_argument(
                    "job_id",
                    "controller job is already claimed or terminal",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            if recovery
                && (controller.checkpoint.is_none()
                    || (controller.recovery_attempted && !repeat_recovery_is_safe))
            {
                return Err(Error::validation_invalid_argument(
                    "job_id",
                    "controller job has no recoverable checkpoint",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            controller.execution_claim_id = Some(Uuid::new_v4().to_string());
            controller.recovery_attempted |= recovery;
            self.stamp_executing_lease(&mut stored.job);
            stored.job.status = JobStatus::Running;
            stored.job.started_at_ms.get_or_insert_with(timestamp_ms);
            stored.job.updated_at_ms = timestamp_ms();
            let controller = controller.clone();
            Ok(controller)
        })
    }

    /// Atomically claim queued work for the explicit second phase of controller
    /// submission. A retry observes the durable current job rather than starting
    /// another worker.
    pub(crate) fn start_controller_execution(
        &self,
        job_id: Uuid,
    ) -> Result<ControllerJobStartOutcome> {
        self.durable_job_transaction(job_id, |inner| {
            if self.controller_completion_pending(job_id)? {
                return Err(Error::validation_invalid_argument("job_id", "completed controller execution is awaiting terminal persistence; refusing replay", Some(job_id.to_string()), None));
            }
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            let controller = stored.controller_job.as_mut().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "job_id",
                    "job is not a controller job",
                    Some(job_id.to_string()),
                    None,
                )
            })?;
            if stored.job.status != JobStatus::Queued
                || controller.execution_claim_id.is_some()
                || controller.cancellation_requested
            {
                return Ok(ControllerJobStartOutcome::Existing);
            }
            controller.execution_claim_id = Some(Uuid::new_v4().to_string());
            controller.pending_admission_reason = None;
            self.stamp_executing_lease(&mut stored.job);
            stored.job.status = JobStatus::Running;
            stored.job.started_at_ms.get_or_insert_with(timestamp_ms);
            stored.job.updated_at_ms = timestamp_ms();
            let controller = controller.clone();
            Ok(ControllerJobStartOutcome::Claimed(controller))
        })
    }

    /// A requested daemon stop interrupts in-thread controller work; it is not
    /// the crash the one-resume fence guards against. Re-arm resume for the
    /// active controller jobs that last executed under the stopped lease so a
    /// restart in place resumes them again (#15936).
    pub(crate) fn rearm_recovery_after_requested_stop(
        &self,
        stopped_lease_id: &str,
    ) -> Result<usize> {
        self.durable_transaction(|inner| {
            let mut rearmed = 0;
            for stored in inner.jobs.values_mut().filter(|stored| {
                matches!(stored.job.status, JobStatus::Queued | JobStatus::Running)
                    && stored.job.daemon_lease_id.as_deref() == Some(stopped_lease_id)
            }) {
                if let Some(controller) = stored.controller_job.as_mut() {
                    if controller.recovery_attempted {
                        controller.recovery_attempted = false;
                        rearmed += 1;
                    }
                }
            }
            Ok(rearmed)
        })
    }

    /// Running local children of this daemon scope recorded under another
    /// lease of it (an earlier run of this daemon), with their kernel start
    /// identity (#16681). Another scope's children belong to their own daemon,
    /// live or down (#16104).
    pub(crate) fn foreign_runner_exec_children(&self) -> Vec<(Uuid, u32, ProcessStartIdentity)> {
        self.inner
            .lock()
            .expect("job store mutex poisoned")
            .jobs
            .values()
            .filter(|stored| {
                stored.job.status == JobStatus::Running
                    && self.owns(stored)
                    && stored.job.daemon_lease_id != self.daemon_lease_id
            })
            .filter_map(|stored| {
                let (pid, identity) = self.restart_disposition(stored).child_adoption?;
                Some((stored.job.id, pid, identity))
            })
            .collect()
    }

    /// Bind a re-adopted runner exec job to this daemon's lease, so dead-lease
    /// recovery of its former daemon leaves it to its new supervisor.
    pub(crate) fn adopt_runner_exec_job(&self, job_id: Uuid) -> Result<()> {
        let lease_id = self.daemon_lease_id.clone().ok_or_else(|| {
            Error::internal_unexpected("re-adopting a runner exec job requires a daemon lease")
        })?;
        self.durable_transaction(|inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .filter(|stored| stored.job.status == JobStatus::Running && self.owns(stored))
                .ok_or_else(|| job_not_found(job_id))?;
            if self.restart_disposition(stored).child_adoption.is_none() {
                return Err(Error::internal_unexpected(
                    "cannot re-adopt runner exec job without a verifiable child identity",
                ));
            }
            stored.job.daemon_lease_id = Some(lease_id);
            Ok(())
        })
    }

    /// This scope's queued or running job ids, sorted; what its stop waits on.
    pub(crate) fn active_job_ids(&self) -> Vec<Uuid> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let mut job_ids = inner
            .jobs
            .values()
            .filter(|stored| matches!(stored.job.status, JobStatus::Queued | JobStatus::Running))
            .filter(|stored| self.owns(stored))
            .map(|stored| stored.job.id)
            .collect::<Vec<_>>();
        job_ids.sort();
        job_ids
    }

    /// This scope's active controller jobs, the only ones its recovery resumes.
    /// Whether controller work waits in `pending_resource_admission` for a
    /// replacement daemon.
    pub(crate) fn has_pending_admissions(&self) -> bool {
        self.inner
            .lock()
            .expect("job store mutex poisoned")
            .jobs
            .values()
            .any(|stored| {
                self.owns(stored)
                    && stored.job.status == JobStatus::Queued
                    && (stored.pending_admission_reason.is_some()
                        || stored
                            .controller_job
                            .as_ref()
                            .is_some_and(|state| state.pending_admission_reason.is_some()))
            })
    }

    pub(crate) fn active_controller_jobs(&self) -> Vec<(Uuid, ControllerJobState)> {
        self.inner
            .lock()
            .expect("job store mutex poisoned")
            .jobs
            .values()
            .filter(|stored| matches!(stored.job.status, JobStatus::Queued | JobStatus::Running))
            .filter(|stored| self.owns(stored))
            .filter_map(|stored| {
                stored
                    .controller_job
                    .clone()
                    .map(|state| (stored.job.id, state))
            })
            .collect()
    }

    pub(crate) fn run_background_with_source_snapshot<T, F>(
        &self,
        operation: impl Into<String>,
        source_snapshot: Option<SourceSnapshot>,
        run: F,
    ) -> JobRunner
    where
        T: Serialize + Send + 'static,
        F: FnOnce(JobHandle) -> Result<T> + Send + 'static,
    {
        self.run_background_with_source_snapshot_metadata_and_path_materialization_plan(
            operation,
            source_snapshot,
            None,
            None,
            run,
        )
    }

    pub(crate) fn run_background_with_source_snapshot_metadata_and_path_materialization_plan<T, F>(
        &self,
        operation: impl Into<String>,
        source_snapshot: Option<SourceSnapshot>,
        metadata: Option<Value>,
        path_materialization_plan: Option<PathMaterializationPlan>,
        run: F,
    ) -> JobRunner
    where
        T: Serialize + Send + 'static,
        F: FnOnce(JobHandle) -> Result<T> + Send + 'static,
    {
        self.run_background_with_start_policy(
            operation,
            source_snapshot,
            metadata,
            path_materialization_plan,
            true,
            run,
        )
    }

    /// Start the standard direct-child worker for either a newly admitted local
    /// job or a remote job atomically adopted by the caller. The adoption
    /// transaction supplies `created`; replayed adoptions therefore retain the
    /// original UUID without spawning another worker.
    pub(crate) fn try_run_capacity_queued_local_child_background_with_existing_job<T, F>(
        &self,
        request: LocalRunnerJobRequest,
        capacity: usize,
        existing_job: Option<(Job, bool)>,
        requested_cpus: Option<u64>,
        run: F,
    ) -> Result<(JobRunner, bool)>
    where
        T: Serialize + Send + 'static,
        F: FnOnce(JobHandle, Option<crate::job_cgroup::JobCgroup>) -> Result<T> + Send + 'static,
    {
        let (job, created) = match existing_job {
            Some(job) => job,
            None => self.durable_transaction(|inner| {
                self.create_or_reuse_active_local_runner_job_inner(inner, request.clone())
            })?,
        };
        let job_id = job.id;
        // An idempotent resubmission reused an already-enqueued job that already
        // has its own worker. Do not spawn a second worker for it — return a
        // handle to a thread that completes immediately so the caller's
        // `JobRunner` contract is preserved.
        if !created {
            let handle = thread::spawn(|| {});
            return Ok((JobRunner { job_id, handle }, false));
        }
        let handle_store = self.clone();
        let worker_store = self.clone();
        let liveness = LocalChildWorkerLiveness::register(self, job_id);
        let handle = thread::spawn(move || {
            // Held for the worker's whole life, including unwinding, so the
            // reconciler expires this reservation only once the worker is gone.
            let _liveness = liveness;
            let job_handle = JobHandle {
                store: handle_store,
                job_id,
            };
            let cgroup = loop {
                if job_handle.is_cancelled() {
                    return;
                }
                let holder = request
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("reservation"))
                    .and_then(Value::as_str);
                match crate::daemon::reservation::holding(holder) {
                    Ok(None) => {}
                    held => {
                        let _ = job_handle
                            .progress(PendingAdmission::default().record(
                                serde_json::json!({"reservation_id": held.ok().flatten()}),
                            ));
                        thread::sleep(std::time::Duration::from_secs(1));
                        continue;
                    }
                }
                match worker_store.reconcile_direct_admission(job_id) {
                    Ok(true) => {}
                    Ok(false) => {
                        thread::sleep(std::time::Duration::from_secs(1));
                        continue;
                    }
                    Err(error) => {
                        // A successor generation re-admitted this job (#18147);
                        // it owns the job now, so this stale waiter stands down.
                        if !worker_store.job_owned_by_other_generation(job_id) {
                            let _ = worker_store.fail(job_id, format!("admission failed: {error}"));
                        }
                        return;
                    }
                }
                use crate::job_cgroup::CpuAdmission;
                let cgroup =
                    match crate::job_cgroup::try_admit_cpu(&job_id.to_string(), requested_cpus) {
                        Ok(CpuAdmission::Unavailable) => None,
                        Ok(CpuAdmission::Granted(group)) => Some(group),
                        Ok(CpuAdmission::Waiting) => {
                            if worker_store
                                .set_direct_pending_admission(job_id, Some("cpu_capacity".into()))
                                .is_err()
                            {
                                return;
                            }
                            thread::sleep(std::time::Duration::from_secs(1));
                            continue;
                        }
                        Err(error) => {
                            let _ = worker_store
                                .fail(job_id, format!("CPU grant admission failed: {error}"));
                            return;
                        }
                    };
                match crate::daemon::with_daemon_job_admission(|| {
                    if crate::daemon::schema_drain::paused()
                        && !crate::daemon::schema_drain::owns_running_run(
                            &worker_store,
                            request.local_runner.as_ref().and_then(|runner| {
                                runner.lifecycle.as_ref()?.durable_run_id.as_deref()
                            }),
                        )
                    {
                        return Ok(false);
                    }
                    worker_store.reserve_local_child_with_runner_capacity(
                        job_id,
                        &request
                            .local_runner
                            .as_ref()
                            .expect("capacity admission requires a local runner")
                            .runner_id,
                        capacity,
                    )
                }) {
                    Ok(true) => break cgroup,
                    Ok(false) => {
                        drop(cgroup);
                        thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => {
                        // A successor generation re-admitted this job (#18147);
                        // it owns the job now, so this stale waiter stands down.
                        if !worker_store.job_owned_by_other_generation(job_id) {
                            let _ = worker_store.fail(job_id, format!("admission failed: {error}"));
                        }
                        return;
                    }
                }
            };
            let _ = job_handle.progress(serde_json::json!({
                "phase": "local_child_worker_started",
                "cpu_grant": cgroup.as_ref().map(|group| group.cpu_grant()).unwrap_or_default(),
            }));
            match run(job_handle, cgroup) {
                Ok(output) => {
                    let _ = worker_store.complete(job_id, serde_json::to_value(output).ok());
                }
                Err(error) => {
                    if error.details["retain_active"].as_bool() == Some(true) {
                        return;
                    }
                    let error_message = error.to_string();
                    let failure_data = serde_json::json!({
                        "phase": "local_child_worker_failed_before_child_identity",
                        "error": error_message,
                        "error_code": error.code.as_str(),
                        "error_details": error.details,
                    });
                    if worker_store
                        .get(job_id)
                        .is_ok_and(|job| job.status == JobStatus::Queued)
                    {
                        let _ = worker_store.append_event(
                            job_id,
                            JobEventKind::Progress,
                            Some("local child worker failed before child identity".to_string()),
                            Some(failure_data.clone()),
                        );
                    }
                    let _ = worker_store.fail_with_data(job_id, error_message, Some(failure_data));
                }
            }
        });
        Ok((JobRunner { job_id, handle }, true))
    }

    /// The executing daemon's admission reconciler, shared by the worker and
    /// maintenance pass. Accepted work has no admission deadline.
    pub(crate) fn reconcile_direct_admission(&self, job_id: Uuid) -> Result<bool> {
        let reserve = crate::lab_capacity::gate_reserve(&crate::lab_capacity::allowed_cpus());
        let gate_host = crate::lab_capacity::GateHost::observe();
        let live_waiters = self.live_admission_waiters();
        let (
            thresholds,
            class,
            previous,
            gate,
            active,
            weighted_wait,
            profile,
            host,
            light,
            workspace,
        ) = {
            let inner = self.inner.lock().expect("job store mutex poisoned");
            let stored = self.read_stored_job(&inner, job_id, false)?;
            if stored.job.status != JobStatus::Queued {
                return Ok(false);
            }
            let thresholds = stored
                .events
                .iter()
                .filter_map(|event| event.data.as_ref())
                .find_map(|data| data.get("pressure_thresholds"))
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default();
            let class = readiness_lane::admission_class(&stored).map(str::to_owned);
            let readiness = readiness_lane::is_readiness(&stored);
            (
                thresholds,
                class,
                stored.pending_admission_reason.clone(),
                crate::lab_capacity::is_gate(&stored.job),
                if readiness {
                    Self::active_readiness_jobs(&inner, job_id)
                } else {
                    inner
                        .jobs
                        .values()
                        .filter(|candidate| {
                            crate::lab_capacity::is_gate(&candidate.job)
                                && !candidate.job.status.is_terminal()
                                && candidate.local_child.is_some()
                                && candidate.job.id != job_id
                                && !readiness_lane::is_readiness(candidate)
                        })
                        .count()
                },
                Self::weighted_gate_wait(&inner, job_id, &gate_host, &live_waiters),
                admission_host::AdmissionProfile::of(&stored),
                admission_host::AdmissionHost::of(&stored),
                Self::is_light_gate(&inner, job_id, &gate_host),
                stored
                    .local_runner
                    .as_ref()
                    .filter(|runner| {
                        runner
                            .command
                            .windows(2)
                            .any(|args| args[0] == "agent-task" && args[1] == "gate-execute")
                    })
                    .map(|runner| runner.cwd.clone()),
            )
        };
        let mut pressure = crate::runner_pressure::sample(&thresholds);
        if class.as_deref() == Some(crate::runner_pressure::READINESS_ADMISSION_CLASS) {
            // A readiness probe never runs the gate command: full gate slots,
            // CPU weight and bulk pressure never queue it (#20123).
            pressure.admission_reason =
                crate::lab_capacity::readiness_admission_reason(&pressure, &thresholds, active);
        } else if class.as_deref() == Some(crate::runner_pressure::CONVERGENCE_ADMISSION_CLASS) {
            // A runner refresh clears the build skew that pressured work is
            // waiting on; queueing it behind that pressure never converges
            // (#18376). Process capacity is still reserved by the caller.
            pressure.admission_reason = pressure.convergence_admission_reason(&thresholds);
        } else if profile == admission_host::AdmissionProfile::LabOrchestration {
            // A Lab-placed step's heavy work runs on the Lab, whose admission
            // governs it; controller CPU/load never holds it (#20206). The
            // memory guard still holds.
            pressure.admission_reason = pressure.convergence_admission_reason(&thresholds);
        } else if gate && !reserve.is_empty() {
            pressure.admission_reason = crate::lab_capacity::gate_admission_reason(
                &pressure,
                &thresholds,
                active,
                crate::lab_capacity::gate_slots(&reserve),
            );
        } else if light || pressure.admission_reason.is_none() {
            // Shared-lane gates reserve their CPU demand, not one slot (#19800).
            // Light gates are bounded by their own lane only, never by load
            // the heavy gates make (#20171).
            pressure.admission_reason = weighted_wait.map(str::to_string);
        }
        if let Some(workspace) = workspace {
            if let Some(reason) = crate::lab_capacity::gate_disk_pressure(
                workspace.as_deref().map(std::path::Path::new),
            ) {
                pressure.admission_reason = Some(reason.to_string());
            }
        }
        let admitted = pressure.admission_reason.is_none();
        // The wait is recorded once when it starts, not on every probe.
        if previous == pressure.admission_reason
            || (admitted && previous.as_deref() == Some("cpu_capacity"))
        {
            return Ok(admitted);
        }
        self.set_direct_pending_admission(job_id, pressure.admission_reason.clone())?;
        if !admitted {
            let data = host.wait_data(pressure.admission_reason.as_deref(), &pressure, &thresholds);
            self.append_event(
                job_id,
                JobEventKind::Progress,
                data["message"].as_str().map(str::to_string),
                Some(data),
            )?;
        }
        Ok(admitted)
    }

    /// Direct runner jobs (Lab gate lane, Cook children) holding a child on
    /// this daemon, charged to the owner their environment declares. Only
    /// owner, lane, timing, and budget leave the store.
    pub(crate) fn lab_runner_job_holders(&self) -> Vec<crate::lab_capacity::LabHolder> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        inner
            .jobs
            .values()
            .filter(|stored| {
                self.owns(stored)
                    && !stored.job.status.is_terminal()
                    && stored.local_child.is_some()
            })
            .filter_map(|stored| {
                let runner = stored.local_runner.as_ref()?;
                let child = stored.local_child.as_ref()?;
                let dispatch = stored
                    .pending_execution_envelope
                    .as_ref()
                    .and_then(|envelope| envelope.dispatch.as_ref());
                let started_at_ms = stored.job.started_at_ms.unwrap_or(stored.job.created_at_ms);
                let holder = crate::lab_capacity::runner_job_holder(
                    |name| {
                        dispatch
                            .and_then(|dispatch| dispatch.env.get(name))
                            .map(String::as_str)
                    },
                    started_at_ms,
                )
                .unwrap_or_else(|| crate::lab_capacity::LabHolder {
                    owner: runner.runner_id.clone(),
                    priority: crate::lab_capacity::LabPriority::Normal,
                    kind: crate::lab_capacity::HolderKind::RunnerJob,
                    started_at_ms,
                    budget: None,
                    job_id: None,
                    pid: None,
                    parent_job_id: None,
                });
                Some(crate::lab_capacity::LabHolder {
                    job_id: Some(stored.job.id.to_string()),
                    pid: child.process.as_ref().map(|process| process.pid),
                    ..holder
                })
            })
            .collect()
    }

    pub(crate) fn gate_capacity(&self) -> Value {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let gates = inner
            .jobs
            .values()
            .filter(|stored| {
                crate::lab_capacity::is_gate(&stored.job) && !stored.job.status.is_terminal()
            })
            .collect::<Vec<_>>();
        let reserve = crate::lab_capacity::gate_reserve(&crate::lab_capacity::allowed_cpus());
        let host = crate::lab_capacity::GateHost::observe();
        let mut active = gates
            .iter()
            .filter_map(|stored| {
                let slot = stored.local_child.as_ref()?.gate_slot?;
                Some(serde_json::json!({
                    "slot": slot,
                    "cpus": crate::lab_capacity::gate_cpu_slice(&reserve, slot),
                    "job_id": stored.job.id,
                }))
            })
            .collect::<Vec<_>>();
        active.sort_by_key(|entry| entry["slot"].as_u64());
        serde_json::json!({
            "slots": crate::lab_capacity::gate_slots(&reserve),
            "reserved_cpus": reserve,
            "active": active,
            "queued_slots": gates.iter().filter(|stored| stored.local_child.is_none()).count(),
            "cpu_weight": Self::gate_weight_capacity(&inner, &host),
        })
    }

    pub(crate) fn local_child_gate_slot(&self, job_id: Uuid) -> Result<Option<usize>> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        Ok(self
            .read_stored_job(&inner, job_id, false)?
            .local_child
            .as_ref()
            .and_then(|child| child.gate_slot))
    }

    pub(crate) fn has_pending_direct_execution(&self, job_id: Uuid) -> Result<bool> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        Ok(self
            .read_stored_job(&inner, job_id, false)?
            .pending_execution_envelope
            .is_some())
    }

    pub(crate) fn reconcile_direct_admissions(&self) -> Result<()> {
        let pending = {
            let inner = self.inner.lock().expect("job store mutex poisoned");
            inner
                .jobs
                .values()
                .filter(|stored| {
                    self.owns(stored)
                        && stored.job.status == JobStatus::Queued
                        && stored
                            .pending_admission_reason
                            .as_deref()
                            .is_some_and(|reason| {
                                matches!(
                                    reason,
                                    "pressure"
                                        | "gate_slot"
                                        | crate::lab_capacity::READINESS_SLOT_REASON
                                        | crate::lab_capacity::WORKSPACE_DISK_PRESSURE
                                ) || crate::lab_capacity::is_weighted_gate_reason(reason)
                            })
                })
                .map(|stored| stored.job.id)
                .collect::<Vec<_>>()
        };
        for id in pending {
            if self.reconcile_direct_admission(id)? && self.controller_job_state(id).is_ok() {
                crate::daemon::start_controller_job(id, self)?;
            }
        }
        Ok(())
    }

    pub(crate) fn pending_admission_report(&self, job_id: Uuid) -> Result<Value> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let stored = self.read_stored_job(&inner, job_id, false)?;
        let reason = stored.pending_admission_reason.as_ref().or_else(|| {
            stored
                .controller_job
                .as_ref()
                .and_then(|state| state.pending_admission_reason.as_ref())
        });
        if stored.job.status != JobStatus::Queued {
            return Ok(Value::Null);
        }
        let latest = stored.events.iter().rev().find(|event| {
            event.data.as_ref().is_some_and(|data| {
                PendingAdmission::is_pending(data)
                    && PendingAdmission::reason_of(data) == reason.map(String::as_str)
            })
        });
        let mut queued = inner
            .jobs
            .values()
            .filter(|candidate| self.owns(candidate) && candidate.job.status == JobStatus::Queued)
            .map(|candidate| (candidate.job.created_at_ms, candidate.job.id))
            .collect::<Vec<_>>();
        queued.sort();
        let position = queued
            .iter()
            .position(|(_, id)| *id == job_id)
            .map(|index| index + 1);
        let reservation = stored
            .events
            .iter()
            .rev()
            .filter_map(|event| event.data.as_ref())
            .find_map(|data| data.get("reservation_id"));
        let host = admission_host::AdmissionHost::of(&stored);
        let recorded = |field: &str| {
            latest
                .and_then(|event| event.data.as_ref()?.get(field))
                .cloned()
        };
        let wait = PendingAdmission {
            host: Some(host.id().to_string()),
            ..PendingAdmission::held(
                reason
                    .map(String::as_str)
                    .or_else(|| reservation.map(|_| "reservation")),
            )
        };
        let gate_host = crate::lab_capacity::GateHost::observe();
        let gate_weight = Self::gate_weight_evidence(&stored, &gate_host);
        let mut holders = if gate_weight.is_null() {
            Vec::new()
        } else {
            inner
                .jobs
                .values()
                .filter(|candidate| {
                    self.owns(candidate) && candidate.job.status == JobStatus::Running
                })
                .filter(|candidate| !Self::gate_weight_evidence(candidate, &gate_host).is_null())
                .map(|candidate| candidate.job.id)
                .collect::<Vec<_>>()
        };
        holders.sort_unstable();
        holders.truncate(8);
        Ok(wait.record(serde_json::json!({
            "blocker": reservation,
            "holders": holders,
            "held_since_ms": latest.map(|event| event.timestamp_ms),
            "queue_position": position,
            "queue_length": queued.len(),
            "message": recorded("message").unwrap_or_else(|| host.default_message(reason.map(String::as_str)).into()),
            "host_role": host.role(),
            "observed_load_per_cpu": recorded("observed_load_per_cpu"),
            "load_per_cpu_threshold": recorded("load_per_cpu_threshold"),
            "pressure_summary": recorded("pressure_summary"),
            "load": recorded("load"),
            "budget": recorded("budget"),
            "gate_weight": gate_weight,
        })))
    }

    /// The daemon admission wait holding the queued step job for an exact
    /// step key: its reason, the host whose pressure applies, and that host's
    /// observed load against its budget. `None` once the step is admitted.
    pub fn step_admission_wait(&self, key: &str) -> Result<Option<Value>> {
        let Some(job) = self
            .controller_job_for_key(key)
            .filter(|job| job.status == JobStatus::Queued)
        else {
            return Ok(None);
        };
        let mut wait = self.pending_admission_report(job.id)?;
        if wait["pending_admission_reason"].is_null() {
            return Ok(None);
        }
        let since = self
            .events(job.id)?
            .into_iter()
            .rev()
            .find(|event| {
                event
                    .data
                    .as_ref()
                    .is_some_and(PendingAdmission::is_pending)
            })
            .and_then(|event| chrono::DateTime::from_timestamp_millis(event.timestamp_ms as i64))
            .map(|time| time.to_rfc3339());
        wait["reason"] = wait["pending_admission_reason"].clone();
        wait["job_id"] = serde_json::json!(job.id);
        wait["waiting_since"] = serde_json::json!(since);
        if wait["host_role"] == "controller" && wait["reason"] == "pressure" {
            // This is the daemon queue, before the step can join local work
            // admission. Its load threshold can stay exceeded after all
            // Homeboy holders finish, so their budgets cannot bound this ETA.
            if let Ok(local) = crate::local_gate_admission::snapshot() {
                wait["holders"] = local["holders"].clone();
            }
            wait["eta_unavailable_reason"] = serde_json::json!(
                "controller pressure can persist after all Homeboy slot holders finish"
            );
        }
        Ok(Some(wait))
    }

    pub(crate) fn set_direct_pending_admission(
        &self,
        job_id: Uuid,
        reason: Option<String>,
    ) -> Result<()> {
        self.durable_transaction(|inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| Error::internal_unexpected("missing queued execution"))?;
            if stored.job.status == JobStatus::Queued {
                stored.pending_admission_reason = reason.clone();
                if let Some(controller) = stored.controller_job.as_mut() {
                    controller.pending_admission_reason = reason.clone();
                }
            }
            Ok(())
        })
    }

    fn run_background_with_start_policy<T, F>(
        &self,
        operation: impl Into<String>,
        source_snapshot: Option<SourceSnapshot>,
        metadata: Option<Value>,
        path_materialization_plan: Option<PathMaterializationPlan>,
        start_before_run: bool,
        run: F,
    ) -> JobRunner
    where
        T: Serialize + Send + 'static,
        F: FnOnce(JobHandle) -> Result<T> + Send + 'static,
    {
        let job = self.create_with_source_snapshot_metadata_and_path_materialization_plan(
            operation,
            source_snapshot,
            metadata,
            path_materialization_plan,
        );
        let job_id = job.id;
        let handle_store = self.clone();
        let worker_store = self.clone();

        let handle = thread::spawn(move || {
            if start_before_run && worker_store.start(job_id).is_err() {
                return;
            }
            let job_handle = JobHandle {
                store: handle_store,
                job_id,
            };

            match run(job_handle) {
                Ok(output) => {
                    let result = serde_json::to_value(output).ok();
                    let _ = worker_store.complete(job_id, result);
                }
                Err(err) => {
                    let _ = worker_store.fail(job_id, err.to_string());
                }
            }
        });

        JobRunner { job_id, handle }
    }

    pub(super) fn transition(
        &self,
        job_id: Uuid,
        next_status: JobStatus,
        message: impl Into<String>,
    ) -> Result<Job> {
        let message = message.into();
        let terminal_owner_lease = self.durable_job_transaction(job_id, |inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            // Cancellation may be retried after the daemon has already recorded it.
            // It is a no-op so callers receive the authoritative terminal job without
            // adding a duplicate cancellation event.
            if stored.job.status == JobStatus::Cancelled && next_status == JobStatus::Cancelled {
                let owner_lease = stored
                    .local_runner
                    .as_ref()
                    .and_then(|runner| runner.workspace_owner_lease.clone());
                return Ok((stored.job.clone(), owner_lease));
            }
            if next_status == JobStatus::Succeeded
                && stored
                    .controller_job
                    .as_ref()
                    .is_some_and(|controller| controller.cancellation_requested)
            {
                return Err(Error::validation_invalid_argument(
                    "status",
                    "cannot complete a controller job after durable cancellation was requested",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            validate_transition(stored.job.status, next_status)?;

            let now = timestamp_ms();
            stored.job.status = next_status;
            stored.job.updated_at_ms = now;
            if next_status == JobStatus::Cancelled {
                // Preserve the cancellation cause in the job projection as well
                // as the status event, so a drained generation remains diagnosable.
                stored.job.stale_reason = Some(message.clone());
            }
            if next_status == JobStatus::Running {
                stored.job.started_at_ms = Some(now);
            }
            if next_status.is_terminal() {
                stored.job.finished_at_ms = Some(now);
            }
            Self::append_event_already_locked(
                self,
                inner,
                job_id,
                JobEventKind::Status,
                Some(message),
                Some(serde_json::json!({ "status": next_status })),
            )?;
            let job = inner
                .jobs
                .get(&job_id)
                .map(|stored| stored.job.clone())
                .ok_or_else(|| job_not_found(job_id))?;
            let owner_lease = next_status
                .is_terminal()
                .then(|| {
                    inner.jobs.get(&job_id).and_then(|stored| {
                        stored
                            .local_runner
                            .as_ref()
                            .and_then(|runner| runner.workspace_owner_lease.clone())
                    })
                })
                .flatten();
            Ok((job, owner_lease))
        })?;
        // The terminal job is already durable. Cleanup is intentionally best
        // effort so an authority-store I/O failure cannot hide its outcome.
        if let Some(lease) = terminal_owner_lease.1 {
            // Release through the exact factory that registered the lease.
            // `JobStore` carries no data root -- its `persistence.path` names
            // the observation store file, not the root the claim authority
            // lives under -- so this reach stays ambient. It must at least not rebuild the store name by hand:
            // a duplicated literal here is a release addressing a store the
            // register never wrote to.
            if let Ok(store) = crate::daemon::daemon_workspace_claim_store() {
                if let Err(error) = store.release_owner(&lease, timestamp_ms()) {
                    let _ = self.record_workspace_owner_cleanup_failure(job_id, &error);
                }
            }
        }
        if terminal_owner_lease.0.status.is_terminal() && self.daemon_scope.is_some() {
            crate::daemon::allocator::trim_after_terminal_job();
        }
        Ok(terminal_owner_lease.0)
    }

    /// Exact direct-owner leases attached to terminal records. Keeping them
    /// durable makes restart cleanup idempotent and auditable.
    pub(crate) fn terminal_workspace_owner_leases(
        &self,
    ) -> Vec<(Uuid, crate::workspace_claim::WorkspaceOwnerLease)> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let entries = self
            .jobs_with_history(&inner, sql_store::TerminalJobs::WorkspaceOwnerLease)
            .unwrap_or_else(|_| inner.jobs.clone());
        entries
            .values()
            .filter(|stored| stored.job.status.is_terminal() && self.owns(stored))
            .filter_map(|stored| {
                stored
                    .local_runner
                    .as_ref()
                    .and_then(|runner| runner.workspace_owner_lease.clone())
                    .map(|lease| (stored.job.id, lease))
            })
            .collect()
    }

    /// A release failure is evidence on the terminal job, never a replacement
    /// for that job's already-durable outcome.
    pub(crate) fn record_workspace_owner_cleanup_failure(
        &self,
        job_id: Uuid,
        error: &Error,
    ) -> Result<()> {
        self.append_terminal_evidence(
            job_id,
            JobEventKind::Progress,
            Some("workspace owner lease cleanup failed".to_string()),
            Some(serde_json::json!({
                "schema": "homeboy/workspace-owner-lease-cleanup/v1",
                "outcome_preserved": true,
                "error": error.to_string(),
                "error_code": error.code.as_str(),
            })),
        )
        .map(|_| ())
    }

    /// Replace a direct job's exact owner token in the same durable record that
    /// terminal cleanup reads. Authority renewal without this write is unsafe:
    /// a restart would otherwise retain only a stale epoch.
    pub(crate) fn replace_local_runner_workspace_owner_lease(
        &self,
        job_id: Uuid,
        expected: &crate::workspace_claim::WorkspaceOwnerLease,
        renewed: crate::workspace_claim::WorkspaceOwnerLease,
    ) -> Result<()> {
        self.durable_transaction(|inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            if stored.job.status.is_terminal() {
                return Err(Error::validation_invalid_argument(
                    "workspace_owner_lease",
                    "cannot renew workspace authority for a terminal job",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            let local = stored.local_runner.as_mut().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "workspace_owner_lease",
                    "job has no direct workspace owner lease",
                    Some(job_id.to_string()),
                    None,
                )
            })?;
            if local.workspace_owner_lease.as_ref() != Some(expected) {
                return Err(Error::validation_invalid_argument(
                    "workspace_owner_lease",
                    "renewed workspace authority no longer matches the durable job lease",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            local.workspace_owner_lease = Some(renewed);
            stored.job.updated_at_ms = timestamp_ms();
            Ok(())
        })
    }

    /// Whether a different daemon generation now holds this job's lease. A
    /// stale generation's admission waiter must not terminalize a job its
    /// successor re-admitted after startup recovery.
    fn job_owned_by_other_generation(&self, job_id: Uuid) -> bool {
        let Some(current_lease_id) = self.daemon_lease_id.as_deref() else {
            return false;
        };
        self.get(job_id).is_ok_and(|job| {
            !job.status.is_terminal()
                && job
                    .daemon_lease_id
                    .as_deref()
                    .is_some_and(|lease| lease != current_lease_id)
        })
    }

    pub(crate) fn reserve_local_child_with_runner_capacity(
        &self,
        job_id: Uuid,
        runner_id: &str,
        capacity: usize,
    ) -> Result<bool> {
        self.reserve_local_child_at_with_runner_capacity(
            job_id,
            timestamp_ms(),
            Some((runner_id, capacity)),
        )
    }

    pub(crate) fn reserve_local_child_at_with_runner_capacity(
        &self,
        job_id: Uuid,
        now: u64,
        runner_capacity: Option<(&str, usize)>,
    ) -> Result<bool> {
        let reservation_id = Uuid::new_v4().to_string();
        let reservation_expires_at_ms = now.saturating_add(LOCAL_CHILD_RESERVATION_LEASE_MS);
        // Gates of `--placement local` Cooks on this host draw from the same
        // slots as runner children (#18555); read outside the store lock.
        let local_gate_holders = runner_capacity
            .map(|_| crate::local_gate_admission::counted_holders())
            .unwrap_or(0);
        let gate_host = crate::lab_capacity::GateHost::observe();
        let live_waiters = self.live_admission_waiters();
        let _admission = crate::lab_capacity::lock_admission();
        let active_steps = crate::lab_capacity::active_step_slots();
        self.durable_transaction(|inner| {
            let job = inner
                .jobs
                .get(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            if let Some(current_lease_id) = self.daemon_lease_id.as_deref() {
                if job.job.daemon_lease_id.as_deref() != Some(current_lease_id) {
                    return Err(Error::validation_invalid_argument(
                        "daemon_lease_id",
                        "local child reservation belongs to a different daemon generation",
                        Some(job_id.to_string()),
                        None,
                    ));
                }
            }
            let reserve = crate::lab_capacity::gate_reserve(&crate::lab_capacity::allowed_cpus());
            // Readiness jobs hold only a readiness lane slot (#20123).
            let readiness = readiness_lane::is_readiness(job);
            if readiness
                && Self::active_readiness_jobs(inner, job_id)
                    >= crate::lab_capacity::READINESS_LANE_SLOTS
            {
                return Ok(false);
            }
            let reserved_gate =
                !readiness && !reserve.is_empty() && crate::lab_capacity::is_gate(&job.job);
            let mut gate_slot = None;
            if reserved_gate {
                // The durable child reservation is the slot: count and reserve
                // under the same transaction, including children re-adopted after restart.
                let active = inner
                    .jobs
                    .values()
                    .filter(|candidate| {
                        candidate.job.id != job_id
                            && !candidate.job.status.is_terminal()
                            && candidate.local_child.is_some()
                            && crate::lab_capacity::is_gate(&candidate.job)
                            && !readiness_lane::is_readiness(candidate)
                    })
                    .collect::<Vec<_>>();
                let slots = crate::lab_capacity::gate_slots(&reserve);
                if active.len() >= slots {
                    return Ok(false);
                }
                gate_slot = (0..slots).find(|slot| {
                    !active.iter().any(|candidate| {
                        candidate
                            .local_child
                            .as_ref()
                            .and_then(|child| child.gate_slot)
                            == Some(*slot)
                    })
                });
                if gate_slot.is_none() {
                    return Ok(false);
                }
            }
            if let Some((_, capacity)) = runner_capacity.filter(|_| !reserved_gate && !readiness) {
                let active = inner.jobs.values().filter(|candidate| {
                    candidate.job.id != job_id
                        && !candidate.job.status.is_terminal()
                        && candidate.local_runner.is_some()
                        && !readiness_lane::is_readiness(candidate)
                        && candidate
                            .local_child
                            .as_ref()
                            .is_some_and(|child| child.gate_slot.is_none())
                });
                if active.count() + active_steps + local_gate_holders >= capacity {
                    return Ok(false);
                }
                // Count and reserve CPU weight under the same transaction, so
                // concurrent shared-lane gates never admit past the runner's CPUs.
                if Self::weighted_gate_wait(inner, job_id, &gate_host, &live_waiters).is_some() {
                    return Ok(false);
                }
            }
            let stored = inner.jobs.get_mut(&job_id).expect("job exists");
            if stored.job.status != JobStatus::Queued {
                return Err(Error::validation_invalid_argument(
                    "status",
                    "local child reservation requires a queued job",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            stored.pending_admission_reason = None;
            stored.local_child = Some(LocalChildExecution {
                reservation_id: reservation_id.clone(),
                reservation_expires_at_ms,
                gate_slot,
                process: None,
            });
            let sequence = self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
            stored.events.push(JobEvent {
                sequence,
                job_id,
                kind: JobEventKind::Progress,
                timestamp_ms: now,
                message: Some(format!(
                    "runner {}: child reserved before spawn",
                    stored
                        .local_runner
                        .as_ref()
                        .map(|runner| runner.runner_id.as_str())
                        .unwrap_or("unknown")
                )),
                data: Some(serde_json::json!({
                    "phase": "child_reserved",
                    "reservation_id": reservation_id,
                    "reservation_expires_at_ms": reservation_expires_at_ms,
                })),
            });
            stored.job.event_count = stored.events.len();
            Ok(true)
        })
    }

    /// Whether this daemon holds a pre-spawn child reservation: a job admitted
    /// to a child slot whose process has not bound yet. A stop waits for these
    /// to settle so an in-place restart does not strand an admitted job
    /// between reservation and spawn (#18063).
    pub(crate) fn has_pending_local_child_spawn(&self) -> bool {
        self.inner
            .lock()
            .expect("job store mutex poisoned")
            .jobs
            .values()
            .any(|stored| {
                stored.job.status == JobStatus::Queued
                    && self.owns(stored)
                    && stored
                        .local_child
                        .as_ref()
                        .is_some_and(|child| child.process.is_none())
            })
    }

    /// Whether this process still runs the local child worker for `job_id`.
    pub(super) fn local_child_worker_is_live(&self, job_id: Uuid) -> bool {
        self.live_local_child_workers
            .lock()
            .expect("live local child workers mutex poisoned")
            .contains(&job_id)
    }

    /// Release a spawned child's reservation after both the worker and the
    /// recorded process identity are gone. A live worker may still harvest a
    /// result after its child exits, so it retains ownership until it leaves.
    pub(crate) fn reconcile_dead_local_children(&self) -> Result<()> {
        let dead = {
            let inner = self.inner.lock().expect("job store mutex poisoned");
            inner
                .jobs
                .values()
                .filter_map(|stored| {
                    let child = stored.local_child.as_ref()?;
                    let id = stored.job.id;
                    (self.owns(stored)
                        && !stored.job.status.is_terminal()
                        && child.process.is_some()
                        && !self.local_child_worker_is_live(id)
                        && matches!(
                            local_child_liveness(child),
                            LocalChildLiveness::Dead | LocalChildLiveness::IdentityMismatch
                        ))
                    .then_some(id)
                })
                .collect::<Vec<_>>()
        };
        for id in dead {
            self.fail(
                id,
                "local child exited without a worker to collect its result",
            )?;
        }
        Ok(())
    }

    /// Terminalize orphaned expired pre-spawn reservations. A PID-bound child
    /// has atomically claimed the reservation and is intentionally left to
    /// normal child liveness recovery, even when the original admission
    /// deadline has passed. A reservation whose worker is still alive in this
    /// daemon is only slow (e.g. durable writes under load), so its lease is
    /// renewed rather than failed; the deadline reaps only reservations whose
    /// worker died or whose daemon generation is gone (#18318).
    pub(crate) fn reconcile_expired_local_child_reservations(&self) -> Result<Vec<Uuid>> {
        self.reconcile_expired_local_child_reservations_at(timestamp_ms())
    }

    pub(crate) fn reconcile_expired_local_child_reservations_at(
        &self,
        now: u64,
    ) -> Result<Vec<Uuid>> {
        let expired_in = |inner: &JobStoreInner| {
            inner
                .jobs
                .values()
                .filter(|stored| {
                    stored.job.status == JobStatus::Queued
                        && self.owns(stored)
                        && stored.local_child.as_ref().is_some_and(|child| {
                            child.process.is_none() && child.reservation_expires_at_ms <= now
                        })
                })
                .map(|stored| stored.job.id)
                .collect::<Vec<_>>()
        };
        // This daemon writes its own reservations, so its view already holds
        // them. With nothing expired, skip the reload-clone-rewrite of the
        // whole shared ledger that a durable transaction costs (#17918).
        if expired_in(&self.inner.lock().expect("job store mutex poisoned")).is_empty() {
            return Ok(Vec::new());
        }
        self.durable_transaction(|inner| {
            let (live, expired): (Vec<_>, Vec<_>) = expired_in(inner)
                .into_iter()
                .partition(|job_id| self.local_child_worker_is_live(*job_id));
            for job_id in &live {
                let child = inner
                    .jobs
                    .get_mut(job_id)
                    .and_then(|stored| stored.local_child.as_mut())
                    .expect("live reservation exists");
                child.reservation_expires_at_ms = child
                    .reservation_expires_at_ms
                    .max(now.saturating_add(LOCAL_CHILD_RESERVATION_LEASE_MS));
            }

            for job_id in &expired {
                let stored = inner.jobs.get_mut(job_id).expect("expired job exists");
                let child = stored
                    .local_child
                    .as_ref()
                    .expect("expired reservation exists");
                let reason = "local child reservation lease expired before spawn";
                stored.job.status = JobStatus::Failed;
                stored.job.updated_at_ms = now;
                stored.job.finished_at_ms = Some(now);
                stored.job.stale_reason = Some(reason.to_string());
                let terminal_result = serde_json::to_value(
                    super::remote_runner::RemoteRunnerPreSpawnFailure::ReservationExpired {
                        status: JobStatus::Failed,
                        retryable: true,
                        reservation_id: child.reservation_id.clone(),
                        reservation_expires_at_ms: child.reservation_expires_at_ms,
                    },
                )?;
                for (kind, message, data) in [
                    (
                        JobEventKind::Error,
                        reason.to_string(),
                        terminal_result.clone(),
                    ),
                    (
                        JobEventKind::Result,
                        "retryable terminal reservation failure".to_string(),
                        terminal_result.clone(),
                    ),
                    (
                        JobEventKind::Status,
                        "job marked failed after local child reservation lease expiry".to_string(),
                        terminal_result,
                    ),
                ] {
                    let sequence = self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
                    stored.events.push(JobEvent {
                        sequence,
                        job_id: *job_id,
                        kind,
                        timestamp_ms: now,
                        message: Some(message),
                        data: Some(data),
                    });
                }
                apply_event_retention(&mut stored.events, self.event_retention_limit());
                stored.job.event_count = stored.events.len();
            }
            Ok(expired)
        })
    }

    pub(crate) fn start_with_reserved_child_identity(
        &self,
        job_id: Uuid,
        pid: u32,
        process_group_id: Option<u32>,
        discriminator: LocalChildStartDiscriminator,
    ) -> Result<Job> {
        self.durable_transaction(|inner| {
        let started = {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            validate_transition(stored.job.status, JobStatus::Running)?;
            let local_child = stored.local_child.as_mut().ok_or_else(|| {
                Error::internal_unexpected("local child spawned without a durable reservation")
            })?;
            local_child.process = Some(LocalChildProcessIdentity {
                pid,
                process_group_id,
                discriminator: discriminator.clone(),
            });
            let now = timestamp_ms();
            stored.job.status = JobStatus::Running;
            stored.job.started_at_ms = Some(now);
            stored.job.updated_at_ms = now;
            let sequence = self.next_event_sequence.fetch_add(2, Ordering::SeqCst) + 1;
            stored.events.push(JobEvent {
                sequence,
                job_id,
                kind: JobEventKind::Progress,
                timestamp_ms: now,
                message: Some("runner child identity persisted".to_string()),
                data: Some(serde_json::json!({ "phase": "spawned", "process": { "root_pid": pid, "process_group_id": process_group_id, "start_discriminator": discriminator } })),
            });
            stored.events.push(JobEvent {
                sequence: sequence + 1,
                job_id,
                kind: JobEventKind::Status,
                timestamp_ms: now,
                message: Some("job started".to_string()),
                data: Some(serde_json::json!({ "status": JobStatus::Running })),
            });
            apply_event_retention(&mut stored.events, self.event_retention_limit());
            stored.job.event_count = stored.events.len();
            stored.job.clone()
        };
        Ok(started)
        })
    }

    pub(super) fn ensure_transition(&self, job_id: Uuid, next_status: JobStatus) -> Result<()> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let stored = self.read_stored_job(&inner, job_id, false)?;
        validate_transition(stored.job.status, next_status)
    }

    pub(super) fn event_retention_limit(&self) -> usize {
        self.persistence
            .as_ref()
            .map(|persistence| persistence.event_retention_limit)
            .unwrap_or(usize::MAX)
    }

    fn local_child_process(&self, job_id: Uuid) -> Result<Option<LocalChildProcessIdentity>> {
        let inner = self.inner.lock().expect("job store mutex poisoned");
        let stored = self.read_stored_job(&inner, job_id, false)?;
        Ok(stored
            .local_child
            .as_ref()
            .and_then(|child| child.process.clone()))
    }
}

/// Stop the isolated group recorded before the job became visible as running.
/// The executor owns reaping its direct child; waiting for the group here also
/// prevents a cancelled job from leaving its descendants available to later work.
pub(super) fn reap_cancelled_local_child(child: Option<&LocalChildProcessIdentity>) -> Result<()> {
    let Some(child) = child else {
        return Ok(());
    };
    let Some(process_group_id) = child.process_group_id else {
        return Ok(());
    };
    if process_group_id != child.pid {
        return Err(Error::internal_unexpected(format!(
            "refuse to reap recorded process group {process_group_id}: expected isolated leader {}",
            child.pid
        )));
    }
    if let Some(expected) = child.discriminator.start_identity() {
        match process::process_identity_state_with_start_identity(child.pid, None, Some(&expected))
        {
            ProcessIdentityState::IdentityMismatch => {
                return Err(Error::internal_unexpected(format!(
                    "refuse to reap reused local child process group {process_group_id}"
                )));
            }
            ProcessIdentityState::Live | ProcessIdentityState::Dead => {}
            ProcessIdentityState::Unverifiable => {
                return Err(Error::internal_unexpected(format!(
                    "cannot verify local child {}/process group {process_group_id} before cancellation",
                    child.pid
                )));
            }
        }
    } else if child.discriminator == LocalChildStartDiscriminator::Unknown {
        return Err(Error::internal_unexpected(format!(
            "cannot verify local child {}/process group {process_group_id}: unrecognized start identity discriminator",
            child.pid
        )));
    }
    crate::process::terminate_isolated_process_group(
        process_group_id,
        LOCAL_CHILD_CANCELLATION_GRACE,
    )?;
    Ok(())
}

impl JobStore {
    /// Append durable evidence after a terminal outcome without changing that
    /// outcome. This is intentionally narrower than `append_event`: terminal
    /// jobs otherwise reject mutable progress and stream events.
    fn append_terminal_evidence(
        &self,
        job_id: Uuid,
        kind: JobEventKind,
        message: Option<String>,
        data: Option<Value>,
    ) -> Result<JobEvent> {
        self.durable_job_transaction(job_id, |inner| {
            let stored = inner
                .jobs
                .get_mut(&job_id)
                .ok_or_else(|| job_not_found(job_id))?;
            if !stored.job.status.is_terminal() {
                return Err(Error::validation_invalid_argument(
                    "status",
                    "terminal evidence requires a terminal job",
                    Some(job_id.to_string()),
                    None,
                ));
            }
            let event = JobEvent {
                sequence: self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1,
                job_id,
                kind,
                timestamp_ms: timestamp_ms(),
                message,
                data,
            };
            stored.events.push(event.clone());
            apply_event_retention(&mut stored.events, self.event_retention_limit());
            stored.job.event_count = stored.events.len();
            stored.job.updated_at_ms = event.timestamp_ms;
            Ok(event)
        })
    }

    pub(super) fn append_event_already_locked(
        &self,
        inner: &mut JobStoreInner,
        job_id: Uuid,
        kind: JobEventKind,
        message: Option<String>,
        data: Option<Value>,
    ) -> Result<JobEvent> {
        let stored = inner
            .jobs
            .get_mut(&job_id)
            .ok_or_else(|| job_not_found(job_id))?;
        if kind != JobEventKind::Status && stored.job.status.is_terminal() {
            return Err(Error::validation_invalid_argument(
                "status",
                format!("cannot append {:?} event to terminal job", kind),
                Some(job_id.to_string()),
                None,
            ));
        }
        let event = JobEvent {
            sequence: self.next_event_sequence.fetch_add(1, Ordering::SeqCst) + 1,
            job_id,
            kind,
            timestamp_ms: timestamp_ms(),
            message,
            data,
        };
        if kind == JobEventKind::Progress && stored.job.status == JobStatus::Queued {
            if let Some(child) = stored
                .local_child
                .as_mut()
                .filter(|child| child.process.is_none())
            {
                child.reservation_expires_at_ms = child.reservation_expires_at_ms.max(
                    event
                        .timestamp_ms
                        .saturating_add(LOCAL_CHILD_RESERVATION_LEASE_MS),
                );
            }
        }
        stored.events.push(event.clone());
        apply_event_retention(&mut stored.events, self.event_retention_limit());
        stored.job.event_count = stored.events.len();
        stored.job.updated_at_ms = event.timestamp_ms;
        Ok(event)
    }
}

fn controller_submission_fingerprint(state: &ControllerJobState) -> String {
    let mut hasher = homeboy_engine_primitives::content_hash::Sha256::default();
    hasher.update(state.job_type.as_bytes());
    hasher.update(state.version.to_be_bytes());
    hasher.update(state.request_digest.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn controller_idempotency_conflict(idempotency_key: &str) -> Error {
    Error::validation_invalid_argument(
        "idempotency_key",
        "controller idempotency key is already bound to a different type, version, or request",
        Some(idempotency_key.to_string()),
        None,
    )
}

pub(crate) enum LocalChildLiveness {
    Live,
    Dead,
    IdentityMismatch,
    Unsupported(String),
}

struct JobExecutionLiveness {
    pid: Option<u32>,
    state: Option<LocalChildLiveness>,
    driver_owned: bool,
}

impl JobExecutionLiveness {
    fn allows_repeat_recovery(&self, has_local_child: bool) -> bool {
        (self.driver_owned
            && matches!(
                self.state,
                Some(LocalChildLiveness::Dead | LocalChildLiveness::IdentityMismatch)
            ))
            || self.driver_supervises_live(has_local_child)
    }

    /// A detached process supervised from its driver's checkpoint outlives
    /// the daemon, unlike a daemon-managed spawn record.
    fn driver_supervises_live(&self, has_local_child: bool) -> bool {
        self.driver_owned
            && !has_local_child
            && matches!(self.state, Some(LocalChildLiveness::Live))
    }
}

fn controller_execution_owner(
    controller: &ControllerJobState,
    driver: Option<&dyn crate::daemon::controller_job_driver::ControllerJobDriver>,
) -> Option<crate::daemon::controller_job_driver::ControllerJobExecutionOwner> {
    use crate::daemon::controller_job_driver::ControllerJobExecutionOwner;
    driver
        .and_then(|driver| {
            driver
                .execution_owner(&controller.request, controller.checkpoint.as_ref())
                .ok()
        })
        .unwrap_or(Some(ControllerJobExecutionOwner::Unavailable))
}

/// One ownership interpretation shared by read-only status and lease recovery.
/// Opaque controller state is interpreted exclusively by its registered driver.
fn stored_job_execution_liveness(
    stored: &StoredJob,
    inspect_local_child: &impl Fn(&LocalChildExecution) -> LocalChildLiveness,
) -> JobExecutionLiveness {
    let owner = stored.controller_job.as_ref().and_then(|controller| {
        let driver =
            crate::daemon::controller_job_driver::driver(&controller.job_type, controller.version)
                .ok();
        controller_execution_owner(controller, driver.as_deref())
    });
    execution_liveness(stored, owner, inspect_local_child)
}

fn execution_liveness(
    stored: &StoredJob,
    owner: Option<crate::daemon::controller_job_driver::ControllerJobExecutionOwner>,
    inspect_local_child: &impl Fn(&LocalChildExecution) -> LocalChildLiveness,
) -> JobExecutionLiveness {
    let local = || match &stored.local_child {
        Some(child) => JobExecutionLiveness {
            pid: child.process.as_ref().map(|process| process.pid),
            state: Some(inspect_local_child(child)),
            driver_owned: false,
        },
        None => JobExecutionLiveness {
            pid: None,
            state: None,
            driver_owned: false,
        },
    };
    if let Some(owner) = owner {
        let (mut pid, observed) = owner.inspect_with_pid();
        let mut state = match observed {
            ProcessIdentityState::Live => LocalChildLiveness::Live,
            ProcessIdentityState::Dead => LocalChildLiveness::Dead,
            ProcessIdentityState::IdentityMismatch => LocalChildLiveness::IdentityMismatch,
            ProcessIdentityState::Unverifiable => LocalChildLiveness::Unsupported(
                "controller execution ownership is unavailable or unverifiable".to_string(),
            ),
        };
        if let Some(child) = &stored.local_child {
            let local_pid = child.process.as_ref().map(|process| process.pid);
            // Existing daemon-spawn records retain their containment proof;
            // observing them never attaches an external launcher as a child.
            state = match (inspect_local_child(child), state) {
                (LocalChildLiveness::Live, _) => {
                    pid = local_pid;
                    LocalChildLiveness::Live
                }
                (_, LocalChildLiveness::Live) => LocalChildLiveness::Live,
                (LocalChildLiveness::Unsupported(evidence), _) => {
                    LocalChildLiveness::Unsupported(evidence)
                }
                (_, unavailable @ LocalChildLiveness::Unsupported(_)) => unavailable,
                (LocalChildLiveness::IdentityMismatch, _)
                | (_, LocalChildLiveness::IdentityMismatch) => LocalChildLiveness::IdentityMismatch,
                _ => LocalChildLiveness::Dead,
            };
            pid = pid.or(local_pid);
        }
        return JobExecutionLiveness {
            pid,
            state: Some(state),
            driver_owned: true,
        };
    }
    local()
}

fn local_child_liveness(child: &LocalChildExecution) -> LocalChildLiveness {
    local_child_liveness_with_root(child, None)
}

fn local_child_liveness_with_root(
    child: &LocalChildExecution,
    root: Option<ProcessIdentityState>,
) -> LocalChildLiveness {
    if let Some(child) = &child.process {
        if let Some(expected) = child.discriminator.start_identity() {
            match root.unwrap_or_else(|| {
                process::process_identity_state_with_start_identity(
                    child.pid,
                    None,
                    Some(&expected),
                )
            }) {
                ProcessIdentityState::Live => return LocalChildLiveness::Live,
                ProcessIdentityState::IdentityMismatch => {
                    return LocalChildLiveness::IdentityMismatch
                }
                ProcessIdentityState::Dead => {}
                ProcessIdentityState::Unverifiable => {
                    return LocalChildLiveness::Unsupported(format!(
                        "cannot verify recorded start identity for PID {}",
                        child.pid
                    ))
                }
            }
        } else if homeboy_engine_primitives::command::process_is_running(child.pid) {
            let evidence = match &child.discriminator {
                LocalChildStartDiscriminator::Unsupported { evidence } => evidence.as_str(),
                _ => "unrecognized process start identity discriminator",
            };
            return LocalChildLiveness::Unsupported(format!(
                "{evidence}; PID {} still exists and Homeboy cannot verify ownership",
                child.pid
            ));
        }
        // Only an absent/exited root can fall back to checking for surviving
        // descendants. A mismatched root may lead an entirely different group.
        if let Some(pgid) = child.process_group_id {
            return match homeboy_engine_primitives::command::process_group_is_running(pgid) {
                Ok(true) => LocalChildLiveness::Live,
                Ok(false) => LocalChildLiveness::Dead,
                Err(evidence) => LocalChildLiveness::Unsupported(evidence),
            };
        }
        return LocalChildLiveness::Dead;
    }
    LocalChildLiveness::Unsupported(format!(
        "durable spawn reservation `{}` has no persisted PID; Homeboy will not infer child ownership from ambient processes",
        child.reservation_id
    ))
}

#[derive(Clone)]
pub struct RecoveredTerminalJob {
    status: JobStatus,
    terminal_result: Value,
    run_id: String,
    artifacts: Vec<JobArtifactMetadata>,
}

impl RecoveredTerminalJob {
    /// Construct a recovered terminal job. Used by the agent-task terminal
    /// recovery provider to build this core type from a durable run's result.
    pub fn new(
        status: JobStatus,
        terminal_result: Value,
        run_id: String,
        artifacts: Vec<JobArtifactMetadata>,
    ) -> Self {
        Self {
            status,
            terminal_result,
            run_id,
            artifacts,
        }
    }
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) enum LinkedDurableRunResolution {
    None,
    Active(String),
    Unresolved(String),
}

#[cfg(test)]
impl RecoveredTerminalJob {
    pub(super) fn test_result(
        status: JobStatus,
        run_id: &str,
        terminal_result: Value,
        artifacts: Vec<JobArtifactMetadata>,
    ) -> Self {
        Self {
            status,
            terminal_result,
            run_id: run_id.to_string(),
            artifacts,
        }
    }
}

/// The controller-minted `durable_run_id` a stored job was enqueued for, from
/// whichever runner-lifecycle carries it (remote-runner request, local-runner
/// direct-daemon offload, or a driver-declared controller-job linkage).
fn stored_job_durable_run_id(stored: &StoredJob) -> Option<String> {
    stored
        .remote_runner
        .as_ref()
        .and_then(|remote| remote.envelope.lifecycle.as_ref())
        .or_else(|| {
            stored
                .local_runner
                .as_ref()
                .and_then(|local| local.lifecycle.as_ref())
        })
        .and_then(|lifecycle| lifecycle.durable_run_id.clone())
        .or_else(|| {
            stored
                .controller_job
                .as_ref()
                .and_then(|controller| controller.linked_durable_run_id.as_deref())
                .map(str::trim)
                .map(str::to_string)
        })
        .filter(|run_id| !run_id.trim().is_empty())
}

/// A remote runner workload records its agent-task run ID in a typed execution
/// envelope, and a controller job declares its linked durable run at
/// admission. That durable run is authoritative once the owning execution
/// cannot be observed in process.
fn recovered_terminal_agent_task_result(stored: &StoredJob) -> Option<RecoveredTerminalJob> {
    // Extract the durable agent-task run id from the (opaque) workload or the
    // driver-declared controller linkage; the agent-task terminal-recovery
    // hook resolves it into a recovered job so the job store does not depend
    // on the agent-task subsystem.
    let run_id = stored
        .remote_runner
        .as_ref()
        .and_then(|remote| {
            lab_runner_workload_from_execution_envelope(&remote.envelope)
                .ok()
                .flatten()
        })
        .and_then(|workload| workload.agent_task)
        .map(|agent_task| agent_task.run_id.trim().to_string())
        .or_else(|| {
            stored
                .controller_job
                .as_ref()
                .and_then(|controller| controller.linked_durable_run_id.as_deref())
                .map(str::trim)
                .map(str::to_string)
        })
        .filter(|run_id| !run_id.is_empty())?;
    super::agent_task_terminal_recovery::recovered_terminal_agent_task_job(&run_id)
}

/// Durable terminal evidence for one active job: either its own event log
/// already recorded a terminal result, or its linked durable run terminalized.
/// Both prove no workload remains without inspecting or altering live
/// children, so replacement gates may reconcile on them without an operator
/// attestation.
fn recovered_terminal_agent_task_evidence(stored: &StoredJob) -> Option<RecoveredTerminalJob> {
    if let Some((status, exit_code)) = recovered_terminal_from_result(&stored.events) {
        let terminal_result = stored
            .events
            .iter()
            .rev()
            .find(|event| event.kind == JobEventKind::Result)
            .and_then(|event| event.data.clone())
            .unwrap_or_else(|| serde_json::json!({ "status": status, "exit_code": exit_code }));
        return Some(RecoveredTerminalJob::new(
            status,
            terminal_result,
            stored_job_durable_run_id(stored).unwrap_or_else(|| stored.job.id.to_string()),
            Vec::new(),
        ));
    }
    recovered_terminal_agent_task_result(stored)
}

impl JobHandle {
    pub fn job_id(&self) -> Uuid {
        self.job_id
    }

    /// The store this job lives in, for controller drivers that submit
    /// children of their own.
    pub(crate) fn store(&self) -> &JobStore {
        &self.store
    }

    pub fn is_cancelled(&self) -> bool {
        self.store
            .get(self.job_id)
            .map(|job| job.status == JobStatus::Cancelled)
            .unwrap_or(true)
            || self.store.controller_cancellation_requested(self.job_id)
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.store
            .get(self.job_id)
            .is_ok_and(|job| job.status.is_terminal())
    }

    pub(crate) fn completion_pending(&self) -> bool {
        self.store
            .controller_completion_pending(self.job_id)
            .unwrap_or(false)
    }

    pub(crate) fn record_controller_prepared(&self, prepared: Value) -> Result<()> {
        self.store.record_controller_prepared(self.job_id, prepared)
    }

    pub(crate) fn complete_controller_cancellation(&self) -> Result<Job> {
        self.store.complete_controller_cancellation(self.job_id)
    }

    pub(crate) fn complete_controller_success(&self, result: Value) -> Result<Job> {
        self.store.complete_controller_success(self.job_id, result)
    }

    pub(crate) fn fail_controller_cancellation(&self, message: String, data: Value) -> Result<Job> {
        self.store
            .fail_controller_cancellation(self.job_id, message, data)
    }

    pub(crate) fn fail_controller_error(&self, message: String, data: Value) -> Result<Job> {
        self.store.fail_controller_error(self.job_id, message, data)
    }

    pub(crate) fn local_child_reservation_id(&self) -> Result<String> {
        let inner = self.store.inner.lock().expect("job store mutex poisoned");
        inner
            .jobs
            .get(&self.job_id)
            .and_then(|stored| stored.local_child.as_ref())
            .map(|child| child.reservation_id.clone())
            .ok_or_else(|| Error::internal_unexpected("local child reservation is missing"))
    }

    /// Whether the parent daemon has reserved this exact child but not yet
    /// durably recorded its process identity and running state. The child is
    /// spawned before that commit, so a fast child can read the store first.
    /// Any mismatch or terminal state is not pending and must fail closed.
    pub(crate) fn local_child_identity_pending(
        &self,
        reservation_id: &str,
        runner_id: &str,
    ) -> bool {
        let inner = self.store.inner.lock().expect("job store mutex poisoned");
        let Some(stored) = inner.jobs.get(&self.job_id) else {
            return false;
        };
        let (Some(local_runner), Some(local_child)) =
            (stored.local_runner.as_ref(), stored.local_child.as_ref())
        else {
            return false;
        };
        !stored.job.status.is_terminal()
            && local_child.reservation_id == reservation_id
            && local_runner.runner_id == runner_id
            && (stored.job.status != JobStatus::Running || local_child.process.is_none())
    }

    pub(crate) fn accepted_local_child_execution_context(
        &self,
        reservation_id: &str,
        runner_id: &str,
        context_id: &str,
    ) -> Result<Value> {
        let inner = self.store.inner.lock().expect("job store mutex poisoned");
        let stored = inner
            .jobs
            .get(&self.job_id)
            .ok_or_else(|| job_not_found(self.job_id))?;
        let local_runner = stored.local_runner.as_ref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "runner_execution_context",
                "daemon job has no local runner authority",
                Some(self.job_id.to_string()),
                None,
            )
        })?;
        let local_child = stored.local_child.as_ref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "runner_execution_context",
                "daemon job has no local child reservation",
                Some(self.job_id.to_string()),
                None,
            )
        })?;
        if stored.job.status != JobStatus::Running
            || local_child.process.is_none()
            || local_child.reservation_id != reservation_id
            || local_runner.runner_id != runner_id
        {
            return Err(Error::validation_invalid_argument(
                "runner_execution_context",
                "daemon job does not match the running local child authority",
                Some(self.job_id.to_string()),
                None,
            ));
        }
        let evidence = stored
            .events
            .iter()
            .rev()
            .filter_map(|event| event.data.as_ref())
            .filter(|data| {
                data.get("phase").and_then(Value::as_str)
                    == Some("runner_job_execution_context_verified")
            })
            .filter_map(|data| data.get("execution_context"))
            .find(|evidence| {
                evidence
                    .get("context")
                    .and_then(|context| context.get("id"))
                    .and_then(Value::as_str)
                    == Some(context_id)
            })
            .cloned()
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "runner_execution_context",
                    "daemon job has no matching verified execution context",
                    Some(context_id.to_string()),
                    None,
                )
            })?;
        if evidence
            .get("context")
            .and_then(|context| context.get("controller_run_id"))
            .and_then(Value::as_str)
            != stored_job_durable_run_id(stored).as_deref()
        {
            return Err(Error::validation_invalid_argument(
                "runner_execution_context",
                "daemon job execution context does not match its durable run identity",
                Some(self.job_id.to_string()),
                None,
            ));
        }
        Ok(evidence)
    }

    pub(crate) fn start_with_reserved_child_identity(
        &self,
        pid: u32,
        process_group_id: Option<u32>,
        discriminator: LocalChildStartDiscriminator,
    ) -> Result<Job> {
        self.store.start_with_reserved_child_identity(
            self.job_id,
            pid,
            process_group_id,
            discriminator,
        )
    }

    pub(crate) fn stdout(&self, message: impl Into<String>) -> Result<JobEvent> {
        self.store.append_event(
            self.job_id,
            JobEventKind::Stdout,
            Some(message.into()),
            None,
        )
    }

    pub(crate) fn stderr(&self, message: impl Into<String>) -> Result<JobEvent> {
        self.store.append_event(
            self.job_id,
            JobEventKind::Stderr,
            Some(message.into()),
            None,
        )
    }

    pub fn progress(&self, data: Value) -> Result<JobEvent> {
        self.store
            .append_event(self.job_id, JobEventKind::Progress, None, Some(data))
    }

    pub fn result(&self, data: Value) -> Result<JobEvent> {
        self.store
            .append_event(self.job_id, JobEventKind::Result, None, Some(data))
    }
}

#[cfg(test)]
mod local_child_tests {
    use super::*;

    #[test]
    fn local_child_reservation_persists_before_running_visibility() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let store = JobStore::open(&path).expect("open durable store");
        let job = store.create("runner.exec");

        store
            .reserve_local_child_at_with_runner_capacity(job.id, timestamp_ms(), None)
            .map(|_| ())
            .expect("reserve child");
        let queued = JobStore::open_without_reconciliation(&path).expect("read reservation");
        assert_eq!(
            queued.get(job.id).expect("queued job").status,
            JobStatus::Queued
        );
        assert!(queued
            .inner
            .lock()
            .expect("store")
            .jobs
            .get(&job.id)
            .and_then(|stored| stored.local_child.as_ref())
            .is_some());

        store
            .start_with_reserved_child_identity(
                job.id,
                4242,
                None,
                LocalChildStartDiscriminator::LinuxProcStatStarttimeTicks { ticks: 1 },
            )
            .expect("bind child identity");
        let running = JobStore::open_without_reconciliation(&path).expect("read running");
        assert_eq!(
            running.get(job.id).expect("running job").status,
            JobStatus::Running
        );
        assert!(
            running
                .inner
                .lock()
                .expect("store")
                .jobs
                .get(&job.id)
                .and_then(|stored| stored.local_child.as_ref())
                .and_then(|child| child.process.as_ref())
                .expect("persisted child identity")
                .process_group_id
                .is_none(),
            "records serialized before process-group identity remain readable"
        );
    }

    #[test]
    fn legacy_linux_child_discriminator_decodes_as_a_start_identity() {
        let discriminator: LocalChildStartDiscriminator =
            serde_json::from_value(serde_json::json!({
                "kind": "linux_proc_stat_starttime_ticks",
                "ticks": 42,
            }))
            .expect("read legacy Linux child discriminator");
        assert_eq!(
            discriminator.start_identity(),
            Some(ProcessStartIdentity::Linux {
                starttime_ticks: 42
            })
        );
    }

    #[test]
    fn unknown_child_discriminator_does_not_block_reopening_the_ledger() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let store = JobStore::open_without_reconciliation(&path).expect("open store");
        let job = store.create("runner.exec");
        let unrelated = store.create("other-job");
        let pid = std::process::id();
        store
            .reserve_local_child_at_with_runner_capacity(job.id, timestamp_ms(), None)
            .expect("reserve child");
        store
            .start_with_reserved_child_identity(
                job.id,
                pid,
                None,
                LocalChildStartDiscriminator::LinuxProcStatStarttimeTicks { ticks: 42 },
            )
            .expect("record child");
        drop(store);

        let connection = rusqlite::Connection::open(&path).expect("open ledger");
        let updated = connection
            .execute(
                "UPDATE daemon_jobs
                 SET body = json_set(body, '$.local_child.process.discriminator', json(?1))
                 WHERE job_id = ?2",
                [
                    r#"{"kind":"future_identity","identity":{"ticks":42}}"#.to_string(),
                    job.id.to_string(),
                ],
            )
            .expect("write newer job row");
        assert_eq!(updated, 1);
        drop(connection);

        let reopened = JobStore::open_without_reconciliation(&path).expect("reopen newer ledger");
        assert_eq!(
            reopened.get(unrelated.id).unwrap().status,
            JobStatus::Queued
        );
        assert_eq!(reopened.get(job.id).unwrap().status, JobStatus::Running);
        let recovery = reopened
            .active_daemon_job_recovery_evidence(None)
            .into_iter()
            .find(|entry| entry.job_id == job.id)
            .expect("running job recovery evidence");
        assert_eq!(
            recovery.disposition,
            crate::api_jobs::DaemonActiveJobRecoveryDisposition::BlockingAmbiguous
        );
        let mut child = reopened.local_child_process(job.id).unwrap().unwrap();
        // Use an invalid signal target so a regression cannot signal a real group.
        child.pid = u32::MAX;
        child.process_group_id = Some(child.pid);
        let error = reap_cancelled_local_child(Some(&child)).unwrap_err();
        assert!(error.message.contains("unrecognized start identity"));
    }

    #[test]
    fn linux_child_discriminator_is_written_in_the_legacy_format() {
        // The reader still accepts the portable Linux records written before this fix.
        let portable: LocalChildStartDiscriminator = serde_json::from_value(serde_json::json!({
            "kind": "process_start_identity",
            "identity": { "platform": "linux", "starttime_ticks": 42 },
        }))
        .unwrap();
        let discriminator = LocalChildStartDiscriminator::from(portable.start_identity().unwrap());
        assert_eq!(
            serde_json::to_value(discriminator).unwrap(),
            serde_json::json!({ "kind": "linux_proc_stat_starttime_ticks", "ticks": 42 }),
        );
    }

    #[test]
    fn pre_spawn_progress_renews_the_reservation_until_the_worker_goes_silent() {
        // Lab, 2026-11-17: under load each durable progress write took 15-50s,
        // so a live worker crossed the fixed 60s lease before spawning and the
        // reaper failed its gate as `local child reservation lease expired`.
        let store = JobStore::default();
        let job = store.create("runner.exec");
        let reserved_at = timestamp_ms() - 50_000;
        store
            .reserve_local_child_at_with_runner_capacity(job.id, reserved_at, None)
            .map(|_| ())
            .expect("reserve child");
        let progress = store
            .append_event(
                job.id,
                JobEventKind::Progress,
                None,
                Some(serde_json::json!({ "phase": "local_child_worker_started" })),
            )
            .expect("record pre-spawn progress");
        let renewed_until = progress.timestamp_ms + LOCAL_CHILD_RESERVATION_LEASE_MS;

        assert!(store
            .reconcile_expired_local_child_reservations_at(
                reserved_at + LOCAL_CHILD_RESERVATION_LEASE_MS + 1
            )
            .expect("reconcile advancing worker")
            .is_empty());
        assert_eq!(store.get(job.id).expect("job").status, JobStatus::Queued);

        assert_eq!(
            store
                .reconcile_expired_local_child_reservations_at(renewed_until)
                .expect("reconcile silent worker"),
            vec![job.id]
        );
        assert_eq!(store.get(job.id).expect("job").status, JobStatus::Failed);
    }

    #[test]
    fn live_worker_renews_its_reservation_and_a_dead_worker_expires() {
        // #18318: expiry follows worker liveness. A live worker is renewed no
        // matter how long it prepares; once it is gone the deadline reaps it.
        let store = JobStore::default();
        let job = store.create("runner.exec");
        let reserved_at = timestamp_ms();
        store
            .reserve_local_child_at_with_runner_capacity(job.id, reserved_at, None)
            .map(|_| ())
            .expect("reserve child");
        let worker = LocalChildWorkerLiveness::register(&store, job.id);
        let reservation_expiry = |store: &JobStore| {
            store
                .inner
                .lock()
                .expect("store")
                .jobs
                .get(&job.id)
                .and_then(|stored| stored.local_child.as_ref())
                .expect("reservation")
                .reservation_expires_at_ms
        };

        let late = reserved_at + 5 * LOCAL_CHILD_RESERVATION_LEASE_MS;
        assert!(store
            .reconcile_expired_local_child_reservations_at(late)
            .expect("reconcile live worker")
            .is_empty());
        assert_eq!(store.get(job.id).expect("job").status, JobStatus::Queued);
        assert_eq!(
            reservation_expiry(&store),
            late + LOCAL_CHILD_RESERVATION_LEASE_MS,
            "the durable deadline is renewed for readers like the child identity wait"
        );

        drop(worker);
        assert!(!store.local_child_worker_is_live(job.id));
        assert_eq!(
            store
                .reconcile_expired_local_child_reservations_at(
                    late + LOCAL_CHILD_RESERVATION_LEASE_MS
                )
                .expect("reconcile dead worker"),
            vec![job.id]
        );
        assert_eq!(store.get(job.id).expect("job").status, JobStatus::Failed);
    }

    /// #20092: a spawned child that died with no worker to harvest it held its
    /// Lab slot for hours. The reconciler releases it once both are gone.
    #[test]
    fn dead_child_without_a_worker_releases_its_slot() {
        let spawn = |store: &JobStore, pid: u32| {
            let job = store.create("runner.exec");
            store
                .reserve_local_child_at_with_runner_capacity(job.id, timestamp_ms(), None)
                .map(|_| ())
                .expect("reserve child");
            store
                .start_with_reserved_child_identity(
                    job.id,
                    pid,
                    None,
                    LocalChildStartDiscriminator::Unsupported {
                        evidence: "fixture".to_string(),
                    },
                )
                .expect("bind child identity");
            job.id
        };
        let store = JobStore::default();
        let live_child = spawn(&store, std::process::id());
        let dead_child = spawn(&store, u32::MAX);
        let harvesting = spawn(&store, u32::MAX);
        let worker = LocalChildWorkerLiveness::register(&store, harvesting);

        store
            .reconcile_dead_local_children()
            .expect("reconcile dead children");
        assert_eq!(
            store.get(live_child).expect("job").status,
            JobStatus::Running
        );
        assert_eq!(
            store.get(dead_child).expect("job").status,
            JobStatus::Failed
        );
        assert_eq!(
            store.get(harvesting).expect("job").status,
            JobStatus::Running,
            "a live worker may still collect the exited child's result"
        );

        drop(worker);
        store
            .reconcile_dead_local_children()
            .expect("reconcile after worker exit");
        assert_eq!(
            store.get(harvesting).expect("job").status,
            JobStatus::Failed
        );
    }

    #[test]
    fn unsupported_identity_is_terminalized_without_signaling_the_pid() {
        for (pid, pid_alive) in [(std::process::id(), true), (u32::MAX, false)] {
            let store = JobStore::default().with_daemon_lease("dead-lease".to_string());
            let job = store.create("runner.exec");
            store
                .reserve_local_child_at_with_runner_capacity(job.id, timestamp_ms(), None)
                .map(|_| ())
                .expect("reserve child");
            store
                .start_with_reserved_child_identity(
                    job.id,
                    pid,
                    None,
                    LocalChildStartDiscriminator::Unsupported {
                        evidence: "fixture unsupported platform discriminator".to_string(),
                    },
                )
                .expect("persist unsupported identity");

            let first = store
                .reconcile_dead_generation_jobs("successor-lease")
                .expect("first recovery");
            assert_eq!(first.terminalized_count(), 1);
            let failed = store.get(job.id).expect("job");
            assert_eq!(failed.status, JobStatus::Failed);
            if pid_alive {
                assert!(failed
                    .stale_reason
                    .unwrap()
                    .contains("identity could not be verified"));
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn pid_reuse_mismatch_does_not_protect_the_new_process() {
        let store = JobStore::default().with_daemon_lease("dead-lease".to_string());
        let job = store.create("runner.exec");
        store
            .reserve_local_child_at_with_runner_capacity(job.id, timestamp_ms(), None)
            .map(|_| ())
            .expect("reserve child");
        let actual = process::process_start_identity(std::process::id())
            .expect("read current start identity")
            .expect("current process exists");
        let mut mismatched = actual;
        match &mut mismatched {
            ProcessStartIdentity::Linux { starttime_ticks } => *starttime_ticks += 1,
            ProcessStartIdentity::Macos {
                start_microseconds, ..
            } => *start_microseconds ^= 1,
        }
        store
            .start_with_reserved_child_identity(
                job.id,
                std::process::id(),
                None,
                LocalChildStartDiscriminator::ProcessStartIdentity {
                    identity: mismatched,
                },
            )
            .expect("record mismatched identity");

        assert!(!store.active_runner_jobs()[0].re_adoptable);
        assert!(store.adopt_runner_exec_job(job.id).is_err());
        store
            .reconcile_dead_generation_jobs("successor-lease")
            .expect("reconcile PID reuse mismatch");
        assert_eq!(store.get(job.id).expect("job").status, JobStatus::Failed);
        assert!(homeboy_engine_primitives::command::process_is_running(
            std::process::id()
        ));
    }
}
