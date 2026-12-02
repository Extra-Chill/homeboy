//! Store run custody once and observe owners in one place.
//!
//! A run's process custody is typed [`StoredRunOwner`]s on its record, at most
//! one per role; handing a role on replaces its owner instead of adding a key.
//! Missing evidence is not proof of death; callers decide whether uncertainty
//! fences a phase or permits a deadline fallback.
use std::collections::BTreeSet;

use homeboy_core::process::{ProcessIdentityState, ProcessStartIdentity};
use uuid::Uuid;

use super::{AgentTaskRunRecord, ExecutionStepProcess, ExecutionSupervisor};

/// Durable identity of a local process, observed through `RunOwner`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProcessOwner {
    pub pid: u32,
    pub start_identity: Option<ProcessStartIdentity>,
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
        }
    }

    pub(crate) fn observed_owner(&self) -> RunOwner<'static> {
        RunOwner::Process {
            pid: self.pid,
            start_identity: ProcessEvidence::StartIdentity(self.start_identity.clone()),
        }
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
}

/// Stored process custody of a run in one role (#19767). A handoff replaces
/// the role's owner; no metadata key records who holds the run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredRunOwner {
    pub role: RunOwnerRole,
    #[serde(flatten)]
    pub process: ProcessOwner,
}

impl StoredRunOwner {
    /// Custody held by this process in `role`.
    pub(crate) fn current_process(role: RunOwnerRole) -> Self {
        Self::process(role, std::process::id())
    }

    /// Custody held by `pid` in `role`, with its current start identity.
    pub(crate) fn process(role: RunOwnerRole, pid: u32) -> Self {
        let process = ProcessOwner::of(pid);
        Self { role, process }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(
        role: RunOwnerRole,
        pid: u32,
        start_identity: Option<ProcessStartIdentity>,
    ) -> Self {
        Self {
            role,
            process: ProcessOwner {
                pid,
                start_identity,
            },
        }
    }

    pub(crate) fn liveness(&self) -> OwnerLiveness {
        run_owner_liveness(&self.process.observed_owner())
    }
}

pub(crate) enum RunOwner<'a> {
    Process {
        pid: u32,
        start_identity: ProcessEvidence,
    },
    /// Uses the same lease-scoped observation for every run in a reconcile pass.
    DaemonJob {
        job_id: Uuid,
        jobs: &'a SupervisorJobs,
    },
}

