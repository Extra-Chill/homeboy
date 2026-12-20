//! A stale daemon is replaceable when every active job survives the handoff
//! (#17666, #17870): driver-recovery jobs, including a live process the driver
//! supervises, resume in the successor; an unprovable owner keeps protection.

use super::*;
use crate::api_jobs::{ControllerJobState, ControllerJobSubmissionOutcome};
use crate::test_support::with_isolated_home;

const JOB_TYPE: &str = "test.restart-safety";

/// Driver-owned work: a request naming `live_pid` is supervised by that live
/// process; any other request has no external execution left.
struct RestartSafetyDriver;

impl controller_job_driver::ControllerJobDriver for RestartSafetyDriver {
    fn job_type(&self) -> &'static str {
        JOB_TYPE
    }
    fn version(&self) -> u32 {
        1
    }
    fn public_request(&self, value: &serde_json::Value) -> Result<serde_json::Value> {
        Ok(value.clone())
    }
    fn public_progress(&self, value: &serde_json::Value) -> Result<serde_json::Value> {
        Ok(value.clone())
    }
    fn public_result(&self, value: &serde_json::Value) -> Result<serde_json::Value> {
        Ok(value.clone())
    }
    fn public_error(&self, _: &Error) -> controller_job_driver::ControllerJobPublicError {
        controller_job_driver::ControllerJobPublicError {
            message: "fixture".to_string(),
            data: json!({}),
        }
    }
    fn validate_secret_references(&self, _: &serde_json::Value) -> Result<()> {
        Ok(())
    }
    fn execution_owner(
        &self,
        request: &serde_json::Value,
        _checkpoint: Option<&serde_json::Value>,
    ) -> Result<Option<controller_job_driver::ControllerJobExecutionOwner>> {
        use controller_job_driver::ControllerJobExecutionOwner as Owner;
        let Some(pid) = request["live_pid"].as_u64().map(|pid| pid as u32) else {
            return Ok(Some(Owner::None));
        };
        Ok(Some(
            match crate::process::process_start_identity(pid).ok().flatten() {
                Some(identity) => Owner::supervised(pid, identity),
                None => Owner::Unavailable,
            },
        ))
    }
    fn execute(
        &self,
        _: serde_json::Value,
        _: controller_job_driver::ControllerJobHandle,
    ) -> Result<serde_json::Value> {
        panic!("restart-safety fixture must not execute")
    }
    fn cancel(&self, _: &serde_json::Value) -> Result<()> {
        panic!("restart-safety fixture must not cancel")
    }
}

/// Admit one running controller job of this daemon's lease.
fn running_job(store: &JobStore, request: serde_json::Value) -> Uuid {
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    REGISTERED.get_or_init(|| {
        controller_job_driver::register_controller_job_driver(std::sync::Arc::new(
            RestartSafetyDriver,
        ))
        .expect("register restart-safety driver");
    });
    let outcome = store
        .admit_controller_job(
            format!("controller.{JOB_TYPE}"),
            Uuid::new_v4().to_string(),
            ControllerJobState {
                job_type: JOB_TYPE.to_string(),
                version: 1,
                request: request.clone(),
                public_request: request,
                request_digest: Uuid::new_v4().to_string(),
                active_idempotency_key: None,
                linked_durable_run_id: None,
                checkpoint: Some(json!({ "phase": "prepared" })),
                cancellation_requested: false,
                cancellation_reason: None,
                workflow_timeout: false,
                execution_claim_id: None,
                recovery_attempted: false,
                parent_job_id: None,
                pending_admission_reason: None,
            },
        )
        .expect("admit fixture job");
    let ControllerJobSubmissionOutcome::Submitted(job_id) = outcome else {
        panic!("unique fixture job was replayed");
    };
    store
        .start_controller_execution(job_id)
        .expect("claim execution");
    job_id
}

/// A live, token-owned daemon whose build is older than this binary, with the
/// given running jobs; returns its `daemon status`.
fn stale_daemon_status(requests: &[serde_json::Value]) -> DaemonStatus {
    let path = crate::paths::daemon_state_file().expect("state path");
    let _lock = acquire_daemon_owner_lock_at(&path, Duration::ZERO).expect("serve lock");
    let mut lease = write_state("127.0.0.1:31017".parse().unwrap(), None).expect("lease");
    lease.startup_token = "restart-safety-token".to_string();
    lease.lab_contract_version += 1;
    write_lease(&path, &lease).expect("stale lease");
    let store = JobStore::open_without_reconciliation(paths::observation_db().expect("jobs path"))
        .expect("durable store")
        .with_daemon_scope(daemon_scope_for_state_path(&path))
        .with_daemon_lease(lease.lease_id.clone());
    for request in requests {
        running_job(&store, request.clone());
    }
    read_status().expect("status")
}

