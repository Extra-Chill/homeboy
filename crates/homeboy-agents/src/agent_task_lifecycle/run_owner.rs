//! Store run custody once and observe owners in one place.
//!
//! A run's process and daemon-job custody is typed [`StoredRunOwner`]s on its record, at most
//! one per role; handing a role on replaces its owner instead of adding a key.
//! Missing evidence is not proof of death; callers decide whether uncertainty
//! fences a phase or permits a deadline fallback.
use std::collections::BTreeSet;

use homeboy_core::process::{ProcessIdentityState, ProcessStartIdentity};
use uuid::Uuid;

use super::{AgentTaskRunRecord, ExecutionStepProcess, ExecutionSupervisor};

/// Public diagnostic property, never a source of run custody.
pub(crate) const OWNER_PID_DETAIL: &str = "owner_pid";

/// Durable identity of a local process.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProcessOwner {
    pub pid: u32,
    pub start_identity: Option<ProcessStartIdentity>,
    /// The host boot the owner was recorded under. An owner from an earlier
    /// boot is dead whatever process now holds its PID (#20091).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

impl ProcessOwner {
    /// This process, with the start identity that survives PID reuse.
    pub(crate) fn current() -> Self {
        Self::of(std::process::id())
    }

    /// `pid`, with its current start identity when observable.
    fn of(pid: u32) -> Self {
        let start_identity = homeboy_core::process::process_start_identity(pid)
            .ok()
            .flatten();
        Self {
            pid,
            start_identity,
            boot_id: homeboy_core::process::boot_id(),
        }
    }

    pub(crate) fn liveness(&self) -> OwnerLiveness {
        self.observation().into()
    }

    pub(crate) fn observation(&self) -> ProcessIdentityState {
        homeboy_core::process::recorded_process_identity_state(
            self.pid,
            self.start_identity.as_ref(),
            self.boot_id.as_deref(),
        )
    }
}

/// What the stored run owner is doing with the run it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOwnerRole {
    /// The process executing the run (local Cook worker or runner exec).
    Runner,
    /// The process promoting the run's candidate (gates, publication).
    Promotion,
    /// The process at the local provider boundary: the reserving Cook worker
    /// until the provider subprocess is bound. It runs alongside the runner,
    /// which still harvests the result after the provider exits.
    Provider,
    /// The controller executing replacement gates (`verify-replacement`,
    /// `recover --regate`). Its start fence outlives a promotion owner.
    ReplacementGate,
    /// The adoption controller, distinct from its cancellable gate process group.
    CandidateAdoption,
    /// A recovery step on a terminal attempt, fenced by its execution intent.
    RecoveryStep,
    /// The interrupted step associated with the current runtime deferral.
    RuntimeAdmission,
    /// The daemon consumer of pending continuation work, not its process claim.
    ContinuationScheduler,
    /// A reservation before a Lab runner accepts the handoff.
    LabAdmission,
}