pub(crate) enum ProcessEvidence {
    PidOnly,
    StartIdentity(Option<ProcessStartIdentity>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerLiveness {
    Live,
    Dead,
    Unverifiable,
}

impl<'a> RunOwner<'a> {
    pub(crate) fn process(pid: u32) -> Self {
        Self::Process {
            pid,
            start_identity: ProcessEvidence::PidOnly,
        }
    }

    fn has_start_identity(&self) -> bool {
        matches!(
            self,
            Self::Process {
                start_identity: ProcessEvidence::StartIdentity(Some(_)),
                ..
            }
        )
    }

    pub(crate) fn live_pid(&self) -> Option<u32> {
        match self {
            Self::Process { pid, .. } if run_owner_liveness(self) == OwnerLiveness::Live => {
                Some(*pid)
            }
            _ => None,
        }
    }

    fn execution_step(step: &ExecutionStepProcess) -> Self {
        Self::Process {
            pid: step.pid,
            start_identity: ProcessEvidence::StartIdentity(step.process_start_identity.clone()),
        }
    }

    pub(crate) fn execution_supervisor(
        record: &AgentTaskRunRecord,
        jobs: &'a SupervisorJobs,
    ) -> Option<Self> {
        Some(Self::DaemonJob {
            job_id: Uuid::parse_str(supervisor_step_job_id(record)?).ok()?,
            jobs,
        })
    }
}

/// The sole kernel/job-store observation for run custody. PID reuse means the
/// recorded owner is dead, even when a different process now occupies its PID.
pub(crate) fn run_owner_liveness(owner: &RunOwner) -> OwnerLiveness {
    match owner {
        RunOwner::Process { .. } => match process_observation(owner) {
            ProcessIdentityState::Live => OwnerLiveness::Live,
            ProcessIdentityState::Dead | ProcessIdentityState::IdentityMismatch => {
                OwnerLiveness::Dead
            }
            ProcessIdentityState::Unverifiable => OwnerLiveness::Unverifiable,
        },
        RunOwner::DaemonJob { job_id, jobs } => match &jobs.live {
            Some(live) if live.contains(job_id) => OwnerLiveness::Live,
            Some(_) => OwnerLiveness::Dead,
            None => OwnerLiveness::Unverifiable,
        },
    }
}

/// An unavailable daemon or store is distinct from a successful snapshot
/// containing no live supervisor for a job.
#[derive(Default)]
pub(crate) struct SupervisorJobs {
    live: Option<BTreeSet<Uuid>>,
}

impl SupervisorJobs {
    #[cfg(test)]
    pub(crate) fn observed(live: impl IntoIterator<Item = Uuid>) -> Self {
        Self {
            live: Some(live.into_iter().collect()),
        }
    }

    pub(crate) fn read() -> Self {
        Self::read_at(
            homeboy_core::daemon::read_status(),
            homeboy_core::paths::observation_db(),
        )
    }

    fn read_at(
        status: homeboy_core::Result<homeboy_core::daemon::DaemonStatus>,
        path: homeboy_core::Result<std::path::PathBuf>,
    ) -> Self {
        use homeboy_core::api_jobs::{JobStatus, JobStore};
        let lease = status
            .ok()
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
        }
    }
}

/// Detailed process evidence retained for diagnostic annotations and safe signalling.
/// All custody decisions use `run_owner_liveness`.
pub(crate) fn process_observation(owner: &RunOwner) -> ProcessIdentityState {
    let RunOwner::Process {
        pid,
        start_identity,
    } = owner
    else {
        return ProcessIdentityState::Unverifiable;
    };
    let identity = match start_identity {
        ProcessEvidence::PidOnly => {
            return if homeboy_core::process::pid_is_running(*pid) {
                ProcessIdentityState::Live
            } else {
                ProcessIdentityState::Dead
            };
        }
        ProcessEvidence::StartIdentity(identity) => identity.as_ref(),
    };
    homeboy_core::process::process_identity_state_with_start_identity(*pid, None, identity)
}

/// Detached custody falls back to its lease only without usable identity.
pub(crate) fn detached_process_liveness(owner: Option<RunOwner>) -> Option<bool> {
    let owner = owner.filter(RunOwner::has_start_identity)?;
    match run_owner_liveness(&owner) {
        OwnerLiveness::Live => Some(true),
        OwnerLiveness::Dead => Some(false),
        OwnerLiveness::Unverifiable => None,
    }
}

fn supervisor_step_job_id(record: &AgentTaskRunRecord) -> Option<&str> {
    match record.execution_supervisor()? {
        ExecutionSupervisor::Supervising {
            job_id, job_type, ..
        } if job_type == homeboy_core::daemon::step_job::STEP_JOB_TYPE => Some(job_id),
        _ => None,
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
                || run_owner_liveness(&RunOwner::execution_step(step)) != OwnerLiveness::Dead)
    })
}

pub(crate) fn local_owner_liveness(record: &AgentTaskRunRecord) -> super::LocalOwnerLiveness {
    use super::LocalOwnerLiveness;
    match record
        .run_owner(RunOwnerRole::Runner)
        .map(StoredRunOwner::liveness)
    {
        None => LocalOwnerLiveness::Absent,
        Some(OwnerLiveness::Live) => LocalOwnerLiveness::Live,
        Some(OwnerLiveness::Dead) => LocalOwnerLiveness::Dead,
        Some(OwnerLiveness::Unverifiable) => LocalOwnerLiveness::Unverifiable,
    }
}

/// The live stored owner's PID while it holds the run in `role`.
pub(crate) fn live_run_owner_pid(record: &AgentTaskRunRecord, role: RunOwnerRole) -> Option<u32> {
    record
        .run_owner(role)
        .filter(|owner| owner.liveness() == OwnerLiveness::Live)
        .map(|owner| owner.process.pid)
}

/// The stored runner takes precedence; cancellation requires exact start evidence.
pub(crate) fn local_cancellable_owner(
    record: &AgentTaskRunRecord,
) -> Option<(u32, ProcessStartIdentity)> {
    let owner = match record.run_owner(RunOwnerRole::Runner) {
        Some(owner) => owner.process.observed_owner(),
        None => RunOwner::execution_step(record.current_execution_step_process()?),
    };
    let RunOwner::Process {
        pid,
        start_identity: ProcessEvidence::StartIdentity(Some(ref identity)),
        ..
    } = owner
    else {
        return None;
    };
    if pid == std::process::id() || run_owner_liveness(&owner) != OwnerLiveness::Live {
        return None;
    }
    Some((pid, identity.clone()))
}