/// An upgrade replaces the daemon while a step it supervises is still running
/// (#17870): the step's process is detached and the successor's driver
/// re-adopts it, so new work is admitted at once instead of after the drain.
#[test]
fn a_stale_daemon_whose_jobs_its_successor_resumes_is_restartable() {
    with_isolated_home(|_| {
        let status = stale_daemon_status(&[json!({}), json!({ "live_pid": std::process::id() })]);

        assert!(!status.fresh);
        assert_eq!(status.active_job_recovery_evidence.len(), 2);
        assert!(status
            .active_job_recovery_evidence
            .iter()
            .all(|evidence| evidence.disposition
                == crate::api_jobs::DaemonActiveJobRecoveryDisposition::DriverRecovery));
        assert_eq!(status.freshness.active_jobs, 0);
        assert!(status.freshness.restartable);
        assert_eq!(
            status
                .freshness
                .repair_plan
                .iter()
                .map(|step| step.code.as_str())
                .collect::<Vec<_>>(),
            vec![recovery_actions::DAEMON_ENSURE_RUNNING]
        );
        assert!(!status.replacement_blocked, "{status:?}");
        assert!(recovery_actions::authorizes_automatic_idle_restart(&status));
    });
}

#[test]
fn a_stale_daemon_with_an_unprovable_execution_owner_stays_blocked() {
    with_isolated_home(|_| {
        let status = stale_daemon_status(&[json!({}), json!({ "live_pid": 0x7fff_fff0_u32 })]);

        assert!(status
            .active_job_recovery_evidence
            .iter()
            .any(|evidence| evidence.disposition.blocks_daemon_replacement()));
        assert_eq!(status.freshness.active_jobs, 1);
        assert!(!status.freshness.restartable);
        assert!(status.freshness.repair_plan.is_empty());
        assert!(status.replacement_blocked);
        assert!(!recovery_actions::authorizes_automatic_idle_restart(
            &status
        ));
    });
}

const OTHER_BUILD: &str = "homeboy 0.0.0+other-build";

/// A live, token-owned daemon that is compatible with this binary (same lease
/// schema and Lab contract) but runs another build, started from this
/// binary's own path, with the given running jobs; returns its status.
fn other_build_daemon_status(requests: &[serde_json::Value]) -> DaemonStatus {
    let path = crate::paths::daemon_state_file().expect("state path");
    let _lock = acquire_daemon_owner_lock_at(&path, Duration::ZERO).expect("serve lock");
    let mut lease = write_state("127.0.0.1:31018".parse().unwrap(), None).expect("lease");
    lease.startup_token = "other-build-token".to_string();
    lease.build_identity.display = OTHER_BUILD.to_string();
    lease.executable.path = std::env::current_exe().expect("current exe");
    write_lease(&path, &lease).expect("other-build lease");
    let store = JobStore::open_without_reconciliation(paths::observation_db().expect("jobs path"))
        .expect("durable store")
        .with_daemon_scope(daemon_scope_for_state_path(&path));
    let store = store.with_daemon_lease(lease.lease_id.clone());
    for request in requests {
        running_job(&store, request.clone());
    }
    read_status().expect("status")
}

fn started(status: &DaemonStatus) -> DaemonStartResult {
    let state = status.state.as_ref().expect("lease");
    DaemonStartResult {
        pid: state.pid,
        address: state.address.clone(),
        state_path: state.state_path.clone(),
        lease_id: state.lease_id.clone(),
    }
}

/// A client of another build connecting to the shared daemon while a Cook is
/// in flight on it stopped the daemon, orphaning the Cook: its driver-recovery
/// job counted as restart-safe. A compatible daemon can keep serving, so it is
/// drained or the client refused, and it is replaced only once idle.
#[test]
fn a_client_of_another_build_never_stops_a_compatible_daemon_with_work_in_flight() {
    with_isolated_home(|_| {
        let status = other_build_daemon_status(&[json!({})]);
        assert!(status.fresh, "{status:?}");
        let lease_id = status.state.as_ref().unwrap().lease_id.clone();
        let job_ids = status.in_flight_job_ids();
        assert_eq!(job_ids.len(), 1);

        // The installed CLI drains it instead of restarting it.
        assert_eq!(
            control::stale_daemon_action(&status),
            Some(control::StaleDaemonAction::DrainThenRestart(&lease_id))
        );

        // A client that needs its own build is refused, naming both builds
        // and the job; the daemon is never signalled.
        let error = control::ensure_running_current_build_with(
            || Ok(started(&status)),
            || Ok(status.clone()),
            |_| panic!("must not stop a daemon with work in flight"),
        )
        .expect_err("refused while the job is in flight");
        assert!(error.message.contains(OTHER_BUILD), "{}", error.message);
        assert!(
            error
                .message
                .contains(&crate::build_identity::current().display),
            "{}",
            error.message
        );
        assert!(
            error.message.contains(&job_ids[0].to_string()),
            "{}",
            error.message
        );
        assert_eq!(error.details["classification"], "daemon_build_busy");
    });

    // Once idle, the same client replaces it.
    with_isolated_home(|_| {
        let idle = other_build_daemon_status(&[]);
        let mut current = idle.clone();
        current.state.as_mut().unwrap().build_identity = crate::build_identity::current();
        let mut reads = std::collections::VecDeque::from([idle.clone(), current]);
        let mut stopped = Vec::new();
        control::ensure_running_current_build_with(
            || Ok(started(&idle)),
            || Ok(reads.pop_front().expect("status read")),
            |lease_id| {
                stopped.push(lease_id.to_string());
                Ok(())
            },
        )
        .expect("idle daemon replaced");
        assert_eq!(stopped, vec![idle.state.unwrap().lease_id]);
    });
}
