//! A held reservation queues controller admission without failing it, and
//! releasing the reservation starts the queued job.

use super::controller_job_driver::{
    ControllerJobDriver, ControllerJobHandle, ControllerJobPublicError,
};
use super::tests::write_test_lease;
use super::*;
use crate::test_support::with_isolated_home;

const JOB_TYPE: &str = "test.reservation-admission";
/// Succeeds at once; `run_id` in the request links a durable run.
struct ReservationDriver;

impl ControllerJobDriver for ReservationDriver {
    fn job_type(&self) -> &'static str {
        JOB_TYPE
    }
    fn version(&self) -> u32 {
        1
    }
    fn public_request(&self, request: &serde_json::Value) -> Result<serde_json::Value> {
        Ok(request.clone())
    }
    fn public_progress(&self, progress: &serde_json::Value) -> Result<serde_json::Value> {
        Ok(progress.clone())
    }
    fn public_result(&self, result: &serde_json::Value) -> Result<serde_json::Value> {
        Ok(result.clone())
    }
    fn public_error(&self, error: &Error) -> ControllerJobPublicError {
        ControllerJobPublicError {
            message: error.to_string(),
            data: json!({}),
        }
    }
    fn validate_secret_references(&self, _: &serde_json::Value) -> Result<()> {
        Ok(())
    }
    fn linked_durable_run_id(&self, request: &serde_json::Value) -> Option<String> {
        request["run_id"].as_str().map(str::to_owned)
    }
    fn execute(&self, _: serde_json::Value, _: ControllerJobHandle) -> Result<serde_json::Value> {
        Ok(json!({}))
    }
    fn cancel(&self, _: &serde_json::Value) -> Result<()> {
        Ok(())
    }
}

fn register_driver() {
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    REGISTERED.get_or_init(|| {
        controller_job_driver::register_controller_job_driver(Arc::new(ReservationDriver))
            .expect("register reservation driver");
    });
}

fn lease_store(lease_id: &str) -> JobStore {
    JobStore::open_without_reconciliation(paths::observation_db().expect("jobs path"))
        .expect("durable store")
        .with_daemon_scope(daemon_scope_for_state_path(
            &crate::paths::daemon_state_file().expect("state"),
        ))
        .with_daemon_lease(lease_id.to_string())
}

#[test]
fn reservation_holds_admission_without_failing_and_release_resumes() {
    with_isolated_home(|_| {
        register_driver();
        write_test_lease("reservation-lease");
        let store = lease_store("reservation-lease");
        let reservation =
            reservation::update(Some(json!({"quiet_below": 0, "window": 1}))).unwrap();
        let request = ControllerJobRequest {
            job_type: JOB_TYPE.into(),
            version: 1,
            idempotency_key: "reserved-job".into(),
            active_idempotency_key: None,
            request: json!({}),
            submitter_build: None,
        };
        let admitted = admit_controller_job(request, &store).unwrap();
        let id = admitted.job.id;
        assert!(admitted
            .pending_admission(&store)
            .unwrap()
            .contains(reservation["id"].as_str().unwrap()));
        assert_eq!(
            start_controller_job(id, &store).unwrap().status,
            JobStatus::Queued
        );
        reservation::update(Some(json!({"release": reservation["id"]}))).unwrap();
        recover_controller_jobs(&store);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !store.get(id).unwrap().status.is_terminal() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(store.get(id).unwrap().status, JobStatus::Succeeded);
    });
}
