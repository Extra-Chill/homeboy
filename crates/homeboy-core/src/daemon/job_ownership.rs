//! Whether the daemon generation that owns one durable job still runs.
//!
//! [`DaemonStatus`] already decides which generation serves a store: only the
//! owner-lock holder publishes the lease, so while it serves, every other
//! lease of the same scope belongs to a generation that is gone, and while
//! nothing serves, no daemon executes this scope's work at all. A job stamped
//! with a gone generation's lease is orphaned: nothing advances it until a
//! successor's startup recovery re-claims it, and one that recovery declined
//! never moves again.

use std::path::Path;

use uuid::Uuid;

use super::{
    daemon_scope_for_state_path, read_termination_evidence_at, DaemonStatus,
    DaemonTerminationClassification, DaemonTerminationEvidence,
};
use crate::api_jobs::{JobLedgerReader, JobStatus};

/// Who, if anyone, still executes one durable daemon job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonJobOwnership {
    /// The job settled; it owns no work.
    Terminal(JobStatus),
    /// The serving daemon generation owns the active job.
    Live,
    /// The active job's daemon generation is gone.
    Orphaned(Box<OrphanedDaemonJob>),
    /// The evidence decides nothing: an unreadable job, a daemon still
    /// starting, or a job another daemon scope admitted.
    Unknown,
}

/// An active job whose owning daemon generation no longer runs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OrphanedDaemonJob {
    pub job_id: Uuid,
    pub status: JobStatus,
    /// The gone generation's lease stamped on the job.
    pub lease_id: Option<String>,
    /// The generation serving now, when one is.
    pub live_lease_id: Option<String>,
    /// How the job's own generation stopped, when that is what was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub termination: Option<DaemonTerminationEvidence>,
}

impl OrphanedDaemonJob {
    /// One line naming the gone owner and, when recorded, how it stopped.
    pub fn reason(&self) -> String {
        let lease = self.lease_id.as_deref().unwrap_or("with no recorded lease");
        let owner = match &self.termination {
            Some(stop) => format!(
                "daemon {lease}{pid} {how} at {at} with the job active",
                pid = stop
                    .pid
                    .map(|pid| format!(" (pid {pid})"))
                    .unwrap_or_default(),
                how = match stop.classification {
                    DaemonTerminationClassification::CleanStop => "stopped",
                    DaemonTerminationClassification::UnexpectedExit => "exited unexpectedly",
                },
                at = stop.observed_at,
            ),
            None => format!("daemon {lease} is no longer running"),
        };
        let successor = match &self.live_lease_id {
            Some(live) => format!("the serving daemon {live} has not resumed it"),
            None => "no daemon is serving".to_string(),
        };
        format!(
            "{owner}; job {} is still {} and {successor}",
            self.job_id,
            self.status.as_str()
        )
    }
}

