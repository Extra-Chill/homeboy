use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use homeboy_core::api_jobs::RunnerJobLogSnapshot;
use homeboy_core::run_lifecycle_record::RunLifecycleRecord;
use homeboy_lifecycle_contract::RunExecutionState;
use serde_json::json;

use super::*;
use crate::agent_task_lifecycle::{
    observation_opens_for_test, runner_diagnostic_probe, AgentTaskLabHandoff,
    AgentTaskLabHandoffState, RunnerContinuationProvider, RunnerContinuationTestGuard,
};

/// Counts every runner probe; batch status must never make one.
struct CountingRunnerProvider(Arc<AtomicUsize>);

impl RunnerContinuationProvider for CountingRunnerProvider {
    fn runner_job_log_snapshot(
        &self,
        _runner_id: &str,
        _job_id: &str,
    ) -> homeboy_core::Result<RunnerJobLogSnapshot> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(homeboy_core::Error::internal_unexpected("probe"))
    }

    fn is_runner_connected(&self, _runner_id: &str) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn run_continuation_exec(
        &self,
        _runner_id: &str,
        _cwd: &str,
        _command: &[String],
        _run_id: &str,
    ) -> homeboy_core::Result<i32> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(homeboy_core::Error::internal_unexpected("probe"))
    }
}

/// A Lab-owned running Cook attempt: the shape a live runner probe targets.
fn lab_attempt(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    attempt: u64,
    state: RunExecutionState,
) -> AgentTaskRunRecord {
    let run_id = format!("{cook_id}-attempt-{attempt}");
    let mut record = AgentTaskRunRecord::new_queued(
        run_id.clone(),
        "plan".to_string(),
        store.controller_plan_path(&run_id).display().to_string(),
        chrono::Utc::now().to_rfc3339(),
    );
    record.lifecycle = RunLifecycleRecord::with_execution_state(state);
    record.set_lab_handoff(
        &crate::agent_task_lifecycle::SealedWrite::for_test(),
        Some(AgentTaskLabHandoff {
            state: AgentTaskLabHandoffState::Accepted,
            runner_id: "homeboy-lab".to_string(),
            submission_key: None,
            payload_fingerprint: None,
            runner_job_id: Some(format!("{run_id}-job")),
            submitted_at: None,
            acceptance_deadline_at: None,
            accepted_at: Some(chrono::Utc::now().to_rfc3339()),
            expired_at: None,
        }),
    );
    record.metadata = json!({ "cook_id": cook_id, "cook_attempt": attempt });
    record.set_state_for_test(state);
    store.write_record(&record).expect("write attempt");
    record
}

/// #19789: a batch over N Cooks is one store read and no runner probe.
#[test]
fn batch_status_reads_the_store_once_and_never_probes_a_runner() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = AgentTaskLifecycleStore::from_environment().expect("store");
        const COOKS: usize = 15;
        let mut probe_target = None;
        for index in 0..COOKS {
            let record = lab_attempt(
                &store,
                &format!("cook-{index:02}"),
                1,
                RunExecutionState::Running,
            );
            probe_target.get_or_insert(record);
        }
        // A Cook's superseded attempt never replaces its latest one.
        lab_attempt(&store, "cook-00", 2, RunExecutionState::Running);

        let calls = Arc::new(AtomicUsize::new(0));
        let _guard = RunnerContinuationTestGuard::install(Box::new(CountingRunnerProvider(
            Arc::clone(&calls),
        )));

        let before = observation_opens_for_test();
        let all = cook_status_batch_in_store(&store, &CookStatusBatchSelection::ActiveAndRecent)
            .expect("batch --all");
        assert_eq!(observation_opens_for_test() - before, 1, "one store read");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no runner probe");
        assert_eq!(all.count, COOKS);
        let first = all
            .rows
            .iter()
            .find(|row| row.cook_id == "cook-00")
            .expect("cook-00 row");
        assert_eq!(first.run_id.as_deref(), Some("cook-00-attempt-2"));
        assert_eq!(first.state, "running");
        assert_eq!(first.pr_url, None);
        assert_eq!(first.blocker_code, None);
        assert_eq!(
            first.next_action.as_deref(),
            Some("homeboy agent-task status cook-00 --watch")
        );

        let before = observation_opens_for_test();
        let ids = cook_status_batch_in_store(
            &store,
            &CookStatusBatchSelection::Ids(vec![
                "cook-03".to_string(),
                "cook-00-attempt-1".to_string(),
                "missing-cook".to_string(),
            ]),
        )
        .expect("batch ids");
        assert_eq!(observation_opens_for_test() - before, 1, "one store read");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no runner probe");
        let rows = ids
            .rows
            .iter()
            .map(|row| {
                (
                    row.cook_id.as_str(),
                    row.run_id.as_deref(),
                    row.state.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            vec![
                ("cook-03", Some("cook-03-attempt-1"), "running"),
                ("cook-00", Some("cook-00-attempt-1"), "running"),
                ("missing-cook", None, "not_found"),
            ]
        );

        // The seam observes a live probe, so the zero counts above are real.
        runner_diagnostic_probe(&probe_target.expect("a Cook attempt"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    });
}