/// Stored custody of a run in one role (#19767). A handoff replaces
/// the role's owner; no metadata key records who holds the run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredRunOwner {
    pub role: RunOwnerRole,
    #[serde(flatten)]
    identity: StoredOwnerIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum StoredOwnerIdentity {
    Process(ProcessOwner),
    Job(DaemonJobOwner),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DaemonJobOwner {
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<u64>,
    /// The execution intent (recovery) or runner installation (Lab).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl DaemonJobOwner {
    pub(crate) fn new(job_id: impl Into<String>) -> Self {
        Self {
            job_id: job_id.into(),
            lease_id: None,
            lease_expires_at_ms: None,
            scope: None,
        }
    }
}

impl StoredRunOwner {
    pub(crate) fn job(role: RunOwnerRole, job: DaemonJobOwner) -> Self {
        Self {
            role,
            identity: StoredOwnerIdentity::Job(job),
        }
    }

    pub fn job_owner(&self) -> Option<&DaemonJobOwner> {
        match &self.identity {
            StoredOwnerIdentity::Job(job) => Some(job),
            _ => None,
        }
    }

    pub fn process_owner(&self) -> Option<&ProcessOwner> {
        match &self.identity {
            StoredOwnerIdentity::Process(process) => Some(process),
            _ => None,
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.process_owner().map(|process| process.pid)
    }

    /// Custody held by this process in `role`.
    pub(crate) fn current_process(role: RunOwnerRole) -> Self {
        Self::process(role, std::process::id())
    }

    /// Custody held by `pid` in `role`, with its current start identity.
    pub(crate) fn process(role: RunOwnerRole, pid: u32) -> Self {
        let process = ProcessOwner::of(pid);
        Self {
            role,
            identity: StoredOwnerIdentity::Process(process),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(
        role: RunOwnerRole,
        pid: u32,
        start_identity: Option<ProcessStartIdentity>,
    ) -> Self {
        Self {
            role,
            identity: StoredOwnerIdentity::Process(ProcessOwner {
                pid,
                start_identity,
                boot_id: None,
            }),
        }
    }

    /// This process in `role`, as if recorded under an earlier host boot: its
    /// PID and start identity match a live process, its boot does not.
    #[cfg(test)]
    pub(crate) fn current_process_on_previous_boot_for_test(role: RunOwnerRole) -> Self {
        Self {
            role,
            identity: StoredOwnerIdentity::Process(ProcessOwner {
                boot_id: Some("previous-boot".to_string()),
                ..ProcessOwner::current()
            }),
        }
    }

    pub(crate) fn liveness(&self) -> OwnerLiveness {
        self.process_owner()
            .map_or(OwnerLiveness::Unverifiable, ProcessOwner::liveness)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerLiveness {
    Live,
    Dead,
    Unverifiable,
}

impl From<ProcessIdentityState> for OwnerLiveness {
    fn from(state: ProcessIdentityState) -> Self {
        match state {
            ProcessIdentityState::Live => Self::Live,
            ProcessIdentityState::Dead | ProcessIdentityState::IdentityMismatch => Self::Dead,
            ProcessIdentityState::Unverifiable => Self::Unverifiable,
        }
    }
}

impl From<homeboy_core::api_jobs::JobStatus> for OwnerLiveness {
    fn from(status: homeboy_core::api_jobs::JobStatus) -> Self {
        if status.is_terminal() {
            Self::Dead
        } else {
            Self::Live
        }
    }
}

impl DaemonJobOwner {
    /// The job's liveness in `ledger`, which a caller opens once per pass
    /// (see [`super::AgentTaskLifecycleStore::job_ledger`]). No ledger is
    /// unverifiable evidence.
    pub(crate) fn ledger_liveness(
        &self,
        ledger: Option<&homeboy_core::api_jobs::JobLedgerReader>,
    ) -> OwnerLiveness {
        let status = self.job_id.parse().ok().and_then(|id| {
            let job = ledger?.job(id).ok()??;
            self.lease_id
                .as_ref()
                .is_none_or(|lease| job.daemon_lease_id.as_ref() == Some(lease))
                .then_some(job.status)
        });
        status.map_or(OwnerLiveness::Unverifiable, OwnerLiveness::from)
    }

    pub(crate) fn controller_liveness(&self) -> homeboy_core::Result<OwnerLiveness> {
        let client =
            homeboy_core::daemon::LocalControllerJobClient::connect_existing_job(&self.job_id)?;
        Ok(client.status(&self.job_id)?.status.into())
    }
}

/// An unavailable daemon or store is distinct from a successful snapshot
/// containing no live supervisor for a job.
#[derive(Default)]
pub(crate) struct SupervisorJobs {
    live: Option<BTreeSet<Uuid>>,
    /// The daemon generation serving now and its job ledger, which decide
    /// whether a controller job's own generation is gone.
    daemon: Option<(
        homeboy_core::daemon::DaemonStatus,
        homeboy_core::api_jobs::JobLedgerReader,
    )>,
}

impl SupervisorJobs {
    #[cfg(test)]
    pub(crate) fn observed(live: impl IntoIterator<Item = Uuid>) -> Self {
        Self {
            live: Some(live.into_iter().collect()),
            daemon: None,
        }
    }

    /// The staging controller job that owns `record`'s pre-provider phase,
    /// when the daemon generation that ran it is gone. Its in-process
    /// controller died with that daemon, so no heartbeat the record still
    /// carries proves anything is advancing it.
    pub(crate) fn orphaned_controller_job(
        &self,
        record: &AgentTaskRunRecord,
    ) -> Option<homeboy_core::daemon::OrphanedDaemonJob> {
        let (status, ledger) = self.daemon.as_ref()?;
        if record.state().is_terminal() || !record.is_controller_pre_provider_phase() {
            return None;
        }
        let job_id = Uuid::parse_str(record.lab_staging_controller_job_id()?).ok()?;
        match status.job_ownership(ledger, job_id) {
            homeboy_core::daemon::DaemonJobOwnership::Orphaned(orphaned) => Some(*orphaned),
            _ => None,
        }
    }

    /// Supervisor evidence of the daemon serving `store`'s roots.
    pub(crate) fn read_in_store(store: &super::AgentTaskLifecycleStore) -> Self {
        let jobs_path = store.observation_db_path();
        Self::read_at(
            homeboy_core::daemon::read_status_at_paths(
                homeboy_core::paths::daemon_state_file_in_root(store.roots().config()),
                jobs_path.clone(),
            ),
            Ok(jobs_path),
        )
    }

    pub(crate) fn has_live_supervisor(&self, record: &AgentTaskRunRecord) -> bool {
        matches!(record.execution_supervisor(), Some(ExecutionSupervisor::Supervising { job_id, job_type, .. })
            if job_type == homeboy_core::daemon::step_job::STEP_JOB_TYPE
                && Uuid::parse_str(job_id).ok().is_some_and(|id| self.live.as_ref().is_some_and(|live| live.contains(&id))))
    }

    pub(crate) fn read() -> Self {
        Self::read_at(
            homeboy_core::daemon::read_status(),
            homeboy_core::paths::observation_db(),
        )
    }

    pub(crate) fn read_at(
        status: homeboy_core::Result<homeboy_core::daemon::DaemonStatus>,
        path: homeboy_core::Result<std::path::PathBuf>,
    ) -> Self {
        use homeboy_core::api_jobs::{JobLedgerReader, JobStatus, JobStore};
        let status = status.ok();
        let daemon = status.clone().zip(
            path.as_ref()
                .ok()
                .and_then(|path| JobLedgerReader::open(path).ok()),
        );
        let lease = status
            .filter(|daemon| daemon.reachable && daemon.fresh)
            .and_then(|daemon| daemon.state.map(|state| state.lease_id));
        let store = path
            .ok()
            .and_then(|path| JobStore::open_without_reconciliation(path).ok());
        let operation = ["controller.", homeboy_core::daemon::step_job::STEP_JOB_TYPE].concat();
        Self {
            live: lease.zip(store).map(|(lease, store)| {
                store
                    .list()
                    .into_iter()
                    .filter(|job| {
                        job.operation == operation
                            && job.daemon_lease_id.as_deref() == Some(lease.as_str())
                            && matches!(job.status, JobStatus::Queued | JobStatus::Running)
                    })
                    .map(|job| job.id)
                    .collect()
            }),
            daemon,
        }
    }
}

impl From<&ExecutionStepProcess> for ProcessOwner {
    fn from(step: &ExecutionStepProcess) -> Self {
        Self {
            pid: step.pid,
            start_identity: step.process_start_identity.clone(),
            boot_id: None,
        }
    }
}

pub(crate) fn has_live_execution_step_owner(record: &AgentTaskRunRecord) -> bool {
    use homeboy_lifecycle_contract::RunExecutionState;
    let scheduling = &record.metadata["execution_scheduling"];
    if !scheduling["current_intent_id"].is_string()
        || record.lifecycle.execution.state == RunExecutionState::Cancelled
    {
        return false;
    }
    if record.lifecycle.execution.state == RunExecutionState::Queued {
        return true;
    }
    record.current_execution_step_process().is_some_and(|step| {
        step.job_id.is_some()
            && (step.process_start_identity.is_none()
                || ProcessOwner::from(step).liveness() != OwnerLiveness::Dead)
    })
}

/// The live stored owner's PID while it holds the run in `role`.
pub(crate) fn live_run_owner_pid(record: &AgentTaskRunRecord, role: RunOwnerRole) -> Option<u32> {
    record
        .run_owner(role)
        .filter(|owner| owner.liveness() == OwnerLiveness::Live)
        .and_then(StoredRunOwner::pid)
}

/// The stored runner takes precedence; cancellation requires exact start evidence.
pub(crate) fn local_cancellable_owner(
    record: &AgentTaskRunRecord,
) -> Option<(u32, ProcessStartIdentity)> {
    let owner = match record.run_owner(RunOwnerRole::Runner) {
        Some(owner) => owner.process_owner()?.clone(),
        None => ProcessOwner::from(record.current_execution_step_process()?),
    };
    signallable(owner)
}

/// Every local process a settled run still names as its runner, promotion or
/// execution step, whatever intent it served. A run's terminal state does not stop its
/// processes; a Cook cancellation terminates these survivors (#19810).
pub(crate) fn surviving_run_processes(
    record: &AgentTaskRunRecord,
) -> Vec<(u32, ProcessStartIdentity)> {
    let mut owners = record
        .execution_step_process()
        .map(ProcessOwner::from)
        .into_iter()
        .chain(
            [RunOwnerRole::Promotion, RunOwnerRole::Runner]
                .into_iter()
                .filter_map(|role| record.run_owner(role)?.process_owner().cloned()),
        )
        .filter_map(signallable)
        .collect::<Vec<_>>();
    owners.sort_by_key(|(pid, _)| *pid);
    owners.dedup_by_key(|(pid, _)| *pid);
    owners
}

/// The one rule for signalling a recorded local process: exact start evidence
/// proves it is still the recorded process, and it is neither this process
/// nor the daemon that hosts in-process controllers.
pub(crate) fn signallable(owner: ProcessOwner) -> Option<(u32, ProcessStartIdentity)> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if super::run_processes::daemon_pids().contains(&owner.pid) {
        return None;
    }
    if owner.pid <= 1
        || owner.pid == std::process::id()
        || owner.observation() != ProcessIdentityState::Live
    {
        return None;
    }
    Some((owner.pid, owner.start_identity?))
}

#[cfg(test)]
mod boot_tests {
    use super::*;

    /// #20091: an owner recorded under an earlier host boot is dead, even when
    /// its PID and start identity now match a live process.
    #[test]
    fn an_owner_from_a_previous_boot_is_dead_whatever_holds_its_pid() {
        let current = ProcessOwner::current();
        if current.boot_id.is_none() {
            return; // No boot evidence on this platform.
        }
        assert_eq!(current.liveness(), OwnerLiveness::Live);
        let previous_boot = ProcessOwner {
            boot_id: Some("previous-boot".to_string()),
            ..current
        };
        assert_eq!(previous_boot.observation(), ProcessIdentityState::Dead);
    }
}