impl DaemonStatus {
    /// Classify `job_id` in `ledger` against this status's serving
    /// generation. Read-only: neither the lease nor the job changes.
    pub fn job_ownership(&self, ledger: &JobLedgerReader, job_id: Uuid) -> DaemonJobOwnership {
        let Ok(Some((job, scope))) = ledger.scoped_job(job_id) else {
            return DaemonJobOwnership::Unknown;
        };
        if job.status.is_terminal() {
            return DaemonJobOwnership::Terminal(job.status);
        }
        let state_path = Path::new(&self.state_path);
        // Another scope's daemon answers for its own work in the shared ledger.
        if scope.is_some_and(|scope| scope != daemon_scope_for_state_path(state_path)) {
            return DaemonJobOwnership::Unknown;
        }
        let live_lease_id = self
            .state
            .as_ref()
            .filter(|_| self.running)
            .map(|state| state.lease_id.clone());
        // Held without a serving lease: a daemon is starting, and its startup
        // recovery may be claiming this job right now.
        if live_lease_id.is_none() && self.owner_lock.is_held() {
            return DaemonJobOwnership::Unknown;
        }
        if live_lease_id.is_some() && job.daemon_lease_id == live_lease_id {
            return DaemonJobOwnership::Live;
        }
        let termination =
            read_termination_evidence_at(&crate::paths::daemon_termination_file_in_dir(
                state_path.parent().unwrap_or(state_path),
            ))
            .ok()
            .flatten()
            .filter(|stop| stop.lease_id.is_some() && stop.lease_id == job.daemon_lease_id);
        DaemonJobOwnership::Orphaned(Box::new(OrphanedDaemonJob {
            job_id,
            status: job.status,
            lease_id: job.daemon_lease_id,
            live_lease_id,
            termination,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::step_job::{StepJobDriver, StepJobRequest, STEP_RECEIPT_CONSUMER};
    use crate::daemon::{read_status_at_paths, DaemonOwnerLockProbe, DaemonState};
    use crate::test_support::{with_isolated_home, ControllerJobHarness};
    use std::sync::Arc;

    fn job_under(lease: &str) -> ControllerJobHarness {
        let request = StepJobRequest::new(
            format!("ownership-{}", Uuid::new_v4()),
            "/bin/true",
            Vec::new(),
            "/tmp",
            Default::default(),
            STEP_RECEIPT_CONSUMER,
        );
        ControllerJobHarness::durable_queued(
            Arc::new(StepJobDriver),
            serde_json::to_value(request).unwrap(),
            &crate::paths::observation_db().unwrap(),
            lease,
        )
        .unwrap()
    }

    fn status() -> DaemonStatus {
        read_status_at_paths(
            crate::paths::daemon_state_file().unwrap(),
            crate::paths::observation_db().unwrap(),
        )
        .unwrap()
    }

    fn serving(lease: &str) -> DaemonStatus {
        let mut status = status();
        status.running = true;
        status.owner_lock = DaemonOwnerLockProbe::Held { holder: None };
        status.state = Some(DaemonState {
            schema: crate::daemon::DAEMON_LEASE_SCHEMA.to_string(),
            lease_id: lease.into(),
            startup_token: String::new(),
            address: "127.0.0.1:0".into(),
            pid: 0,
            state_path: String::new(),
            started_at: String::new(),
            last_seen_at: String::new(),
            build_identity: crate::build_identity::current(),
            lab_contract_version: homeboy_lab_contract::LAB_CONTRACT_VERSION,
            executable: Default::default(),
            runtime_paths: crate::daemon::DaemonRuntimeSnapshot {
                pressure: None,
                pressure_thresholds: Default::default(),
                loaded_at: String::new(),
                paths: Vec::new(),
            },
            service_manager: None,
        });
        status
    }

    fn ownership(status: &DaemonStatus, job: &ControllerJobHarness) -> DaemonJobOwnership {
        let ledger = JobLedgerReader::open(&crate::paths::observation_db().unwrap()).unwrap();
        status.job_ownership(&ledger, job.job().unwrap().id)
    }

    #[test]
    fn active_job_of_a_stopped_generation_is_orphaned_with_its_stop() {
        with_isolated_home(|_| {
            let job = job_under("stopped-lease");
            let stop = DaemonTerminationEvidence {
                classification: DaemonTerminationClassification::CleanStop,
                observed_at: "2026-12-16T17:32:03Z".into(),
                lease_id: Some("stopped-lease".into()),
                pid: Some(32346),
                binary_identity: None,
                active_jobs: 1,
                resource_evidence: String::new(),
                os_evidence: String::new(),
                stop_requested: true,
            };
            let path = crate::paths::daemon_termination_file().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, serde_json::to_vec(&stop).unwrap()).unwrap();

            let DaemonJobOwnership::Orphaned(orphaned) = ownership(&status(), &job) else {
                panic!("a job no daemon serves is orphaned");
            };
            assert_eq!(orphaned.termination, Some(stop));
            assert_eq!(
                orphaned.reason(),
                format!(
                    "daemon stopped-lease (pid 32346) stopped at 2026-12-16T17:32:03Z with the job active; job {} is still queued and no daemon is serving",
                    orphaned.job_id
                )
            );

            let DaemonJobOwnership::Orphaned(orphaned) = ownership(&serving("successor"), &job)
            else {
                panic!("a successor generation does not own the job");
            };
            assert!(orphaned
                .reason()
                .ends_with("the serving daemon successor has not resumed it"));
        });
    }

    #[test]
    fn serving_starting_and_settled_owners_are_not_orphans() {
        with_isolated_home(|_| {
            let job = job_under("serving-lease");
            assert_eq!(
                ownership(&serving("serving-lease"), &job),
                DaemonJobOwnership::Live
            );
            // A daemon holding the lock before publishing its lease may be
            // re-claiming the job in startup recovery right now.
            let mut starting = status();
            starting.owner_lock = DaemonOwnerLockProbe::Held { holder: None };
            assert_eq!(ownership(&starting, &job), DaemonJobOwnership::Unknown);

            crate::daemon::step_job::register_step_job_driver();
            let settled = job.cancel_keyed(job.job().unwrap().id, "settled").unwrap();
            assert!(settled.status.is_terminal());
            assert_eq!(
                ownership(&status(), &job),
                DaemonJobOwnership::Terminal(settled.status)
            );
        });
    }
}
