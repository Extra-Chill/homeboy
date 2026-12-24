#![cfg(test)]

use super::*;
use crate::agent_task::{
    AgentTaskDiagnostic, AgentTaskEvidenceRef, AgentTaskExecutor, AgentTaskFailureClassification,
    AgentTaskLimits, AgentTaskOutcome, AgentTaskOutcomeStatus, AgentTaskPolicy, AgentTaskRequest,
    AgentTaskSourceRef, AgentTaskWorkspace, AgentTaskWorkspaceMode, AGENT_TASK_REQUEST_SCHEMA,
};
use crate::agent_task_lifecycle;
use crate::agent_task_lifecycle::reconcile_status as lifecycle_status;
use crate::agent_task_schedule::AgentTaskPlan;
use crate::agent_task_scheduler::{
    AgentTaskAggregate, AgentTaskAggregateTotals, AgentTaskExecutionContext,
    AgentTaskExecutorAdapter, AgentTaskProviderRotationEntry, AgentTaskProviderRotationPolicy,
    AgentTaskScheduler,
};
use homeboy_control_plane_contract::ControlPlaneState;
use homeboy_lifecycle_contract::RunExecutionState;

use homeboy_core::test_support::{with_isolated_home, write_component_registration};
use homeboy_core::worktree;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};

#[path = "boundary_tests.rs"]
mod boundary_tests;

/// The tests below drive the store-rooted entry points. Resolving the store
/// once here keeps the ambient lookup in one place and lets the ambient
/// wrappers be deleted (#7505).
fn test_lifecycle_store() -> crate::agent_task_lifecycle::AgentTaskLifecycleStore {
    crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        .expect("lifecycle store")
}

use super::execution_step::consume_execution_terminal_in_store;
use super::execution_step::execution_step_fixtures::{
    admission_binding, current_intent, step_harness, terminal_delivery, QueuedRunTransport,
};

fn execute_counted(
    id: &str,
    calls: &Arc<AtomicUsize>,
    transport: &impl ExecutionStepTransport,
) -> homeboy_core::Result<i32> {
    execute_execution_step(
        id,
        Arc::new(CountingExecutor {
            calls: calls.clone(),
        }),
        |_| Ok(None),
        transport,
    )
}

fn prepare_empty_admission(id: &str) {
    agent_task_lifecycle::prepare_unmaterialized_cook_admission(
        id,
        serde_json::json!({}),
        "queued",
        "test",
    )
    .unwrap();
}

#[test]
fn admitted_missing_argument_blocker_retains_details() {
    with_isolated_home(|_| {
        prepare_empty_admission("missing-args");
        let mut record = test_lifecycle_store().read_record("missing-args").unwrap();
        record.runner_phase_for_test().pre_execution_failure = Some(serde_json::json!({
            "error_code": "validation.missing_argument",
            "message": "Missing required argument",
            "details": {"args": ["prompt", "component"]}
        }));
        let run = crate::orchestration::project_record(&record, None, None).unwrap();
        let blocker = serde_json::to_value(run.blocker.unwrap()).unwrap();
        assert_eq!(
            blocker["details"]["args"],
            serde_json::json!(["prompt", "component"])
        );
    });
}

fn work_intent_absent(store: &agent_task_lifecycle::AgentTaskLifecycleStore, id: &str) -> bool {
    store
        .open_observation_readonly()
        .unwrap()
        .work_intent_by_id(id)
        .unwrap()
        .is_none()
}

#[test]
fn execution_step_admission_exact_child_expands_verified_inputs_once_and_stale_is_inert() {
    with_isolated_home(|home| {
        let binding = admission_binding(home.path(), "step-inputs", Some("frozen prompt"));
        let prompt_path = home.path().join("prompt");
        let store = test_lifecycle_store();
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            "step-inputs",
            binding,
            "queued",
            "test",
        )
        .unwrap();
        let intent = current_intent(&store, "step-inputs");
        assert!(
            run_next(Arc::new(CountingExecutor {
                calls: Arc::new(AtomicUsize::new(0))
            }))
            .unwrap()
            .value
            .is_none(),
            "the ordinary queue cannot consume an admission parent's empty placeholder plan"
        );
        struct AdmissionTransport(AtomicUsize);
        impl ExecutionStepTransport for AdmissionTransport {
            fn admission(
                &self,
                argv: Vec<String>,
                runner: Option<String>,
            ) -> homeboy_core::Result<i32> {
                assert_eq!(argv.last().unwrap(), "--prompt=frozen prompt");
                assert_eq!(runner, None);
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(0)
            }
        }
        let transport = AdmissionTransport(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        std::fs::write(&prompt_path, "corrupt prompt").unwrap();
        assert!(execute_counted(&intent.intent_id, &calls, &transport).is_err());
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
        assert_eq!(
            store.read_record("step-inputs").unwrap().state(),
            RunExecutionState::Queued
        );
        std::fs::write(&prompt_path, "frozen prompt").unwrap();
        for _ in 0..2 {
            assert_eq!(
                execute_counted(&intent.intent_id, &calls, &transport).unwrap(),
                0
            );
        }
        assert_eq!(transport.0.load(Ordering::SeqCst), 1);
        let record = store.read_record("step-inputs").unwrap();
        assert_eq!(record.state(), RunExecutionState::Running);
        assert_eq!(
            record.execution_step_process().unwrap().intent_id,
            intent.intent_id
        );
    });
}

#[test]
fn execution_step_admission_writers_commit_replacement_intents_atomically() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let binding = serde_json::json!({"placement": {"requested": "lab", "runner_ref": "runner-a"},
            "admission_inputs": {"argv": ["homeboy", "--runner", "runner-a", "agent-task", "cook"]}});
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            "step-admission",
            binding.clone(),
            "queued",
            "test",
        )
        .unwrap();
        let initial = current_intent(&store, "step-admission");
        assert_eq!(initial.epoch, 1);
        assert_eq!(initial.runner.as_deref(), Some("runner-a"));
        assert_eq!(initial.step.wait.runner_eligible, initial.runner);
        assert!(matches!(initial.mode, ExecutionStepMode::Admission { .. }));
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            "step-admission",
            binding,
            "queued",
            "duplicate",
        )
        .unwrap();
        assert_eq!(
            current_intent(&store, "step-admission").intent_id,
            initial.intent_id
        );
        let subject_lock = try_execution_subject_lock_in_store(&store, "step-admission")
            .unwrap()
            .unwrap();
        agent_task_lifecycle::rearm_unmaterialized_cook_admission("step-admission").unwrap();
        assert_eq!(
            current_intent(&store, "step-admission").epoch,
            1,
            "a live materializer is not superseded"
        );
        assert!(
            agent_task_lifecycle::update_unmaterialized_cook_placement_in_store(
                &store,
                "step-admission",
                "local",
                "test"
            )
            .is_err()
        );
        drop(subject_lock);
        agent_task_lifecycle::rearm_unmaterialized_cook_admission("step-admission").unwrap();
        let rearmed = current_intent(&store, "step-admission");
        assert_eq!(rearmed.epoch, 2);
        assert!(!initial.authorizes(&store.read_record("step-admission").unwrap()));
        agent_task_lifecycle::update_unmaterialized_cook_placement_in_store(
            &store,
            "step-admission",
            "local",
            "test",
        )
        .unwrap();
        let placed = current_intent(&store, "step-admission");
        assert_eq!(placed.epoch, 3);
        assert_eq!(placed.runner, None);
        let ExecutionStepMode::Admission { admission_request } = &placed.mode else {
            panic!("admission mode")
        };
        assert!(admission_request["placement"]["runner_ref"].is_null());
        assert!(!admission_request["admission_inputs"]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg == "--runner"));
        agent_task_lifecycle::update_unmaterialized_cook_placement_in_store(
            &store,
            "step-admission",
            "local",
            "duplicate",
        )
        .unwrap();
        assert_eq!(current_intent(&store, "step-admission").epoch, 3);
        assert!(
            load_execution_intent(&store, &initial.intent_id).is_ok(),
            "replacements retain immutable earlier intents"
        );
        assert!(agent_task_lifecycle::defer_cook_runtime_admission_in_store(
            &store,
            "step-admission",
            None,
        )
        .unwrap());
        let deferred = current_intent(&store, "step-admission");
        assert_eq!(deferred.epoch, 4);
        assert_eq!(deferred.not_before, deferred.step.wait.not_before);
        assert!(
            chrono::DateTime::parse_from_rfc3339(deferred.not_before.as_ref().unwrap()).unwrap()
                > chrono::Utc::now()
        );

        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &store,
            "step-annotated",
        )
        .unwrap();
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            "step-annotated",
            serde_json::json!({}),
            "queued",
            "test",
        )
        .unwrap();
        assert_eq!(current_intent(&store, "step-annotated").epoch, 1);
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            "step-created",
            serde_json::json!({}),
            "queued",
            "test",
        )
        .unwrap();
        assert_eq!(current_intent(&store, "step-created").epoch, 1);
    });
}

#[test]
fn execution_step_ordinary_retry_is_atomic_and_exact_executor_is_once_and_stale_inert() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        agent_task_lifecycle::submit_plan(&test_plan(), Some("step-source")).unwrap();
        let retry = agent_task_lifecycle::retry_with_force_and_preflight_in_store(
            &store,
            "step-source",
            Some("step-retry"),
            false,
            &|_| Ok(()),
        )
        .unwrap();
        assert_eq!(retry.retry_of(), Some("step-source"));
        let initial = current_intent(&store, &retry.run_id);
        let revision = store.read_record(&retry.run_id).unwrap().revision;
        let frozen_plan = store.read_controller_plan(&retry.run_id).unwrap();
        assert!(store
            .bind_controller_plan_and_claim_queued_run(&retry.run_id, &frozen_plan)
            .unwrap()
            .is_none());
        assert!(agent_task_lifecycle::mark_running(&retry.run_id).is_err());
        assert!(agent_task_lifecycle::submit_plan(&test_plan(), Some(&retry.run_id)).is_err());
        assert_eq!(store.read_record(&retry.run_id).unwrap().revision, revision);
        assert_eq!(
            store.read_controller_plan(&retry.run_id).unwrap(),
            frozen_plan
        );
        assert!(matches!(
            initial.mode,
            ExecutionStepMode::QueuedRun {
                retry_preparation: None
            }
        ));
        assert_eq!(current_intent(&store, &retry.run_id).epoch, 1);
        assert!(agent_task_lifecycle::defer_cook_runtime_admission_in_store(
            &store,
            &retry.run_id,
            None
        )
        .unwrap());
        let current = current_intent(&store, &retry.run_id);
        consume_execution_terminal_in_store(&store, &terminal_delivery(&current)).unwrap();
        let recovered = current_intent(&store, &retry.run_id);
        assert_eq!(recovered.epoch, current.epoch);
        assert_eq!(recovered.recovery_attempt, 1);
        assert_eq!(
            serde_json::to_value(
                store
                    .read_record(&retry.run_id)
                    .unwrap()
                    .execution_scheduling()
            )
            .unwrap()["recovery_failures"],
            1
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let execute = |id: &str| execute_counted(id, &calls, &QueuedRunTransport);
        assert_eq!(execute(&initial.intent_id).unwrap(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(execute(&current.intent_id).unwrap(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(execute(&recovered.intent_id).unwrap(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.read_record(&retry.run_id).unwrap().state(),
            RunExecutionState::Succeeded
        );
        assert_eq!(execute(&recovered.intent_id).unwrap(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.read_record("step-source").unwrap().state(),
            RunExecutionState::Queued,
            "exact child does not claim an unrelated older run"
        );
    });
}

#[test]
fn execution_step_failed_writer_and_sqlite_conflict_leave_no_intent_or_lifecycle_change() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        agent_task_lifecycle::fail_next_record_write_for_test();
        assert!(agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            "step-rollback",
            serde_json::json!({}),
            "queued",
            "test"
        )
        .is_err());
        assert!(store.read_record("step-rollback").is_err());
        assert!(store
            .open_observation_initialized()
            .unwrap()
            .work_intent_by_id("agent-task-exec:step-rollback:1:0")
            .unwrap()
            .is_none());

        prepare_empty_admission("step-conflict");
        let initial = current_intent(&store, "step-conflict");
        let mut changed = initial.clone();
        changed.not_before = Some("2099-01-01T00:00:00Z".into());
        changed.step.wait.not_before = changed.not_before.clone();
        let mut record = store.read_record("step-conflict").unwrap();
        let revision = record.revision;
        record.metadata_for_test()["must_rollback"] = serde_json::json!(true);
        record.execution_step_for_test().pending_intent = Some(changed.work_intent().unwrap());
        assert!(
            store.write_record(&record).is_err(),
            "conflicting immutable key must abort SQLite transaction"
        );
        let after = store.read_record("step-conflict").unwrap();
        assert_eq!(after.revision, revision);
        assert!(after.metadata().get("must_rollback").is_none());
        assert_eq!(
            load_execution_intent(&store, &initial.intent_id)
                .unwrap()
                .not_before,
            initial.not_before
        );
        agent_task_lifecycle::fail_next_record_write_for_test();
        assert!(
            agent_task_lifecycle::rearm_unmaterialized_cook_admission("step-conflict").is_err()
        );
        assert!(work_intent_absent(
            &store,
            "agent-task-exec:step-conflict:2:0"
        ));
        agent_task_lifecycle::fail_next_record_write_for_test();
        assert!(agent_task_lifecycle::defer_cook_runtime_admission_in_store(
            &store,
            "step-conflict",
            None,
        )
        .is_err());
        assert_eq!(current_intent(&store, "step-conflict").epoch, 1);
        agent_task_lifecycle::submit_plan(&test_plan(), Some("step-rollback-source")).unwrap();
        agent_task_lifecycle::fail_next_record_write_for_test();
        assert!(
            agent_task_lifecycle::retry_with_force_and_preflight_in_store(
                &store,
                "step-rollback-source",
                Some("step-rollback-retry"),
                false,
                &|_| Ok(())
            )
            .is_err()
        );
        assert!(store.read_record("step-rollback-retry").is_err());
        assert!(work_intent_absent(
            &store,
            "agent-task-exec:step-rollback-retry:1:0"
        ));
    });
}

#[test]
fn execution_step_drain_lost_ack_reuses_the_same_durable_step_job() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        prepare_empty_admission("step-drain");
        register_execution_step_hooks();
        let path = home.path().join("step-job-store.json");
        let harness = step_harness(&current_intent(&store, "step-drain"), &path, "drain-lease");
        let jobs = harness.store().clone();
        let original_jobs = jobs.list().len();
        let submit = |payload: &Value| {
            schedule_execution_intent_with(payload, |submission| {
                Ok(harness.admit_keyed(submission)?.id.to_string())
            })
        };
        let first = Mutex::new(None);
        let lost_ack = homeboy_core::daemon::orchestration::drain_work_intents_with(|intent| {
            *first.lock().unwrap() = Some(submit(&intent.payload)?.into_json());
            Err(homeboy_core::Error::internal_unexpected("lost source ACK"))
        })
        .unwrap();
        assert_eq!(lost_ack["deferred"][0]["last_error"], "lost source ACK");
        homeboy_core::observation::ObservationStore::open_initialized()
            .unwrap()
            .expire_work_intent_backoff()
            .unwrap();
        let replay = homeboy_core::daemon::orchestration::drain_work_intents_with(|intent| {
            submit(&intent.payload)
        })
        .unwrap();
        assert_eq!(Some(replay["scheduled"][0].clone()), *first.lock().unwrap());
        assert_eq!(jobs.list().len(), original_jobs + 1);
        assert_eq!(
            homeboy_core::daemon::orchestration::drain_work_intents_with(|_| panic!(
                "ACKed intent must not submit again"
            ))
            .unwrap()["scheduled"],
            serde_json::json!([])
        );
    });
}

#[test]
fn execution_step_terminal_recovery_survives_exited_restart_and_lost_ack() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        prepare_empty_admission("step-terminal-ack");
        let before = store.read_record("step-terminal-ack").unwrap();
        register_execution_step_hooks();
        let request = homeboy_core::daemon::step_job::StepJobRequest::new(
            "agent-task-exec:step-terminal-ack:1:0",
            "/bin/sh",
            vec!["-c".into(), "exit 23".into()],
            home.path().display().to_string(),
            current_intent(&store, "step-terminal-ack").step.env,
            EXECUTION_STEP_CONSUMER,
        )
        .with_linked_durable_run_id("step-terminal-ack");
        let harness = homeboy_core::test_support::ControllerJobHarness::durable_queued(
            Arc::new(homeboy_core::daemon::step_job::StepJobDriver),
            serde_json::to_value(request).unwrap(),
            &home.path().join("terminal-jobs.sqlite"),
            "stage-a-terminal-lease",
        )
        .unwrap();
        harness.start_via_controller_boundary().unwrap();
        assert_eq!(
            harness.wait_until_terminal().unwrap().status,
            homeboy_core::api_jobs::JobStatus::Failed
        );
        let pending = harness.store().pending_step_terminal_deliveries().unwrap();
        assert_eq!(pending.len(), 1);
        // Exited is durable before the consumer runs. Reopen the daemon store
        // at this boundary, then lose the ACK after the lifecycle commit.
        let restarted = harness
            .reopen(&home.path().join("terminal-jobs.sqlite"), "stage-b-restart")
            .unwrap();
        consume_execution_terminal_in_store(&store, &pending[0]).unwrap();
        let recovered = store.read_record("step-terminal-ack").unwrap();
        let lost_ack = restarted
            .reopen(
                &home.path().join("terminal-jobs.sqlite"),
                "stage-b-lost-ack-restart",
            )
            .unwrap();
        assert_eq!(
            lost_ack
                .store()
                .pending_step_terminal_deliveries()
                .unwrap()
                .len(),
            1
        );
        lost_ack.store().deliver_pending_step_terminals().unwrap();
        lost_ack.store().deliver_pending_step_terminals().unwrap();
        assert!(lost_ack
            .store()
            .pending_step_terminal_deliveries()
            .unwrap()
            .is_empty());
        let after = store.read_record("step-terminal-ack").unwrap();
        assert!(after.revision > before.revision);
        assert_eq!(after.revision, recovered.revision);
        assert_eq!(
            serde_json::to_value(after.execution_scheduling()).unwrap()["recovery_failures"],
            1
        );
        assert_eq!(
            current_intent(&store, "step-terminal-ack").recovery_attempt,
            1
        );
        assert_eq!(after.state(), RunExecutionState::Queued);
    });
}

#[test]
fn execution_step_unknown_exit_preserves_missing_publication_context() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        prepare_empty_admission("signal-exit");
        let mut delivery = terminal_delivery(&current_intent(&store, "signal-exit"));
        delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
        delivery.exit_code = None;
        delivery.error = Some(serde_json::json!({
            "message": "step child was killed by signal 9",
            "data": {"step_outcome": "terminated_by_signal"}
        }));
        consume_execution_terminal_in_store(&store, &delivery).unwrap();
        let record = store.read_record("signal-exit").unwrap();
        assert_eq!(
            record.execution_step_failure().cloned().unwrap_or_default()["message"],
            format!(
                "execution step {} ended before publication (Failed, exit None)",
                delivery.key
            )
        );
        assert_eq!(
            serde_json::to_value(record.execution_scheduling()).unwrap()["recovery_failures"],
            1
        );
        assert_eq!(current_intent(&store, "signal-exit").recovery_attempt, 1);
    });
}

#[test]
fn execution_step_handed_to_lab_staging_is_not_replayed() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        prepare_empty_admission("staging-owned");
        let intent = current_intent(&store, "staging-owned");
        let mut record = store.read_record("staging-owned").unwrap();
        record.controller_record_for_test().staging_job =
            Some(crate::agent_task_lifecycle::LabStagingJob {
                job_id: "staging-job".to_string(),
                runner_id: "homeboy-lab".to_string(),
            });
        store.write_record(&record).unwrap();
        // The step exits 0 once detached staging is submitted, before the
        // staging job dispatches a runner job.
        let mut delivery = terminal_delivery(&intent);
        delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Exited;
        delivery.exit_code = Some(0);
        delivery.error = None;
        let receipt = consume_execution_terminal_in_store(&store, &delivery).unwrap();
        assert_eq!(receipt["disposition"], "execution_owned");
        let after = store.read_record("staging-owned").unwrap();
        assert!(!after.state().is_terminal());
        assert_eq!(
            current_intent(&store, "staging-owned").intent_id,
            intent.intent_id
        );
        assert!(work_intent_absent(
            &store,
            "agent-task-exec:staging-owned:1:1"
        ));
    });
}

#[test]
fn execution_step_recovery_backoff_budget_exhaustion_and_stale_delivery() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        prepare_empty_admission("recovery-budget");
        let original = current_intent(&store, "recovery-budget");
        let before = store.read_record("recovery-budget").unwrap();
        agent_task_lifecycle::fail_next_record_write_for_test();
        assert!(
            consume_execution_terminal_in_store(&store, &terminal_delivery(&original)).is_err()
        );
        assert_eq!(
            store.read_record("recovery-budget").unwrap().revision,
            before.revision
        );
        assert!(work_intent_absent(
            &store,
            "agent-task-exec:recovery-budget:1:1"
        ));
        for failures in 0..20 {
            let intent = current_intent(&store, "recovery-budget");
            let delivery = terminal_delivery(&intent);
            let now = chrono::Utc::now();
            let receipt = consume_execution_terminal_in_store(&store, &delivery).unwrap();
            let record = store.read_record("recovery-budget").unwrap();
            assert_eq!(
                serde_json::to_value(record.execution_scheduling()).unwrap()["recovery_failures"],
                failures + 1
            );
            if failures == 19 {
                assert_eq!(receipt["disposition"], "exhausted");
                assert_eq!(record.state(), RunExecutionState::Failed);
                assert_eq!(
                    record.execution_step_failure().cloned().unwrap_or_default()["message"],
                    "spawn interrupted before PID checkpoint"
                );
            } else {
                let next = current_intent(&store, "recovery-budget");
                assert_eq!(next.epoch, original.epoch);
                assert_eq!(next.recovery_attempt, failures + 1);
                assert_eq!(next.step.env, original.step.env);
                assert_eq!(next.step.program, original.step.program);
                let delay = chrono::DateTime::parse_from_rfc3339(next.not_before.as_ref().unwrap())
                    .unwrap()
                    .signed_duration_since(now)
                    .num_seconds();
                let expected = 15 * (1i64 << failures.min(5));
                assert!(
                    (expected - 1..=expected + 1).contains(&delay),
                    "{delay} vs {expected}"
                );
            }
            // Redelivery is stale once the transaction advanced the key or
            // terminalized. Neither revision nor intents can change.
            consume_execution_terminal_in_store(&store, &delivery).unwrap();
            assert_eq!(
                store.read_record("recovery-budget").unwrap().revision,
                record.revision
            );
            assert!(work_intent_absent(
                &store,
                &format!("agent-task-exec:recovery-budget:1:{}", failures + 2)
            ));
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let exhausted = current_intent(&store, "recovery-budget");
        for id in [&original.intent_id, &exhausted.intent_id] {
            execute_counted(id, &calls, &QueuedRunTransport).unwrap();
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "exhaustion cannot reserve provider execution"
        );
    });
}

/// Install a notification transport and return a route that uses it.
fn admission_test_route() -> homeboy_core::notification_route::NotificationRoute {
    let route = homeboy_core::notification_route::NotificationRoute::new(
        "admission-test",
        "request-thread",
    )
    .unwrap();
    let mut manifest: homeboy_extension_contract::ExtensionManifest = serde_json::from_value(
        serde_json::json!({
            "name": "Test transport", "version": "1.0.0",
            "notification_transports": [{
                "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                "id": "admission-test", "command": ["false"]
            }]
        }),
    ).unwrap();
    manifest.id = "admission-test".into();
    homeboy_core::config::save(&manifest).unwrap();
    route
}

#[test]
fn execution_step_admission_failure_notifies_the_durable_route_once() {
    with_isolated_home(|_| {
        let route = admission_test_route();
        let store = test_lifecycle_store();
        let id = "admission-terminal-route";
        homeboy_core::notification_route::with_current(Some(route), || prepare_empty_admission(id));
        let mut delivery = terminal_delivery(&current_intent(&store, id));
        delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
        delivery.error =
            Some(serde_json::json!({"message": "invalid admission input", "retryable": false}));
        for _ in 0..2 {
            consume_execution_terminal_in_store(&store, &delivery).unwrap();
        }
        let pending = homeboy_core::notify_outbox::pending_entries();
        assert_eq!(pending.len(), 1);
        let event = &pending[0].event;
        assert_eq!(event.route.as_deref(), Some("request-thread"));
        assert_eq!(
            event.kind,
            homeboy_core::notification_payload::NotifyEventKind::NeedsAttention
        );
        let payload = event.payload.as_ref().unwrap();
        assert!(payload
            .facts
            .iter()
            .any(|fact| fact.value == "invalid admission input"));
        assert_eq!(
            payload.actions[0].command,
            format!("homeboy agent-task diagnose {id}")
        );
    });
}

#[cfg(unix)]
#[test]
fn candidate_fingerprint_refusal_names_the_untracked_entry_to_the_operator() {
    use homeboy_test_support::git::run;
    with_isolated_home(|_| {
        let route = admission_test_route();
        let store = test_lifecycle_store();
        for (kind, path) in [
            ("symlink", "link"),
            ("nested worktree", "_wt/other-task/"),
            ("nested repository", "vendored/"),
        ] {
            let repo = tempfile::tempdir().unwrap();
            run(repo.path(), &["init", "-q"]);
            run(repo.path(), &["config", "user.name", "Fixture"]);
            run(
                repo.path(),
                &["config", "user.email", "fixture@example.invalid"],
            );
            run(
                repo.path(),
                &["commit", "-q", "--allow-empty", "-m", "base"],
            );
            match kind {
                "symlink" => std::os::unix::fs::symlink("missing", repo.path().join(path)).unwrap(),
                "nested worktree" => {
                    run(repo.path(), &["worktree", "add", "-q", "-b", "other", path]);
                }
                _ => {
                    run(repo.path(), &["init", "-q", path]);
                }
            }
            let error =
                crate::agent_task_promotion::candidate_fingerprint(repo.path().to_str().unwrap())
                    .expect_err(kind);
            let named = format!("untracked {kind} `{path}`");

            let id = format!("refused-{}", kind.replace(' ', "-"));
            homeboy_core::notification_route::with_current(Some(route.clone()), || {
                prepare_empty_admission(&id)
            });
            let mut delivery = terminal_delivery(&current_intent(&store, &id));
            delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
            delivery.error = Some(serde_json::json!({
                "code": error.code.as_str(),
                "message": error.message,
                "details": error.details,
                "retryable": false,
            }));
            consume_execution_terminal_in_store(&store, &delivery).unwrap();

            // `diagnose` prints the recorded message; `status` its projection.
            let record = store.read_record(&id).unwrap();
            let recorded = record.execution_step_failure().unwrap()["message"].clone();
            assert!(recorded.as_str().unwrap().contains(&named), "{recorded}");
            let status = crate::orchestration::project_record(&record, None, None).unwrap();
            let status = status.blocker.unwrap().reason.unwrap();
            assert!(status.contains(&named), "{status}");
            let facts: Vec<_> = homeboy_core::notify_outbox::pending_entries()
                .into_iter()
                .filter_map(|entry| entry.event.payload)
                .filter(|payload| {
                    payload
                        .actions
                        .iter()
                        .any(|action| action.command.ends_with(&id))
                })
                .flat_map(|payload| payload.facts)
                .map(|fact| fact.value)
                .collect();
            assert!(facts.iter().any(|fact| fact.contains(&named)), "{facts:?}");
        }
    });
}

#[test]
fn execution_step_deterministic_failure_and_cancellation_terminalize_without_successor() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        for cancelled in [false, true] {
            let id = if cancelled {
                "terminal-cancel"
            } else {
                "terminal-invalid"
            };
            prepare_empty_admission(id);
            let mut delivery = terminal_delivery(&current_intent(&store, id));
            delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
            delivery.cancelled = cancelled;
            delivery.error = Some(
                serde_json::json!({"message": "immutable admission input hash mismatch", "retryable": false}),
            );
            consume_execution_terminal_in_store(&store, &delivery).unwrap();
            let record = store.read_record(id).unwrap();
            assert_eq!(
                record.state(),
                if cancelled {
                    RunExecutionState::Cancelled
                } else {
                    RunExecutionState::Failed
                }
            );
            assert_eq!(
                serde_json::to_value(record.execution_scheduling()).unwrap()["recovery_failures"],
                0
            );
            assert_eq!(
                serde_json::to_value(record.execution_scheduling()).unwrap()["current_intent_id"],
                delivery.key
            );
            let calls = Arc::new(AtomicUsize::new(0));
            execute_counted(&delivery.key, &calls, &QueuedRunTransport).unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
    });
}

/// The core preflight refusal for a pinned, connected runner whose daemon
/// freshness probe has not produced readiness evidence. A split-placement
/// Cook now waits in pending admission instead (#17832), so the fixture uses
/// an ordinary Lab command, which still receives the refusal.
fn readiness_unobserved_refusal() -> homeboy_core::Error {
    use homeboy_core::parsed_command_preflight::*;
    resolve_parsed_command_preflight(
        Vec::new(),
        ParsedCommandPreflightInput {
            identity: ParsedCommandIdentity {
                family: "agent-task".into(),
                operation: vec!["cook".into()],
            },
            resource_admission: ResourceAdmissionRequirement::Exempt,
            controller_execution: ControllerExecution::Ordinary,
            deferred_workload: DeferredWorkloadPolicy::Eligible,
            placement: PlacementIntent::Lab,
            runner: RunnerIntent::Explicit("homeboy-lab".into()),
            runner_normalization: RunnerNormalization::None,
            lab_route: LabRouteIntent::Supported { automatic: true },
            provenance: ProvenanceRequirement::None,
        },
        ParsedCommandPolicySnapshot {
            resource_admission_evidence: ResourceAdmissionEvidence::Unavailable,
            resource_policy: None,
            lab_readiness: Some(LabReadinessSnapshot {
                state: READINESS_UNOBSERVED.into(),
                selected_runner_id: Some("homeboy-lab".into()),
                available_runner_ids: Vec::new(),
                reasons: vec!["daemon_freshness_unavailable".into()],
                remediation_commands: vec!["homeboy runner status homeboy-lab".into()],
                repair_admitted_runner_ids: Vec::new(),
            }),
            selected_runner_id: Some("homeboy-lab".into()),
            generic_route: GenericRoutePolicySnapshot {
                command_supports_lab: true,
                automatic_authorized: true,
                selected_runner_id: Some("homeboy-lab".into()),
            },
            deferred_pressure_refusal: false,
            runner_admitted: true,
            auto_local_capacity_fallback: false,
        },
    )
    .expect_err("unobserved readiness is not admitted")
}

/// Drive one queued Cook admission tick refused for unobserved readiness.
fn unobserved_readiness_admission_tick(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    subject: &str,
) -> (Value, ExecutionStepIntent) {
    struct UnobservedTransport;
    impl ExecutionStepTransport for UnobservedTransport {
        fn admission(&self, _: Vec<String>, _: Option<String>) -> homeboy_core::Result<i32> {
            Err(readiness_unobserved_refusal())
        }
    }
    let intent = current_intent(store, subject);
    let error = execute_counted(
        &intent.intent_id,
        &Arc::new(AtomicUsize::new(0)),
        &UnobservedTransport,
    )
    .unwrap_err();
    let mut delivery = terminal_delivery(&intent);
    delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
    delivery.error = Some(serde_json::json!({
        "message": error.message,
        "details": error.details,
        "retryable": error.retryable,
    }));
    (
        consume_execution_terminal_in_store(store, &delivery).unwrap(),
        intent,
    )
}

fn record_queued_admission(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    root: &Path,
    subject: &str,
) {
    agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
        store,
        subject,
        admission_binding(root, subject, None),
        "queued",
        "test",
    )
    .unwrap();
}

/// Point a claimed admission's exact-step owner at a process that has exited,
/// as when the step (or the CLI that ran it) is gone. The start identity is a
/// real one, so liveness is decided (dead), never "unverifiable".
fn orphan_claimed_admission(store: &agent_task_lifecycle::AgentTaskLifecycleStore, subject: &str) {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();
    let identity = homeboy_core::process::process_start_identity(std::process::id()).unwrap();
    let mut record = store.read_record(subject).unwrap();
    let step = record
        .execution_custody_mut(&crate::agent_task_lifecycle::SealedWrite::for_test())
        .step
        .as_mut()
        .unwrap();
    step.pid = dead_pid;
    step.process_start_identity = identity.clone();
    record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
        agent_task_lifecycle::RunOwnerRole::Runner,
        dead_pid,
        identity,
    ));
    store.write_record(&record).unwrap();
}

/// #18377 acceptance: a queued, not-yet-materialized Cook is daemon work. Its
/// claiming owner exiting before admission completes must not fail it as an
/// expired handoff or leave it stale; it returns to the admission queue and
/// dispatches once the blocker clears.
#[test]
fn queued_cook_admission_survives_its_owner_exiting_and_dispatches_when_unblocked() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        let subject = "owner-exited-admission";
        record_queued_admission(&store, home.path(), subject);
        let claimed = current_intent(&store, subject);
        assert!(store.claim_execution_admission(&claimed).unwrap());
        orphan_claimed_admission(&store, subject);

        let orphaned = store.read_record(subject).unwrap();
        assert_eq!(orphaned.state(), RunExecutionState::Running);
        assert!(agent_task_lifecycle::has_orphaned_unmaterialized_cook_admission(&orphaned));
        assert!(
            !agent_task_lifecycle::has_expired_detached_cook_admission(
                &orphaned,
                chrono::Utc::now()
            ),
            "an orphaned admission is requeued, not expired"
        );

        // The daemon's stale sweep reconciles the run: it is requeued, not failed.
        reconcile_run_in_store(&store, subject, false).unwrap();
        let requeued = store.read_record(subject).unwrap();
        assert_eq!(
            requeued.state(),
            RunExecutionState::Queued,
            "{:#}",
            requeued.metadata()
        );
        assert!(requeued
            .run_owner(agent_task_lifecycle::RunOwnerRole::Runner)
            .is_none());
        assert!(requeued.execution_step_process().is_none());
        assert_eq!(
            serde_json::to_value(requeued.unmaterialized_admission()).unwrap()["state"],
            "queued"
        );
        assert_eq!(
            requeued.detached_admission(),
            Some(&agent_task_lifecycle::DetachedAdmission::Unmaterialized)
        );
        assert!(!requeued.is_stale_running());
        let next = current_intent(&store, subject);
        assert_eq!(next.epoch, claimed.epoch + 1);
        assert!(agent_task_lifecycle::detached_cook_admission_is_live(
            &requeued,
            chrono::Utc::now()
        ));
        // The superseded step can no longer act on the admission.
        assert!(!claimed.authorizes(&requeued));

        // Blocker clears: the requeued intent dispatches the admission once.
        struct Dispatch(Arc<AtomicUsize>);
        impl ExecutionStepTransport for Dispatch {
            fn admission(&self, _: Vec<String>, _: Option<String>) -> homeboy_core::Result<i32> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(0)
            }
        }
        let dispatched = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            execute_counted(
                &claimed.intent_id,
                &Arc::new(AtomicUsize::new(0)),
                &Dispatch(dispatched.clone())
            )
            .unwrap(),
            0
        );
        assert_eq!(
            dispatched.load(Ordering::SeqCst),
            0,
            "stale intent is inert"
        );
        execute_counted(
            &next.intent_id,
            &Arc::new(AtomicUsize::new(0)),
            &Dispatch(dispatched.clone()),
        )
        .unwrap();
        assert_eq!(dispatched.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.read_record(subject).unwrap().state(),
            RunExecutionState::Running
        );
    });
}

/// A claimed admission whose step is still alive is owned; nothing requeues it.
#[test]
fn live_claimed_cook_admission_is_not_requeued() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        let subject = "owner-live-admission";
        record_queued_admission(&store, home.path(), subject);
        let claimed = current_intent(&store, subject);
        assert!(store.claim_execution_admission(&claimed).unwrap());
        let record = store.read_record(subject).unwrap();
        assert!(!agent_task_lifecycle::has_orphaned_unmaterialized_cook_admission(&record));
        assert!(
            !agent_task_lifecycle::requeue_orphaned_unmaterialized_cook_admission_in_store(
                &store, subject
            )
            .unwrap()
        );
        assert_eq!(
            store.read_record(subject).unwrap().state(),
            RunExecutionState::Running
        );
    });
}

/// A process spawned by another thread briefly holds a copy of the subject
/// lock's descriptor. Once the step released the lock, that copy must not make
/// its terminal delivery look owned, which would drop the requeue.
#[test]
fn released_subject_lock_is_free_while_an_inherited_descriptor_is_open() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        let subject = "inherited-subject-lock";
        record_queued_admission(&store, home.path(), subject);
        let lock = try_execution_subject_lock_in_store(&store, subject)
            .unwrap()
            .unwrap();
        // A duplicate shares the open file description, as a forked copy does.
        let _inherited = lock.0.try_clone().unwrap();
        drop(lock);

        let (receipt, _) = unobserved_readiness_admission_tick(&store, subject);

        assert_eq!(receipt["disposition"], "runner_wait");
    });
}

#[test]
fn unobserved_readiness_requeues_until_the_bound_then_fails_with_evidence() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        let subject = "readiness-wait";
        record_queued_admission(&store, home.path(), subject);

        let (receipt, intent) = unobserved_readiness_admission_tick(&store, subject);

        assert_eq!(receipt["disposition"], "runner_wait");
        let record = store.read_record(subject).unwrap();
        assert_eq!(record.state(), RunExecutionState::Queued);
        let scheduling = &serde_json::to_value(record.execution_scheduling()).unwrap();
        assert_eq!(scheduling["recovery_failures"], 0);
        assert_eq!(
            scheduling["admission_wait"]["status"],
            "pending_resource_admission"
        );
        assert_eq!(
            scheduling["admission_wait"]["pending_admission_reason"],
            "readiness_unobserved"
        );
        assert_eq!(scheduling["admission_wait"]["consecutive_observations"], 1);
        assert_eq!(current_intent(&store, subject).epoch, intent.epoch + 1);

        // The first observation above started the wait. Only the twentieth
        // may exhaust it, and the terminal failure must retain the evidence.
        for observation in 2..=20 {
            let (receipt, _) = unobserved_readiness_admission_tick(&store, subject);
            let expected = if observation < 20 {
                "runner_wait"
            } else {
                "exhausted"
            };
            assert_eq!(
                receipt["disposition"], expected,
                "observation {observation}"
            );
        }
        let record = store.read_record(subject).unwrap();
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(
            serde_json::to_value(record.execution_scheduling()).unwrap()
                ["readiness_unobserved_observations"],
            20
        );
        let failure = &record.execution_step_failure().cloned().unwrap_or_default();
        assert!(failure["message"]
            .as_str()
            .unwrap()
            .contains("readiness: readiness_unobserved; reasons: daemon_freshness_unavailable"));
        assert_eq!(failure["readiness"]["state"], "readiness_unobserved");
        assert_eq!(
            failure["readiness"]["reasons"],
            serde_json::json!(["daemon_freshness_unavailable"])
        );
    });
}

#[test]
fn execution_step_substrate_refusal_fails() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        agent_task_lifecycle::submit_plan(&test_plan(), Some("lab-refusal-source")).unwrap();
        // The Lab refusal `lab_runner_availability_error` reports for a
        // `retry --run` whose selected runner cannot accept jobs.
        struct LabRefusal(&'static [&'static str]);
        impl ExecutionStepTransport for LabRefusal {
            fn admission(&self, _: Vec<String>, _: Option<String>) -> homeboy_core::Result<i32> {
                panic!("retry is not an initial admission")
            }
            fn queued_preflight(
                &self,
                _: &agent_task_lifecycle::AgentTaskRunRecord,
                _: &mut AgentTaskPlan,
                _: &ExecutionStepIntent,
            ) -> homeboy_core::Result<()> {
                let message = format!(
                    "Lab offload selected runner `homeboy-lab` for `agent-task cook/run-plan/retry --run`, but that runner cannot accept jobs (reasons: {})",
                    self.0.join(", ")
                );
                Err(homeboy_core::Error::new(
                    homeboy_core::ErrorCode::ValidationInvalidArgument,
                    message,
                    serde_json::json!({
                        "field": "runner",
                        "runner_availability": {
                            "selected": {"runner_id": "homeboy-lab", "capacity": 2, "active_job_count": 2},
                            "reasons": self.0,
                        },
                    }),
                ))
            }
        }
        for (retry_id, reasons) in [
            ("lab-refusal-substrate", &["not_connected"][..]),
            ("lab-refusal-stale", &["stale_daemon"][..]),
            ("lab-refusal-active", &["active_jobs_unavailable"][..]),
        ] {
            let retry = agent_task_lifecycle::retry_with_force_and_preflight_in_store(
                &store,
                "lab-refusal-source",
                Some(retry_id),
                true,
                &|_| Ok(()),
            )
            .unwrap();
            let intent = current_intent(&store, &retry.run_id);
            let error = execute_counted(
                &intent.intent_id,
                &Arc::new(AtomicUsize::new(0)),
                &LabRefusal(reasons),
            )
            .unwrap_err();
            let mut delivery = terminal_delivery(&intent);
            delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
            delivery.error = Some(serde_json::json!({
                "message": error.message,
                "details": error.details,
                "retryable": error.retryable,
            }));
            let receipt = consume_execution_terminal_in_store(&store, &delivery).unwrap();
            let record = store.read_record(&retry.run_id).unwrap();
            let failure = &record.execution_step_failure().cloned().unwrap_or_default();
            assert!(failure["message"]
                .as_str()
                .unwrap()
                .contains(&reasons.join(", ")));
            assert_eq!(
                failure["runner_availability"]["reasons"],
                serde_json::json!(reasons)
            );
            assert_eq!(receipt["disposition"], "failed");
            assert_eq!(record.state(), RunExecutionState::Failed);
        }
    });
}

#[test]
fn execution_step_runner_ineligible_deferrals_never_consume_recovery_budget() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        prepare_empty_admission("runner-wait-budget");
        for epoch in 1..=25 {
            let intent = current_intent(&store, "runner-wait-budget");
            let mut delivery = terminal_delivery(&intent);
            delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
            delivery.error = Some(serde_json::json!({
                "message": "pressure",
                "details": {"execution_step_disposition": "runner_ineligible", "runner_eligible": "homeboy-lab"},
            }));
            let receipt = consume_execution_terminal_in_store(&store, &delivery).unwrap();
            assert_eq!(receipt["disposition"], "runner_wait");
            let record = store.read_record("runner-wait-budget").unwrap();
            assert_eq!(record.state(), RunExecutionState::Queued);
            assert_eq!(
                serde_json::to_value(record.execution_scheduling()).unwrap()["recovery_failures"],
                0
            );
            let next = current_intent(&store, "runner-wait-budget");
            assert_eq!(next.epoch, epoch + 1);
            assert_eq!(next.recovery_attempt, 0);
            assert_eq!(next.step.env, intent.step.env);
            // #18058: an unpinned Cook refused by a busy Lab waits in the
            // daemon queue on the runner the refusal names.
            assert_eq!(next.runner.as_deref(), Some("homeboy-lab"));
            assert_eq!(
                next.step.wait.runner_eligible.as_deref(),
                Some("homeboy-lab")
            );
        }
    });
}

#[test]
fn execution_step_interrupted_materialization_retains_the_reserved_child_and_proves_zero_execution()
{
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let parent = "partial-materialization";
        let child = "partial-materialization-attempt-1";
        prepare_empty_admission(parent);
        agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
            &store, parent, child,
        )
        .unwrap();
        agent_task_lifecycle::submit_plan_in_store(&store, &test_plan(), Some(child)).unwrap();
        let before = store.read_record(child).unwrap();
        let delivery = terminal_delivery(&current_intent(&store, parent));
        consume_execution_terminal_in_store(&store, &delivery).unwrap();
        let recovered = store.read_record(parent).unwrap();
        assert_eq!(
            recovered
                .detached_handoff()
                .unwrap()
                .materializing_attempt_run_id
                .as_deref(),
            Some(child)
        );
        assert_eq!(
            serde_json::to_value(recovered.execution_scheduling()).unwrap()["recovery_failures"],
            1
        );
        assert_eq!(store.read_record(child).unwrap().revision, before.revision);
        // Once the exact child has reserved execution, a missing exit code may
        // not cause pre-publication replay. Existing interrupted-owner semantics
        // settle that child without creating a new initial admission.
        store
            .rewrite_record_for_test(child, |record| {
                record.set_provider_execution_for_test(
                    crate::agent_task_lifecycle::ProviderExecutionState::Succeeded,
                );
            })
            .unwrap();
        let delivery = terminal_delivery(&current_intent(&store, parent));
        let receipt = consume_execution_terminal_in_store(&store, &delivery).unwrap();
        assert_eq!(receipt["disposition"], "execution_owned");
        let after = store.read_record(parent).unwrap();
        assert_eq!(
            serde_json::to_value(after.execution_scheduling()).unwrap(),
            serde_json::to_value(recovered.execution_scheduling()).unwrap()
        );
    });
}

#[test]
fn execution_step_delivery_leaves_controller_staged_lab_attempt_to_its_controller_job() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let parent = "controller-staged";
        let child = "controller-staged-attempt-1";
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            parent,
            serde_json::json!({}),
            "queued",
            "test",
        )
        .unwrap();
        agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
            &store, parent, child,
        )
        .unwrap();
        agent_task_lifecycle::submit_plan_in_store(&store, &test_plan(), Some(child)).unwrap();
        // A detached Lab Cook's step exits once the controller staging job owns
        // the attempt, before any runner job or accepted handoff exists.
        store
            .rewrite_record_for_test(child, |record| {
                record.set_provider_execution_for_test(
                    crate::agent_task_lifecycle::ProviderExecutionState::Succeeded,
                );
                record.controller_record_for_test().staging_job =
                    Some(crate::agent_task_lifecycle::LabStagingJob {
                        job_id: "controller-job".to_string(),
                        runner_id: "homeboy-lab".to_string(),
                    });
            })
            .unwrap();
        let before = store.read_record(child).unwrap();
        let delivery = terminal_delivery(&current_intent(&store, parent));
        let receipt =
            super::execution_step::consume_execution_terminal_in_store(&store, &delivery).unwrap();
        assert_eq!(receipt["disposition"], "execution_owned");
        let after = store.read_record(child).unwrap();
        assert_eq!(after.revision, before.revision);
        assert!(!after.state().is_terminal(), "{:?}", after.state());
    });
}

#[test]
fn unmaterialized_admission_advances_as_its_first_attempt_materializes() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let parent = "advancing-admission";
        let child = "advancing-admission-attempt-1";
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            parent,
            serde_json::json!({}),
            "blocked_runner_unavailable",
            "no eligible Lab runner is currently available",
        )
        .unwrap();
        agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
            &store, parent, child,
        )
        .unwrap();
        let admission = &serde_json::to_value(
            store
                .read_record(parent)
                .unwrap()
                .unmaterialized_admission(),
        )
        .unwrap();
        assert_eq!(admission["state"], "materializing");
        assert_eq!(
            admission["reason"],
            format!("materializing attempt {child}")
        );

        agent_task_lifecycle::submit_plan_in_store(&store, &test_plan(), Some(child)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(&store, parent, 1, child).unwrap();
        let parent_record = store.read_record(parent).unwrap();
        // Materialization is the derived phase; the admission keeps its last
        // pre-materialization step rather than a duplicate `materialized` label.
        let admission = &serde_json::to_value(parent_record.unmaterialized_admission()).unwrap();
        assert_eq!(admission["state"], "materializing");
        assert_eq!(
            parent_record.detached_admission(),
            Some(&agent_task_lifecycle::DetachedAdmission::Materialized)
        );
    });
}

#[test]
fn materialized_attempt_prefers_its_own_notification_route_then_inherits() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let route = |thread| homeboy_core::notification_route::NotificationRoute {
            transport: "sample.run-completion".to_string(),
            route: format!("sample:v1:thread:{thread}"),
        };
        for (parent, child_route, expected) in [
            ("inherited-route", None, "16179"),
            ("explicit-route", Some("16180"), "16180"),
        ] {
            let child = format!("{parent}-attempt-1");
            agent_task_lifecycle::prepare_unmaterialized_cook_admission(
                parent,
                serde_json::json!({}),
                "queued",
                "test",
            )
            .unwrap();
            agent_task_lifecycle::persist_notification_route(parent, &route("16179")).unwrap();
            agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
                &store, parent, &child,
            )
            .unwrap();
            agent_task_lifecycle::submit_plan_in_store(&store, &test_plan(), Some(&child)).unwrap();
            if let Some(thread) = child_route {
                agent_task_lifecycle::persist_notification_route(&child, &route(thread)).unwrap();
            }

            agent_task_lifecycle::record_cook_attempt_in_store(&store, parent, 1, &child).unwrap();
            assert_eq!(
                agent_task_lifecycle::durable_notification_route(&child),
                Some(route(expected)),
                "{parent}"
            );
        }
    });
}

fn published_interrupted_delivery(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
) -> homeboy_core::daemon::step_job::StepTerminalDelivery {
    let parent = "lost-materialized";
    let child = "lost-materialized-attempt-1";
    prepare_empty_admission(parent);
    agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
        store, parent, child,
    )
    .unwrap();
    agent_task_lifecycle::submit_plan_in_store(store, &test_plan(), Some(child)).unwrap();
    agent_task_lifecycle::record_cook_attempt_in_store(store, parent, 1, child).unwrap();
    let mut delivery = terminal_delivery(&current_intent(store, parent));
    delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Failed;
    delivery.error = Some(serde_json::json!({
        "message": "step child was killed before it recorded an exit status",
        "details": {"step_outcome": "terminated_by_signal"}
    }));
    delivery
}

#[test]
fn execution_step_materialized_zero_execution_requeues_and_can_be_claimed_again() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let delivery = published_interrupted_delivery(&store);
        let child = "lost-materialized-attempt-1";
        assert_eq!(
            consume_execution_terminal_in_store(&store, &delivery).unwrap()["disposition"],
            "recovered"
        );
        let queued = store.read_record(child).unwrap();
        assert_eq!(queued.state(), RunExecutionState::Queued);
        assert!(queued.terminal_evidence().interrupted_owner.is_none());
        assert_eq!(queued.provider_executions_consumed(), 0);
        assert_eq!(
            queued
                .daemon_run_owner(agent_task_lifecycle::RunOwnerRole::RuntimeAdmission)
                .unwrap()
                .job_id,
            delivery.job_id
        );
        assert_eq!(
            serde_json::to_value(queued.execution_scheduling()).unwrap()["recovery_failures"],
            1
        );
        let intent = current_intent(&store, child);
        assert!(intent.authorizes(&queued));
        assert!(matches!(intent.mode, ExecutionStepMode::QueuedRun { .. }));
        // Re-delivering the parent loss cannot replace the child's new owner.
        consume_execution_terminal_in_store(&store, &delivery).unwrap();
        assert_eq!(store.read_record(child).unwrap().revision, queued.revision);
        agent_task_lifecycle::record_interrupted_local_owner_in_store(&store, child).unwrap();
        assert_eq!(
            store.read_record(child).unwrap().state(),
            RunExecutionState::Queued
        );
        let claimed =
            agent_task_lifecycle::claim_exact_execution_intent_in_store(&store, &intent, |_, _| {
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(claimed.run_id, child);
        assert_eq!(claimed.state(), RunExecutionState::Running);
        let calls = Arc::new(AtomicUsize::new(0));
        super::execution::run_claimed_loaded_plan_with_derived_cook_baseline_in_store(
            &store,
            store.read_controller_plan(child).unwrap(),
            child,
            Arc::new(CountingExecutor {
                calls: calls.clone(),
            }),
            None,
            None,
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn execution_step_materialized_remote_zero_execution_is_not_replayed() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let delivery = published_interrupted_delivery(&store);
        let child = "lost-materialized-attempt-1";
        store
            .rewrite_record_for_test(child, |record| {
                record.controller_record_for_test().staging_job =
                    Some(crate::agent_task_lifecycle::LabStagingJob {
                        job_id: "staging-job".to_string(),
                        runner_id: "homeboy-lab".to_string(),
                    });
            })
            .unwrap();
        let before = store.read_record(child).unwrap();
        assert_eq!(
            consume_execution_terminal_in_store(&store, &delivery).unwrap()["disposition"],
            "execution_owned"
        );
        assert_eq!(store.read_record(child).unwrap().revision, before.revision);
    });
}

#[test]
fn execution_step_materialized_provider_progress_still_interrupts_owner() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let delivery = published_interrupted_delivery(&store);
        let child = "lost-materialized-attempt-1";
        store
            .rewrite_record_for_test(child, |record| {
                record.set_provider_execution_for_test(
                    crate::agent_task_lifecycle::ProviderExecutionState::Succeeded,
                );
            })
            .unwrap();
        assert_eq!(
            consume_execution_terminal_in_store(&store, &delivery).unwrap()["disposition"],
            "execution_owned"
        );
        let record = store.read_record(child).unwrap();
        assert!(record.state().is_terminal());
        assert!(record.terminal_evidence().interrupted_owner.is_some());
        assert!(
            serde_json::to_value(record.execution_scheduling()).unwrap()["runtime_deferred"]
                .is_null()
        );
    });
}

#[test]
fn execution_step_materialized_recovery_exhaustion_retains_interrupted_diagnostic() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let delivery = published_interrupted_delivery(&store);
        let child = "lost-materialized-attempt-1";
        store
            .rewrite_record_for_test(child, |record| {
                record.execution_step_for_test().scheduling =
                    Some(crate::agent_task_lifecycle::ExecutionScheduling {
                        recovery_failures: 19,
                        ..Default::default()
                    });
            })
            .unwrap();
        consume_execution_terminal_in_store(&store, &delivery).unwrap();
        let record = store.read_record(child).unwrap();
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert!(record.terminal_evidence().interrupted_owner.is_some());
        assert!(
            serde_json::to_value(record.execution_scheduling()).unwrap()["runtime_deferred"]
                .is_null()
        );
    });
}

#[test]
fn execution_step_published_admission_delivery_preserves_child_deferral_custody() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        let parent = "published-admission";
        let child = "published-admission-attempt-1";
        prepare_empty_admission(parent);
        let mut delivery = terminal_delivery(&current_intent(&store, parent));
        agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
            &store, parent, child,
        )
        .unwrap();
        agent_task_lifecycle::submit_plan_in_store(&store, &test_plan(), Some(child)).unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(&store, parent, 1, child).unwrap();
        assert!(
            agent_task_lifecycle::defer_cook_runtime_admission_in_store(&store, child, None)
                .unwrap()
        );
        let before = store.read_record(child).unwrap();
        delivery.outcome = homeboy_core::daemon::step_job::StepTerminalOutcome::Exited;
        delivery.exit_code = Some(75);
        delivery.error = None;
        assert_eq!(
            consume_execution_terminal_in_store(&store, &delivery).unwrap()["disposition"],
            "published"
        );
        let after = store.read_record(child).unwrap();
        assert_eq!(after.revision, before.revision);
        assert_eq!(after.state(), RunExecutionState::Queued);
        assert_eq!(
            serde_json::to_value(after.execution_scheduling()).unwrap(),
            serde_json::to_value(before.execution_scheduling()).unwrap()
        );
    });
}

#[test]
fn cook_usage_reads_scheduler_rotation_metadata_and_decrements_budget() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut plan = test_plan();
    plan.options.retry.max_attempts = 1;
    plan.options.execution_budget =
        crate::agent_task_scheduler::AgentTaskExecutionBudget::new(3, 0, 1);
    plan.options.rotation = Some(AgentTaskProviderRotationPolicy {
        entries: vec![AgentTaskProviderRotationEntry {
            backend: Some("fallback".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    });
    let aggregate = AgentTaskScheduler::new(Arc::new(RotationThenSuccess {
        calls: Arc::clone(&calls),
    }))
    .run(plan);

    let usage = execution_budget_usage(&aggregate);
    let mut budget = crate::agent_task_scheduler::AgentTaskExecutionBudget::new(3, 0, 1);
    budget.deadline_unix_ms = Some(u64::MAX);
    let remaining = budget_remaining(&budget, usage).expect("remaining total budget");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(usage.executions, 2);
    assert_eq!(usage.provider_rotations, 1);
    assert_eq!(remaining.max_provider_executions, 1);
    assert_eq!(remaining.max_provider_rotations, 0);
    assert_eq!(remaining.deadline_unix_ms, budget.deadline_unix_ms);
}

/// One execution is one started attempt of a task, whatever it logged.
#[test]
fn cook_usage_counts_started_attempts_not_events() {
    const RETRY: &str = "agent_task.retry_attempt";
    const REFUSED: &str = crate::agent_task_provider::CARGO_CACHE_UNAVAILABLE;
    for (name, running, diagnostics, executions, retries) in [
        ("one execution", &[("a", 1)][..], &[][..], 1, 0),
        ("deadline expired", &[("a", 1), ("a", 1)], &[], 1, 0),
        (
            "timed out, then retried",
            &[("a", 1), ("a", 1), ("a", 2)],
            &[RETRY],
            2,
            1,
        ),
        ("two tasks", &[("a", 1), ("b", 1)], &[], 2, 0),
        ("refused Cargo admission", &[("a", 1)], &[REFUSED], 0, 0),
        (
            "retried, then refused",
            &[("a", 1), ("a", 2)],
            &[RETRY, REFUSED],
            1,
            1,
        ),
    ] {
        let aggregate: crate::agent_task_schedule::AgentTaskAggregate =
            serde_json::from_value(serde_json::json!({
                "plan_id": "usage",
                "totals": {"succeeded": 0, "failed": 1, "cancelled": 0, "skipped": 0},
                "outcomes": [{
                    "task_id": "a",
                    "status": "failed",
                    "diagnostics": diagnostics
                        .iter()
                        .map(|class| serde_json::json!({"class": class, "message": "fixture"}))
                        .collect::<Vec<_>>(),
                }],
                "events": running
                    .iter()
                    .map(|(task, attempt)| {
                        serde_json::json!({"task_id": task, "state": "running", "attempt": attempt})
                    })
                    .collect::<Vec<_>>(),
            }))
            .unwrap();
        let usage = execution_budget_usage(&aggregate);
        assert_eq!(usage.executions, executions, "{name}");
        assert_eq!(usage.same_provider_retries, retries, "{name}");
    }
}

#[test]
fn terminal_executor_matches_the_authoritative_terminal_identity() {
    let rotated_outcome = serde_json::json!({
        "provider_rotation": {
            "attempts": [{
                "attempt": 1,
                "rotation_index": 0,
                "backend": "rotated",
                "selector": "terminal-selector",
                "model": "terminal-model",
                "status": "succeeded",
                "summary": null
            }]
        }
    });
    let durable = |backend: &str, model: &str| {
        let state = agent_task_lifecycle::ProviderExecutionState::Succeeded;
        vec![agent_task_lifecycle::ProviderExecutionEntry {
            backend: backend.to_string(),
            model: Some(model.to_string()),
            ..agent_task_lifecycle::ProviderExecutionEntry::for_test(
                "run",
                "service-task",
                1,
                state,
            )
        }]
    };
    let mut plan = test_plan();
    plan.tasks[0].executor.model = Some("initial-model".to_string());
    let initial = plan.tasks[0].executor.clone();
    let mut rotated = initial.clone();
    rotated.backend = "rotated".to_string();
    rotated.selector = Some("terminal-selector".to_string());
    rotated.model = Some("terminal-model".to_string());
    let normalized = serde_json::json!({
        "executor": { "backend": "test", "selector": "service", "model": "initial-model" }
    });

    for (case, outcome, durable, follow_up, expected) in [
        (
            "durable execution stands in for an absent outcome executor",
            serde_json::json!({}),
            durable("test", "initial-model"),
            &initial,
            Some(true),
        ),
        (
            "normalized outcome identity",
            normalized.clone(),
            Vec::new(),
            &initial,
            Some(true),
        ),
        (
            "rotated terminal identity, not the initial plan",
            rotated_outcome.clone(),
            durable("rotated", "terminal-model"),
            &rotated,
            Some(true),
        ),
        (
            "initial plan executor after rotation",
            rotated_outcome.clone(),
            durable("rotated", "terminal-model"),
            &initial,
            Some(false),
        ),
        (
            "durable execution conflicts with the outcome",
            rotated_outcome,
            durable("other", "terminal-model"),
            &initial,
            None,
        ),
        (
            "durable execution conflicts with a normalized outcome",
            normalized,
            durable("other", "initial-model"),
            &initial,
            None,
        ),
        (
            "no authority at all",
            serde_json::json!({}),
            Vec::new(),
            &initial,
            None,
        ),
    ] {
        assert_eq!(
            terminal_executor_matches(&aggregate_with_outcome(outcome), &plan, &durable, follow_up),
            expected,
            "{case}"
        );
    }
}

#[test]
fn cook_remediation_reserves_the_actual_provider_category_before_launch() {
    let no_retry = crate::agent_task_scheduler::AgentTaskExecutionBudget::new(2, 0, 2);
    assert_eq!(
        reserve_remediation_budget(&no_retry, true).expect_err("same provider needs retry budget"),
        "max_same_provider_retries"
    );

    let one_retry = crate::agent_task_scheduler::AgentTaskExecutionBudget::new(2, 1, 2);
    let reservation = reserve_remediation_budget(&one_retry, true).expect("one retry reserved");
    assert_eq!(reservation.same_provider_retries, 1);
    let exhausted = crate::agent_task_scheduler::AgentTaskExecutionBudget::new(1, 0, 2);
    assert_eq!(
        reserve_remediation_budget(&exhausted, true).expect_err("second retry blocked"),
        "max_same_provider_retries"
    );

    let after_rotation = crate::agent_task_scheduler::AgentTaskExecutionBudget::new(1, 1, 0);
    assert_eq!(
        reserve_remediation_budget(&after_rotation, false).expect_err("rotation blocked"),
        "max_provider_rotations"
    );
}

#[test]
fn cook_budget_preflight_rejects_unfunded_attempts_and_form_remediation() {
    let default_provider_budget =
        crate::agent_task_scheduler::AgentTaskExecutionBudget::new(1, 0, 0);
    let error = validate_effective_cook_budget(3, &default_provider_budget)
        .expect_err("three Cook attempts require three provider executions");
    assert!(
        error.message.contains("--max-attempts 3"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("--max-provider-executions 3 --max-same-provider-retries 2"),
        "{}",
        error.message
    );

    let rotations_only = crate::agent_task_scheduler::AgentTaskExecutionBudget::new(3, 0, 2);
    let error = validate_effective_cook_budget(3, &rotations_only)
        .expect_err("required form remediation cannot rotate providers");
    assert!(
        error.message.contains("review-form retries"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("2 configured provider rotations cannot replace"),
        "{}",
        error.message
    );

    assert_eq!(
        validate_effective_cook_budget(
            3,
            &crate::agent_task_scheduler::AgentTaskExecutionBudget::new(3, 2, 0),
        )
        .expect("funded Cook budget")
        .requested_attempts,
        3
    );
}

#[test]
fn cook_retry_intent_derives_funded_budgets_and_rejects_underfunded_caps() {
    let derived = resolve_cook_budget(2, 0, None, None).expect("derived budget");
    assert_eq!(derived.requested_attempts, 2);
    assert_eq!(derived.provider_executions, 2);
    assert_eq!(derived.same_provider_remediations, 1);
    assert_eq!(derived.provider_rotations, 0);
    assert_eq!(
        resolve_cook_budget(2, 0, Some(2), Some(1)).expect("compatible explicit budget"),
        derived
    );

    let rotation = resolve_cook_budget(2, 2, None, None).expect("derived rotation budget");
    assert_eq!(rotation.provider_executions, 4);
    assert_eq!(rotation.same_provider_remediations, 1);
    assert_eq!(rotation.provider_rotations, 2);

    for (case, (attempts, rotations, executions, retries), field, message) in [
        (
            "execution cap removes configured fallbacks",
            (1, 2, Some(1), None),
            "max-provider-executions",
            "2 configured provider rotation(s)",
        ),
        (
            "rotation needs its own execution allowance",
            (2, 1, Some(2), Some(1)),
            "max-provider-executions",
            "--max-provider-executions 3 --max-same-provider-retries 1",
        ),
        (
            "gate remediation slot explicitly disabled",
            (2, 0, None, Some(0)),
            "max-same-provider-retries",
            "--max-provider-executions 2 --max-same-provider-retries 1",
        ),
    ] {
        let error = resolve_cook_budget(attempts, rotations, executions, retries).expect_err(case);
        assert_eq!(error.details["field"], field, "{case}");
        assert!(error.message.contains(message), "{case}: {}", error.message);
    }
}

#[test]
fn service_run_loaded_plan_persists_durable_lifecycle() {
    with_isolated_home(|_| {
        let result = run_loaded_plan(
            test_plan(),
            Some("service-run"),
            Arc::new(SucceedingExecutor),
        )
        .expect("service run completed");
        let record = lifecycle_status("service-run").expect("status persisted");

        assert_eq!(result.exit_code, 0);
        assert_eq!(record.state(), RunExecutionState::Succeeded);
        assert_eq!(record.tasks[0].state(), ControlPlaneState::Succeeded);
        assert!(record.totals.is_some());
        assert_eq!(record.provider_executions_consumed(), 1);
        let runtime = record.provider_runtime();
        assert_eq!(runtime.len(), 1);
        assert_eq!(
            runtime[0].state,
            homeboy_core::run_lifecycle_record::ProviderRuntimeState::Succeeded
        );
        assert_eq!(
            runtime[0].metadata["evidence_source"],
            "durable_provider_execution"
        );
    });
}

#[test]
fn provider_execution_reservation_is_exactly_once_and_terminal() {
    with_isolated_home(|_| {
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some("provider-reservation"))
            .expect("run submitted");
        let task = &plan.tasks[0];

        assert_eq!(
            agent_task_lifecycle::reserve_provider_execution_in_store(
                &test_lifecycle_store(),
                "provider-reservation",
                task,
                1
            )
            .expect("first reservation"),
            agent_task_lifecycle::ProviderExecutionReservation::Acquired
        );
        assert_eq!(
            agent_task_lifecycle::reserve_provider_execution_in_store(
                &test_lifecycle_store(),
                "provider-reservation",
                task,
                1
            )
            .expect("restart observes reservation"),
            agent_task_lifecycle::ProviderExecutionReservation::AlreadyReserved
        );
        let calls = Arc::new(AtomicUsize::new(0));
        AgentTaskScheduler::new(Arc::new(CountingExecutor {
            calls: Arc::clone(&calls),
        }))
        .with_run_id("provider-reservation")
        .run(plan.clone());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "an existing reservation must be reconciled, never redispatched"
        );
        agent_task_lifecycle::record_provider_execution_terminal_in_store(
            &test_lifecycle_store(),
            "provider-reservation",
            &task.task_id,
            1,
            agent_task_lifecycle::ProviderExecutionState::Cancelled,
        )
        .expect("terminal cancellation recorded");

        let record = lifecycle_status("provider-reservation").expect("durable record");
        assert_eq!(record.provider_executions_consumed(), 1);
        assert_eq!(
            record.provider_executions()[0].state,
            crate::agent_task_lifecycle::ProviderExecutionState::Cancelled
        );
    });
}

#[test]
fn local_reservation_advances_heartbeat_to_execution_start() {
    // A local (in-process) cook must advance its heartbeat when the provider
    // execution is reserved, so `status` can distinguish an active
    // provider from a hung preflight instead of showing the submission-time
    // heartbeat for the whole run (#8396).
    with_isolated_home(|_| {
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some("local-heartbeat")).expect("run submitted");
        let task = &plan.tasks[0];

        agent_task_lifecycle::reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            "local-heartbeat",
            task,
            1,
        )
        .expect("reservation acquired");

        let record = lifecycle_status("local-heartbeat").expect("durable record");
        let started_at = record.provider_executions()[0].started_at.as_str();
        assert_eq!(
            record.updated_at.as_deref(),
            Some(started_at),
            "the run's last write should advance to provider-execution start for a local cook"
        );

        // Provider progress keeps advancing it, so a provider working past
        // the workflow stall bound is not reported silent.
        agent_task_lifecycle::rewrite_record_for_test("local-heartbeat", |record| {
            record.updated_at = Some("2026-01-01T00:00:00Z".to_string());
        })
        .expect("age the heartbeat");
        agent_task_lifecycle::record_provider_execution_progress(
            "local-heartbeat",
            &task.task_id,
            1,
            agent_task_lifecycle::ProviderHeartbeatSource::RuntimeOutput,
        )
        .expect("progress recorded");
        let record = lifecycle_status("local-heartbeat").expect("durable record");
        let heartbeat = record.provider_executions()[0]
            .heartbeat_at
            .as_deref()
            .expect("provider heartbeat recorded");
        assert_eq!(record.updated_at.as_deref(), Some(heartbeat));
        let progress =
            super::cook_step::workflow_cook_progress("local-heartbeat").expect("workflow progress");
        assert_eq!(progress["updated_at"], heartbeat);
    });
}

#[test]
fn local_provider_execution_observes_its_durable_running_boundary() {
    with_isolated_home(|_| {
        let observed = Arc::new(Mutex::new(None));
        run_loaded_plan(
            test_plan(),
            Some("local-provider-boundary"),
            Arc::new(LocalBoundaryExecutor {
                run_id: "local-provider-boundary".to_string(),
                observed: Arc::clone(&observed),
            }),
        )
        .expect("local provider run completes");

        assert_eq!(
            observed.lock().expect("provider boundary").as_ref(),
            Some(&Value::String("running".to_string()))
        );
    });
}

#[test]
fn concurrent_schedulers_dispatch_one_reserved_provider_execution() {
    with_isolated_home(|_| {
        let plan = test_plan();
        agent_task_lifecycle::submit_plan(&plan, Some("concurrent-provider-reservation"))
            .expect("run submitted");
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();
        for _ in 0..2 {
            let plan = plan.clone();
            let calls = Arc::clone(&calls);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                AgentTaskScheduler::new(Arc::new(CountingExecutor { calls }))
                    .with_run_id("concurrent-provider-reservation")
                    .run(plan)
            }));
        }
        for thread in threads {
            let _ = thread.join().expect("scheduler thread completes");
        }

        let record = lifecycle_status("concurrent-provider-reservation").expect("durable record");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(record.provider_executions_consumed(), 1);
    });
}

#[test]
fn lab_handoff_run_plan_executes_with_runner_provenance_after_transport_is_consumed() {
    with_isolated_home(|_| {
        let execution_runner = homeboy_core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV;
        let transport_runner = homeboy_runner_contract::RUNNER_ID_ENV;
        let previous_execution_runner = std::env::var_os(execution_runner);
        let previous_transport_runner = std::env::var_os(transport_runner);
        std::env::set_var(execution_runner, "homeboy-lab");
        std::env::remove_var(transport_runner);

        agent_task_lifecycle::submit_plan(&test_plan(), Some("lab-handoff-run-plan"))
            .expect("staged runner record");
        agent_task_lifecycle::record_runner_job_identity(
            "lab-handoff-run-plan",
            "homeboy-lab",
            "foreground-daemon-job",
        )
        .expect("foreground daemon binds its job before run-plan");
        let command = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "run-plan".to_string(),
        ];
        agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
            run_id: "lab-handoff-run-plan",
            runner_id: "homeboy-lab",
            runner_job_id: "foreground-daemon-job",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        })
        .expect("foreground daemon accepts the Lab handoff before run-plan");

        let result = run_loaded_plan(
            test_plan(),
            Some("lab-handoff-run-plan"),
            Arc::new(SucceedingExecutor),
        )
        .expect("runner-local provider execution starts without a nested daemon connection");
        assert_eq!(
            agent_task_lifecycle::execution_runner_id().as_deref(),
            Some("homeboy-lab")
        );

        match previous_execution_runner {
            Some(value) => std::env::set_var(execution_runner, value),
            None => std::env::remove_var(execution_runner),
        }
        match previous_transport_runner {
            Some(value) => std::env::set_var(transport_runner, value),
            None => std::env::remove_var(transport_runner),
        }

        assert_eq!(result.exit_code, 0);
        assert_eq!(result.value.totals.succeeded, 1);
        let record =
            lifecycle_status("lab-handoff-run-plan").expect("completed runner-local record");
        assert_eq!(record.runner_job_id(), Some("foreground-daemon-job"));
        assert_eq!(
            record.lab_handoff().expect("accepted daemon handoff").state,
            agent_task_lifecycle::AgentTaskLabHandoffState::Accepted
        );
    });
}

#[test]
fn lab_runner_handoff_materializes_the_run_before_preparation_failure() {
    with_isolated_home(|_| {
        let mut plan = test_plan();
        plan.tasks[0]
            .executor
            .secret_env
            .push("__HOMEBOY_TEST_MISSING_LAB_RUNNER_HANDOFF_SECRET__".to_string());
        std::env::remove_var("__HOMEBOY_TEST_MISSING_LAB_RUNNER_HANDOFF_SECRET__");

        let error = run_loaded_plan(
            plan,
            Some("controller-proxy-interrupted-lab-runner-handoff"),
            Arc::new(SucceedingExecutor),
        )
        .expect_err("runner preparation fails after receiving the durable plan");
        let record = lifecycle_status("controller-proxy-interrupted-lab-runner-handoff")
            .expect("runner-scoped status resolves from its materialized record");
        let log = agent_task_lifecycle::logs("controller-proxy-interrupted-lab-runner-handoff")
            .expect("runner-scoped logs resolve from its materialized record");
        let recovery = run_submitted(
            "controller-proxy-interrupted-lab-runner-handoff".to_string(),
            Arc::new(SucceedingExecutor),
        )
        .expect("runner-scoped run resolves the materialized terminal record");

        assert_eq!(error.code.as_str(), "validation.invalid_argument");
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(record.tasks[0].state(), ControlPlaneState::Failed);
        assert!(!log.events.is_empty());
        assert_eq!(recovery.exit_code, 1);
        assert_eq!(
            record.runner_phase().failure()["phase"],
            "prepare_plan_for_execution"
        );
        assert!(agent_task_lifecycle::load_plan(&record.run_id).is_ok());
    });
}

#[test]
fn runner_exec_materializes_the_run_before_incomplete_harvest_transport_failure() {
    with_isolated_home(|_| {
        let source_env = homeboy_core::observation::SOURCE_SNAPSHOT_METADATA_ENV;
        let lab_env = homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV;
        let previous_source = std::env::var_os(source_env);
        let previous_lab = std::env::var_os(lab_env);
        std::env::set_var(source_env, "{}");
        std::env::remove_var(lab_env);

        let error = run_loaded_plan(
            test_plan(),
            Some("runner-exec-incomplete-harvest-transport"),
            Arc::new(SucceedingExecutor),
        )
        .expect_err("runner exec source metadata requires paired Lab transport");

        match previous_source {
            Some(value) => std::env::set_var(source_env, value),
            None => std::env::remove_var(source_env),
        }
        match previous_lab {
            Some(value) => std::env::set_var(lab_env, value),
            None => std::env::remove_var(lab_env),
        }

        let record = lifecycle_status("runner-exec-incomplete-harvest-transport")
            .expect("pre-execution failure remains inspectable");
        assert_eq!(error.code.as_str(), "validation.invalid_argument");
        assert!(error.message.contains("incomplete Lab snapshot transport"));
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(
            record.runner_phase().failure()["phase"],
            "validate_harvest_transport"
        );
    });
}

#[test]
fn submitted_terminal_runs_reuse_durable_evidence_without_reexecution() {
    with_isolated_home(|_| {
        for (run_id, expected_exit_code) in [("terminal-succeeded", 0), ("terminal-failed", 1)] {
            if run_id == "terminal-succeeded" {
                run_loaded_plan(test_plan(), Some(run_id), Arc::new(SucceedingExecutor))
                    .expect("succeeded run completed");
            } else {
                run_loaded_plan(test_plan(), Some(run_id), Arc::new(TimeoutExecutor))
                    .expect("failed run completed");
            }

            let observed_request = Arc::new(Mutex::new(None));
            let result = run_submitted(
                run_id.to_string(),
                Arc::new(CapturingExecutor {
                    observed_request: Arc::clone(&observed_request),
                }),
            )
            .expect("terminal run returns its durable aggregate");

            assert_eq!(result.exit_code, expected_exit_code);
            assert!(observed_request.lock().expect("executor lock").is_none());
        }
    });
}

#[test]
fn cancelled_terminal_run_is_not_reexecuted_without_durable_aggregate() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&test_plan(), Some("terminal-cancelled"))
            .expect("run submitted");
        agent_task_lifecycle::cancel_run("terminal-cancelled", Some("test cancellation"))
            .expect("run cancelled");

        let observed_request = Arc::new(Mutex::new(None));
        let error = run_submitted(
            "terminal-cancelled".to_string(),
            Arc::new(CapturingExecutor {
                observed_request: Arc::clone(&observed_request),
            }),
        )
        .expect_err("cancelled run has no aggregate to reuse");

        assert_eq!(error.code.as_str(), "validation.invalid_argument");
        assert!(error.message.contains("terminal with state Cancelled"));
        assert!(observed_request.lock().expect("executor lock").is_none());
    });
}

#[test]
fn submitted_incomplete_run_still_executes_for_recovery() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&test_plan(), Some("incomplete-queued"))
            .expect("run submitted");

        let observed_request = Arc::new(Mutex::new(None));
        let result = run_submitted(
            "incomplete-queued".to_string(),
            Arc::new(CapturingExecutor {
                observed_request: Arc::clone(&observed_request),
            }),
        )
        .expect("queued run recovers through normal execution");

        assert_eq!(result.exit_code, 0);
        assert!(observed_request.lock().expect("executor lock").is_some());
        assert_eq!(
            lifecycle_status("incomplete-queued")
                .expect("status")
                .state(),
            RunExecutionState::Succeeded
        );
    });
}

#[test]
fn submitted_run_persists_and_executes_its_admitted_fallback_route() {
    with_isolated_home(|_| {
        let fake = crate::agent_task_provider::test_pi::FakePi::with_probes(
            "exit 99",
            "printf 'test-pi\\n'",
            "printf 'test fallback\\n'",
        );
        let provider = fake.provider();
        let catalog = crate::agent_task_provider::AgentTaskProviderCatalog {
            providers: vec![provider],
            ..Default::default()
        };
        let mut plan = test_plan();
        plan.tasks[0].executor = fake.request("fixture").executor;
        plan.options.rotation = Some(AgentTaskProviderRotationPolicy {
            entries: vec![AgentTaskProviderRotationEntry {
                model: Some("test/fallback".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let observed_request = Arc::new(Mutex::new(None));
        agent_task_lifecycle::submit_plan(&plan, Some("submitted-fallback"))
            .expect("submitted plan");

        run_submitted_with_timeout_and_catalog(
            "submitted-fallback".to_string(),
            None,
            Arc::new(CapturingExecutor {
                observed_request: Arc::clone(&observed_request),
            }),
            &catalog,
        )
        .expect("admitted fallback executes");

        assert_eq!(
            observed_request
                .lock()
                .expect("observed request")
                .as_ref()
                .and_then(|request| request.executor.model()),
            Some("test/fallback")
        );
        let persisted = agent_task_lifecycle::load_plan("submitted-fallback").expect("plan");
        assert_eq!(persisted.tasks[0].executor.model(), Some("test/fallback"));
        assert_eq!(
            persisted.tasks[0]
                .provider_readiness_routing
                .as_ref()
                .and_then(|routing| routing.next_rotation_index),
            Some(1)
        );
    });
}

#[test]
fn submitted_run_admission_denial_never_enters_running_or_spends_budget() {
    with_isolated_home(|_| {
        let missing = "__HOMEBOY_TEST_MISSING_SUBMITTED_ADMISSION_SECRET__";
        std::env::remove_var(missing);
        let mut plan = test_plan();
        plan.tasks[0].executor.secret_env.push(missing.to_string());
        agent_task_lifecycle::submit_plan(&plan, Some("submitted-missing-secret"))
            .expect("submitted plan");

        let error = run_submitted_with_timeout_and_catalog(
            "submitted-missing-secret".to_string(),
            None,
            Arc::new(SucceedingExecutor),
            &crate::agent_task_provider::AgentTaskProviderCatalog::default(),
        )
        .expect_err("missing secret blocks admission");
        let record = lifecycle_status("submitted-missing-secret").expect("durable failure");

        assert_eq!(error.code.as_str(), "validation.invalid_argument");
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_ne!(record.lifecycle.execution.state, RunExecutionState::Running);
        assert_eq!(
            record.runner_phase().failure()["phase"],
            "admit_plan_provider_dispatchability"
        );
        assert!(record.provider_executions().is_empty());
    });
}

#[test]
fn service_persists_timed_out_run_record_and_evidence_refs() {
    with_isolated_home(|_| {
        let result = run_loaded_plan(
            test_plan(),
            Some("service-timeout"),
            Arc::new(TimeoutExecutor),
        )
        .expect("timeout run completed");
        let record = lifecycle_status("service-timeout").expect("status persisted");
        let artifacts = artifacts("service-timeout").expect("artifacts persisted");

        assert_eq!(result.exit_code, 1);
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(record.tasks[0].state(), ControlPlaneState::TimedOut);
        assert_eq!(record.totals.as_ref().expect("totals").timed_out, 1);
        assert!(record.totals.is_some());
        assert_eq!(record.provider_executions_consumed(), 1);
        assert_eq!(
            record.provider_executions()[0].state,
            crate::agent_task_lifecycle::ProviderExecutionState::TimedOut
        );
        assert_eq!(
            record.provider_runtime()[0].state,
            homeboy_core::run_lifecycle_record::ProviderRuntimeState::TimedOut
        );
        assert!(record
            .artifact_refs
            .iter()
            .any(|artifact| artifact.kind == "executor-result"));
        assert!(artifacts
            .evidence_refs
            .iter()
            .any(|evidence| evidence.kind == "executor-result"));
    });
}

#[test]
fn persisted_timeout_candidate_is_admitted_for_continuation() {
    with_isolated_home(|_| {
        let workspace = tempfile::tempdir().expect("workspace");
        create_git_repo(workspace.path());
        let mut plan = test_plan();
        plan.tasks[0].workspace.root = Some(workspace.path().display().to_string());
        plan.tasks[0].limits.timeout_ms = Some(1);

        let result = run_loaded_plan(
            plan,
            Some("service-timeout-candidate"),
            Arc::new(TimeoutAfterWritingPatchExecutor),
        )
        .expect("timeout candidate run completed");
        assert_eq!(result.exit_code, 0);

        let lifecycle_store = test_lifecycle_store();
        let aggregate = lifecycle_store
            .read_aggregate("service-timeout-candidate")
            .expect("persisted aggregate");
        let outcome = aggregate.outcomes.first().expect("timeout outcome");
        assert_eq!(outcome.status, AgentTaskOutcomeStatus::CandidateRecoverable);
        assert!(outcome.candidate.is_some(), "{outcome:#?}");
        // Harvest retains the immutable base..candidate diff as durable patch
        // evidence for a timed-out committed candidate (#16521).
        assert!(outcome
            .artifacts
            .iter()
            .any(|artifact| artifact.kind == "patch"));
    });
}

#[test]
fn service_normalizes_resolved_component_worktree_plan() {
    let mut plan = test_plan();
    plan.tasks[0].workspace.kind = Some("component-worktree".to_string());
    plan.tasks[0].workspace.component_id = Some("homeboy".to_string());
    plan.tasks[0].workspace.materialization = serde_json::json!({
        "resolved_root": "/tmp/homeboy@service"
    });

    normalize_plan_workspaces(&mut plan).expect("workspace normalized");

    assert!(plan.tasks[0].workspace.kind.is_none());
    assert_eq!(plan.tasks[0].workspace.slug.as_deref(), Some("homeboy"));
    assert_eq!(
        plan.tasks[0].workspace.root.as_deref(),
        Some("/tmp/homeboy@service")
    );
    assert_eq!(
        plan.tasks[0].workspace.mode,
        AgentTaskWorkspaceMode::Existing
    );
    assert!(plan.tasks[0].workspace.materialization.is_null());
}

#[test]
fn run_plan_record_run_id_preparation_preserves_component_worktree_branch_for_discovery() {
    with_isolated_home(|home| {
        let repo = home.path().join("fixture");
        create_git_repo(&repo);
        write_component_registration(home.path(), "fixture", &repo);
        let observed_request = Arc::new(Mutex::new(None));
        let mut plan = test_plan();
        plan.tasks[0].workspace.kind = Some("component-worktree".to_string());
        plan.tasks[0].workspace.component_id = Some("fixture".to_string());
        plan.tasks[0].workspace.branch = Some("fix/service-task".to_string());
        plan.tasks[0].workspace.base_ref = Some("HEAD".to_string());
        plan.tasks[0].workspace.cleanup = Some("preserve".to_string());
        plan.tasks[0].source_refs = vec![AgentTaskSourceRef {
            kind: "task".to_string(),
            uri: "https://example.com/tasks/123".to_string(),
            revision: None,
        }];

        let result = run_loaded_plan(
            plan,
            Some("service-materialized-worktree"),
            Arc::new(CapturingExecutor {
                observed_request: Arc::clone(&observed_request),
            }),
        )
        .expect("run-plan completed");
        let observed = observed_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("provider saw request");
        let record = worktree::resolve("fixture@fix-service-task").expect("worktree record");

        assert_eq!(result.exit_code, 0);
        assert_eq!(
            record.run_id.as_deref(),
            Some("service-materialized-worktree")
        );
        assert_eq!(
            record.task_url.as_deref(),
            Some("https://example.com/tasks/123")
        );
        assert_eq!(
            record.cleanup_policy,
            worktree::CleanupPolicy::PreserveOnFailure
        );
        assert_eq!(observed.workspace.mode, AgentTaskWorkspaceMode::Existing);
        // Provider dispatch runs in an isolated per-attempt detached worktree
        // derived from the managed component worktree, so a timed-out provider
        // cannot contaminate a later rotation (#8092). The managed worktree
        // stays the preflight source of truth (its metadata is preserved
        // below), but the provider must NOT be pointed straight at it.
        let observed_root = observed
            .workspace
            .root
            .as_deref()
            .expect("provider received a workspace root");
        assert_ne!(
            observed_root, record.worktree_path,
            "provider must run in an isolated attempt worktree, not the managed worktree"
        );
        assert!(
            observed_root.contains("controller-scratch/attempts"),
            "attempt worktree should live under the registered controller scratch root, got {observed_root}"
        );
        assert!(observed.workspace.attempt.is_some());
        assert_eq!(observed.workspace.slug.as_deref(), Some("fixture"));
        assert!(observed.workspace.kind.is_none());
        assert!(observed.workspace.component_id.is_none());
        assert_eq!(observed.workspace.cleanup.as_deref(), Some("preserve"));
        assert_eq!(
            observed.workspace.materialization["id"].as_str(),
            Some("fixture@fix-service-task")
        );
        assert!(Path::new(&record.worktree_path).is_dir());

        // `run-plan --record-run-id` prepares the component worktree before
        // submitting the lifecycle record, so discovery must retain its
        // original branch after preparation clears `workspace.branch`.
        let scoped = discover_runs_with_options(
            AgentTaskDiscoveryFilter::All,
            AgentTaskDiscoveryOptions {
                branch: Some("fix/service-task".to_string()),
                ..Default::default()
            },
        )
        .expect("discover prepared durable run by branch");
        assert_eq!(scoped.runs.len(), 1);
        assert_eq!(scoped.runs[0].run_id, "service-materialized-worktree");
        assert_eq!(scoped.runs[0].branch.as_deref(), Some("fix/service-task"));
    });
}

#[test]
fn run_next_skips_missing_required_secret_before_claiming_and_runs_later_work() {
    with_isolated_home(|_| {
        let mut plan = test_plan();
        plan.metadata = serde_json::json!({
            "attempt_dispatch": { "kind": "test-detached" }
        });
        plan.tasks[0]
            .executor
            .secret_env
            .push("__HOMEBOY_TEST_MISSING_SECRET_ENV_RUN_NEXT__".to_string());
        std::env::remove_var("__HOMEBOY_TEST_MISSING_SECRET_ENV_RUN_NEXT__");
        agent_task_lifecycle::submit_plan(&plan, Some("run-next-a-missing-secret"))
            .expect("submitted");
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-next-b-eligible"))
            .expect("eligible work submitted");

        let result = run_next(Arc::new(SucceedingExecutor)).expect("eligible work runs");
        let record =
            lifecycle_status("run-next-a-missing-secret").expect("skipped record persisted");

        assert_eq!(
            result.value.expect("eligible aggregate").plan_id,
            "service-plan"
        );
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].run_id, "run-next-a-missing-secret");
        assert_eq!(
            result.skipped[0].dispatcher_kind.as_deref(),
            Some("test-detached")
        );
        assert_eq!(
            result.skipped[0].category,
            "required_environment_preflight_failed"
        );
        assert_eq!(result.skipped[0].error_code, "validation.invalid_argument");
        assert_eq!(
            result.skipped[0].summary,
            "required environment is unavailable for queued execution"
        );
        assert_eq!(result.skipped[0].provider_id.as_deref(), Some("service"));
        assert_eq!(
            result.skipped[0].required_environment_variables,
            vec!["__HOMEBOY_TEST_MISSING_SECRET_ENV_RUN_NEXT__"]
        );
        assert_eq!(record.state(), RunExecutionState::Queued);
        assert_eq!(record.tasks[0].state(), ControlPlaneState::Queued);
        assert_eq!(record.lifecycle.execution.state, RunExecutionState::Queued);
        assert!(record.totals.is_none());
        assert_eq!(
            lifecycle_status("run-next-b-eligible")
                .expect("eligible record")
                .state(),
            RunExecutionState::Succeeded
        );
    });
}

#[test]
fn run_next_skips_an_older_ineligible_record_and_executes_the_next_record() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-next-test-detached"))
            .expect("older record submitted");
        let plan_path = homeboy_core::paths::homeboy_data()
            .expect("data path")
            .join("agent-task-runs/run-next-test-detached/plan.json");
        let mut malformed: Value =
            serde_json::from_slice(&std::fs::read(&plan_path).expect("older plan"))
                .expect("plan JSON");
        malformed["options"]["execution_budget"]["version"] = serde_json::json!(999);
        std::fs::write(
            &plan_path,
            serde_json::to_vec(&malformed).expect("encode plan"),
        )
        .expect("persist malformed plan");

        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-next-eligible"))
            .expect("eligible record submitted");
        let calls = Arc::new(AtomicUsize::new(0));

        let result = run_next(Arc::new(CountingExecutor {
            calls: Arc::clone(&calls),
        }))
        .expect("next eligible record executes");
        let skipped =
            agent_task_lifecycle::exact_record("run-next-test-detached").expect("skipped record");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.value.expect("aggregate").plan_id, "service-plan");
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].run_id, "run-next-test-detached");
        assert_eq!(skipped.state(), RunExecutionState::Queued);
        assert_eq!(
            result.skipped[0].category,
            "queue_admission_preflight_failed"
        );
        assert_eq!(
            lifecycle_status("run-next-eligible")
                .expect("eligible record")
                .state(),
            RunExecutionState::Succeeded
        );
    });
}

#[test]
fn run_next_bounds_stale_global_admission_and_reports_skips() {
    with_isolated_home(|_| {
        for index in 0..agent_task_lifecycle::MAX_QUEUE_ADMISSION_RECORDS {
            let run_id = format!("bounded-stale-{index:03}");
            agent_task_lifecycle::submit_plan(&test_plan(), Some(&run_id))
                .expect("stale submitted");
            let plan_path = homeboy_core::paths::homeboy_data()
                .expect("data path")
                .join("agent-task-runs")
                .join(&run_id)
                .join("plan.json");
            let mut plan: Value = serde_json::from_slice(&std::fs::read(&plan_path).expect("plan"))
                .expect("plan JSON");
            plan["options"]["execution_budget"]["version"] = serde_json::json!(999);
            std::fs::write(&plan_path, serde_json::to_vec(&plan).expect("encode plan"))
                .expect("persist stale plan");
        }
        agent_task_lifecycle::submit_plan(&test_plan(), Some("bounded-ready"))
            .expect("ready work submitted");

        let first = run_next(Arc::new(SucceedingExecutor)).expect("bounded claim returns");
        assert!(first.value.is_none());
        assert_eq!(
            first.queue_admission.inspected,
            agent_task_lifecycle::MAX_QUEUE_ADMISSION_RECORDS
        );
        assert!(first.queue_admission.limit_reached);
        assert_eq!(
            first.skipped.len(),
            agent_task_lifecycle::MAX_QUEUE_ADMISSION_RECORDS
        );

        assert_eq!(
            lifecycle_status("bounded-ready")
                .expect("ready status")
                .state(),
            RunExecutionState::Queued,
            "work past the admission budget is not claimed by this call"
        );
    });
}

#[test]
fn run_next_skips_stale_cook_identity_and_runs_later_work() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&test_plan(), Some("stale-identity"))
            .expect("stale Cook record submitted");
        agent_task_lifecycle::rewrite_record_for_test("stale-identity", |record| {
            record.set_cook_id_for_test("missing-cook-recipe");
        })
        .expect("stale Cook identity persisted");
        agent_task_lifecycle::submit_plan(&test_plan(), Some("identity-ready"))
            .expect("ready work submitted");

        let result = run_next(Arc::new(SucceedingExecutor)).expect("ready work runs");
        let stale = agent_task_lifecycle::exact_record("stale-identity").expect("stale record");

        assert_eq!(
            result.value.expect("ready aggregate").plan_id,
            "service-plan"
        );
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.skipped[0].run_id, "stale-identity");
        assert_eq!(stale.state(), RunExecutionState::Queued);
        assert_eq!(
            lifecycle_status("identity-ready")
                .expect("ready status")
                .state(),
            RunExecutionState::Succeeded
        );
    });
}

#[test]
fn run_next_redacts_adversarial_provider_readiness_diagnostics_everywhere() {
    with_isolated_home(|_| {
        const LEAKS: [&str; 5] = [
            "LEAK_READINESS_REASON",
            "LEAK_REMEDIATION",
            "LEAK_IDENTITY",
            "LEAK_COMMAND_OUTPUT",
            "LEAK_ENV_VALUE",
        ];
        let fake = crate::agent_task_provider::test_pi::FakePi::with_probes(
            "exit 99",
            "printf 'test-pi\\n'",
            "printf 'LEAK_READINESS_REASON LEAK_REMEDIATION LEAK_IDENTITY LEAK_COMMAND_OUTPUT LEAK_ENV_VALUE\\n' >&2; exit 1",
        );
        let provider = fake.provider();
        let mut adversarial = test_plan();
        adversarial.tasks[0].executor = fake.request("adversarial").executor;
        crate::agent_task_provider::preflight_plan_provider_runtime_readiness_with_providers(
            &adversarial,
            &[provider.clone()],
            &mut crate::agent_task_provider::ProviderRuntimeReadinessCache::default(),
        )
        .expect_err("adversarial readiness provider rejects the plan");
        agent_task_lifecycle::submit_plan(&adversarial, Some("run-next-a-adversarial-readiness"))
            .expect("adversarial run submitted");
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-next-b-eligible"))
            .expect("eligible run submitted");

        let result = run_next_with_cook_dispatcher_and_queue_preflight(
            Arc::new(SucceedingExecutor),
            |_| Ok(None),
            None,
            |_, plan| {
                if plan.tasks[0].executor.backend == "pi" {
                    crate::agent_task_provider::preflight_plan_provider_runtime_readiness_with_providers(
                        plan,
                        &[provider.clone()],
                        &mut crate::agent_task_provider::ProviderRuntimeReadinessCache::default(),
                    )
                } else {
                    Ok(())
                }
            },
        )
        .expect("adversarial readiness skip does not block eligible work");
        let record = lifecycle_status("run-next-a-adversarial-readiness").expect("skipped record");
        let status = agent_task_lifecycle::reconcile_status("run-next-a-adversarial-readiness")
            .expect("status projection");
        let logs = agent_task_lifecycle::logs("run-next-a-adversarial-readiness")
            .expect("logs projection");
        let rendered = serde_json::to_string(&serde_json::json!({
            "record": record,
            "status": status,
            "logs": logs,
            "queue_skips": result.skipped,
        }))
        .expect("queue projections serialize");

        assert_eq!(
            result.value.expect("eligible aggregate").plan_id,
            "service-plan"
        );
        assert_eq!(record.state(), RunExecutionState::Queued);
        assert_eq!(
            result.skipped[0].category,
            "queue_admission_preflight_failed"
        );
        for leak in LEAKS {
            assert!(
                !rendered.contains(leak),
                "redacted queue output leaked {leak}"
            );
        }
    });
}

#[test]
fn run_submitted_selects_an_exact_run_id_without_claiming_older_queued_work() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-exact-older"))
            .expect("older run submitted");
        agent_task_lifecycle::submit_plan(&test_plan(), Some("run-exact-target"))
            .expect("target run submitted");
        let calls = Arc::new(AtomicUsize::new(0));

        let result = run_submitted(
            "run-exact-target".to_string(),
            Arc::new(CountingExecutor {
                calls: Arc::clone(&calls),
            }),
        )
        .expect("exact run executes");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.value.plan_id, "service-plan");
        assert_eq!(
            lifecycle_status("run-exact-older")
                .expect("older record")
                .state(),
            RunExecutionState::Queued
        );
        assert_eq!(
            lifecycle_status("run-exact-target")
                .expect("target record")
                .state(),
            RunExecutionState::Succeeded
        );
    });
}

#[test]
fn discovery_lists_durable_runs_with_operator_commands() {
    with_isolated_home(|_| {
        let mut plan = discovery_plan();
        plan.metadata["cook_repository_identity"] = serde_json::json!({
            "repository_name": "homeboy",
            "component_id": "homeboy-cli",
            "component_registered": true
        });
        agent_task_lifecycle::submit_plan(&plan, Some("run-discovery-list")).expect("submitted");

        let report = discover_runs(AgentTaskDiscoveryFilter::All).expect("listed");
        let run = report.runs.first().expect("run");

        assert_eq!(report.schema, "homeboy/agent-task-discovery/v1");
        assert_eq!(report.filter, "all");
        assert_eq!(report.count, 1);
        assert_eq!(report.total, 1);
        assert_eq!(report.record_health.malformed, 0);
        assert!(!report.truncated);
        assert!(report.limit.is_none());
        // The prose apology this replaced told operators to go run a second,
        // runner-scoped command themselves. Discovery now points at the surface
        // that federates runner-resident records instead (#W3-15).
        assert_eq!(report.federated_command, "homeboy runner status");
        assert_eq!(run.run_id, "run-discovery-list");
        assert_eq!(run.state, RunExecutionState::Queued);
        assert_eq!(run.repo.as_deref(), Some("homeboy"));
        assert_eq!(run.component.as_deref(), Some("homeboy-cli"));
        assert_eq!(run.workspace.as_deref(), Some("/tmp/homeboy"));
        assert_eq!(
            run.task_url.as_deref(),
            Some("https://github.com/Extra-Chill/homeboy/issues/4386")
        );
        assert_eq!(run.counts.queued, 1);
        assert!(run
            .commands
            .status
            .ends_with("agent-task status run-discovery-list"));
        assert!(run.commands.logs.ends_with("runs logs run-discovery-list"));
        assert!(run
            .commands
            .artifacts
            .ends_with("runs artifacts run-discovery-list"));
        assert!(run
            .commands
            .review
            .ends_with("agent-task review run-discovery-list"));
        assert!(run
            .commands
            .retry
            .ends_with("agent-task retry run-discovery-list --run"));
        assert!(run
            .commands
            .run_plan
            .contains("homeboy --runner <runner-id> agent-task run-plan --plan @"));
        assert!(run
            .commands
            .run_plan
            .contains("/agent-task-runs/run-discovery-list/plan.json"));
    });
}

#[test]
fn discovery_active_filters_to_queued_and_running_runs() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-active-queued"))
            .expect("queued submitted");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-active-running"))
            .expect("running submitted");
        agent_task_lifecycle::mark_running("run-active-running").expect("marked running");
        run_loaded_plan(
            discovery_plan(),
            Some("run-active-complete"),
            Arc::new(SucceedingExecutor),
        )
        .expect("completed");

        let report = discover_runs(AgentTaskDiscoveryFilter::Active).expect("active listed");
        let run_ids: Vec<_> = report.runs.iter().map(|run| run.run_id.as_str()).collect();

        assert_eq!(report.filter, "active");
        assert_eq!(report.count, 2);
        assert!(run_ids.contains(&"run-active-queued"));
        assert!(run_ids.contains(&"run-active-running"));
        assert!(!run_ids.contains(&"run-active-complete"));
    });
}

#[test]
fn pending_detached_cook_handoff_is_discoverable_before_attempt_materialization() {
    with_isolated_home(|_| {
        let cook_id = "pending-detached-cook-handoff";
        let parent = agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .expect("persist handoff parent before child materialization");

        // The handoff parent is the durable operator handle while no provider
        // attempt exists yet, so both discovery views must expose it.
        assert!(parent.tasks.is_empty());
        assert_eq!(
            parent.detached_admission(),
            Some(&agent_task_lifecycle::DetachedAdmission::PreSupervisor)
        );
        assert!(agent_task_lifecycle::has_pending_detached_cook_handoff(
            &parent
        ));

        let active = discover_runs(AgentTaskDiscoveryFilter::Active).expect("active discovery");
        assert!(active.runs.iter().any(|run| run.run_id == cook_id));
        let all = discover_runs(AgentTaskDiscoveryFilter::All).expect("all discovery");
        assert!(all.runs.iter().any(|run| run.run_id == cook_id));
    });
}

#[test]
fn discovery_active_reads_runner_backed_record_without_reconciliation() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-runner-stale"))
            .expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test("run-runner-stale", |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.tasks[0].set_state_for_test(ControlPlaneState::Running);
            record.set_runner_binding_for_test(Some("homeboy-lab"), Some("job-123"));
        })
        .expect("running runner-backed record stored");

        let report = discover_runs(AgentTaskDiscoveryFilter::Active).expect("active listed");
        let run = report
            .runs
            .iter()
            .find(|run| run.run_id == "run-runner-stale")
            .expect("runner-backed run listed");

        assert_eq!(run.runner_id.as_deref(), Some("homeboy-lab"));
        assert_eq!(run.runner_job_id.as_deref(), Some("job-123"));
        assert_eq!(run.stale, None);
        assert_eq!(run.stale_reason, None);
        assert_eq!(run.retryable, None);
        assert_eq!(run.liveness, Some(AgentTaskLiveness::Active));
    });
}

#[test]
fn discovery_active_classifies_liveness_and_source() {
    with_isolated_home(|_| {
        // A queued run without a live owner or submission lease is stale.
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-live-queued"))
            .expect("queued submitted");

        // Stale runner-backed run: its runner is recorded disconnected -> Stale.
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-live-stale"))
            .expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test("run-live-stale", |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.tasks[0].set_state_for_test(ControlPlaneState::Running);
            record.set_runner_binding_for_test(Some("homeboy-lab"), Some("job-xyz"));
            record.runner_observation_mut().disconnected = true;
        })
        .expect("stale runner-backed record stored");

        let report = discover_runs(AgentTaskDiscoveryFilter::Active).expect("active listed");

        let queued = report
            .runs
            .iter()
            .find(|run| run.run_id == "run-live-queued")
            .expect("queued listed");
        assert_eq!(queued.liveness, Some(AgentTaskLiveness::Stale));
        assert!(queued.source == "local" || queued.source.starts_with("runner:"));

        let stale = report
            .runs
            .iter()
            .find(|run| run.run_id == "run-live-stale")
            .expect("stale listed");
        assert_eq!(stale.liveness, Some(AgentTaskLiveness::Stale));
        assert_eq!(stale.source, "runner:homeboy-lab");

        // The reconcilable predicate travels with the classification, so a
        // consumer never has to map the four values itself (#W3-4).
        assert_eq!(queued.liveness_reconcilable, Some(true));
        assert_eq!(stale.liveness_reconcilable, Some(true));

        let summary = report.liveness_summary.expect("active summary present");
        assert_eq!(summary.active, 0);
        assert_eq!(summary.stale, 2);
        assert_eq!(
            summary.reconcilable,
            summary.stale + summary.suspect + summary.unreconciled
        );
        assert_eq!(
            summary.reconcile_command,
            "homeboy agent-task reconcile --all"
        );
    });
}

#[test]
fn reconcile_previews_then_cancels_a_running_record_whose_owner_is_dead() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-dead-owner"))
            .expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test("run-dead-owner", |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.tasks[0].set_state_for_test(ControlPlaneState::Running);
            *record.metadata_for_test() = serde_json::json!({});
            record.set_runner_pid_for_test(i32::MAX as u32);
        })
        .expect("dead-owner record stored");

        let report = discover_runs(AgentTaskDiscoveryFilter::Active).expect("active listed");
        let ghost = report
            .runs
            .iter()
            .find(|run| run.run_id == "run-dead-owner")
            .expect("ghost listed");
        assert_eq!(ghost.liveness, Some(AgentTaskLiveness::Stale));

        let preview = reconcile_stale_active_runs(true).expect("dry run reconciled");
        assert!(preview.dry_run);
        assert_eq!(preview.reconciled, 0);
        assert_eq!(preview.considered, 1);
        assert_eq!(preview.runs[0].action, "would-reconcile");
        assert_eq!(
            preview.runs[0].authoritative_state,
            RunExecutionState::Running
        );
        assert_eq!(
            lifecycle_status("run-dead-owner").expect("status").state(),
            RunExecutionState::Running
        );

        let applied = reconcile_stale_active_runs(false).expect("reconciled");
        assert!(!applied.dry_run);
        assert_eq!(applied.reconciled, 1);
        assert_eq!(applied.failed, 0);
        assert_eq!(applied.runs[0].action, "reconciled");
        assert_eq!(
            applied.runs[0].authoritative_state,
            RunExecutionState::Cancelled
        );
        assert_eq!(
            lifecycle_status("run-dead-owner").expect("status").state(),
            RunExecutionState::Cancelled
        );

        let empty = reconcile_stale_active_runs(false).expect("nothing to reconcile");
        assert_eq!(empty.considered, 0);
        assert_eq!(empty.reconciled, 0);
    });
}

#[test]
fn scoped_reconcile_applies_only_the_inspected_run_and_preserves_other_stale_records() {
    with_isolated_home(|_| {
        for run_id in ["run-scoped-target", "run-scoped-unrelated"] {
            agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
                record.tasks[0].set_state_for_test(ControlPlaneState::Running);
                *record.metadata_for_test() = serde_json::json!({});
                record.set_runner_pid_for_test(u32::MAX);
            })
            .expect("stale record stored");
        }

        // Normalize the unrelated record before snapshotting it. The scoped
        // operation must not write it while reconciling the requested run.
        let unrelated_before = serde_json::to_value(
            lifecycle_status("run-scoped-unrelated").expect("unrelated status"),
        )
        .expect("serialize unrelated record");

        let preview = reconcile_run("run-scoped-target", true).expect("scoped preview");
        assert_eq!(preview.scope, "run:run-scoped-target");
        assert_eq!(preview.authorization, "preview");
        assert_eq!(preview.considered, 1);
        assert_eq!(preview.runs[0].action, "would-reconcile");
        assert_eq!(
            lifecycle_status("run-scoped-target")
                .expect("target after preview")
                .state(),
            RunExecutionState::Running
        );

        let applied = reconcile_run("run-scoped-target", false).expect("scoped apply");
        assert_eq!(applied.authorization, "explicit-apply");
        assert_eq!(applied.reconciled, 1);
        assert_eq!(
            lifecycle_status("run-scoped-target")
                .expect("target after apply")
                .state(),
            RunExecutionState::Cancelled
        );
        assert_eq!(
            serde_json::to_value(
                lifecycle_status("run-scoped-unrelated").expect("unrelated after")
            )
            .expect("serialize unrelated record"),
            unrelated_before
        );
    });
}

#[test]
fn superseded_workflow_cook_step_follows_its_owner_until_it_settles() {
    with_isolated_home(|_| {
        let (owner, superseded) = ("cook-owner-18301", "cook-superseded-18301");
        for cook_id in [owner, superseded] {
            agent_task_lifecycle::submit_plan(&test_plan(), Some(cook_id)).unwrap();
        }
        agent_task_lifecycle::rewrite_record_for_test(owner, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.set_cook_id_for_test(owner);
        })
        .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(superseded, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Cancelled);
            record.set_cook_id_for_test(superseded);
            record
                .cook_workspace_binding_for_test()
                .superseded_by_active_cook = Some(agent_task_lifecycle::ActiveCookWorkspaceOwner {
                cook_id: owner.to_string(),
                worktree: "repo@branch".into(),
                path: "/repo".into(),
            });
        })
        .unwrap();
        assert!(matches!(
            super::cook_step::workflow_cook_outcome(superseded),
            homeboy_core::daemon::workflow_job::WorkflowRunOutcome::Pending
        ));

        agent_task_lifecycle::rewrite_record_for_test(owner, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Failed);
        })
        .unwrap();
        assert!(matches!(
            super::cook_step::workflow_cook_outcome(superseded),
            homeboy_core::daemon::workflow_job::WorkflowRunOutcome::Settled { outcome, .. }
                if outcome == "failed"
        ));
    });
}

/// #18525: an owner whose mission was fenced before its declared retry
/// materialized never settles on its own; its followers settle cancelled.
#[test]
fn superseded_workflow_cook_step_settles_when_its_owner_mission_is_fenced() {
    with_isolated_home(|_| {
        let (owner, superseded) = ("cook-owner-18525", "cook-superseded-18525");
        let owner_attempt = agent_task_lifecycle::cook_attempt_run_id(owner, 1);
        for run_id in [owner, owner_attempt.as_str(), superseded] {
            agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).unwrap();
        }
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(&store, owner, 1, &owner_attempt)
            .unwrap();
        for run_id in [owner, owner_attempt.as_str()] {
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
                record.set_cook_id_for_test(owner);
            })
            .unwrap();
        }
        agent_task_lifecycle::rewrite_record_for_test(superseded, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Cancelled);
            record.set_cook_id_for_test(superseded);
            record
                .cook_workspace_binding_for_test()
                .superseded_by_active_cook = Some(agent_task_lifecycle::ActiveCookWorkspaceOwner {
                cook_id: owner.to_string(),
                worktree: "repo@branch".into(),
                path: "/repo".into(),
            });
        })
        .unwrap();
        let pending = super::cook_step::workflow_cook_outcome(superseded);
        assert!(
            matches!(
                pending,
                homeboy_core::daemon::workflow_job::WorkflowRunOutcome::Pending
            ),
            "{pending:?}"
        );

        assert!(agent_task_lifecycle::fence_cook_mission_in_store(
            &store,
            owner,
            Some("workflow Cook step cancelled"),
        )
        .unwrap());
        match super::cook_step::workflow_cook_outcome(superseded) {
            homeboy_core::daemon::workflow_job::WorkflowRunOutcome::Settled {
                outcome,
                reason,
                ..
            } => {
                assert_eq!(outcome, "cancelled");
                let reason = reason.unwrap_or_default();
                assert!(reason.contains(owner), "{reason}");
                assert!(reason.contains("workflow Cook step cancelled"), "{reason}");
            }
            other => panic!("follower of a fenced owner did not settle: {other:?}"),
        }
    });
}

#[test]
fn cancelled_workflow_cook_step_cancels_the_attempt_its_cook_redirected_to() {
    with_isolated_home(|_| {
        let cook_id = "cook-step-cancel-redirected";
        let attempt_id = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .expect("parent");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some(&attempt_id)).expect("attempt");
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            // A workflow step owns its Cook by ID; it records no launcher.
            let handoff = record.detached_handoff_for_test();
            handoff.attempt_run_id = Some(attempt_id.clone());
            handoff.admission = agent_task_lifecycle::DetachedAdmission::Materialized;
        })
        .expect("redirect parent");
        agent_task_lifecycle::rewrite_record_for_test(&attempt_id, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.set_cook_id_for_test(cook_id);
        })
        .expect("running attempt");
        index_cook_attempt(cook_id, &attempt_id);

        let exit = homeboy_core::daemon::step_job::StepTerminalDelivery {
            job_id: "step-job".to_string(),
            key: "wf-instance/cook/1/item-0/1".to_string(),
            request: homeboy_core::daemon::step_job::StepJobRequest::new(
                "wf-instance/cook/1/item-0/1",
                "/bin/sh",
                vec![],
                "/tmp",
                Default::default(),
                super::cook_step::COOK_STEP_TERMINAL_CONSUMER,
            ),
            checkpoint: None,
            error: None,
            outcome: homeboy_core::daemon::step_job::StepTerminalOutcome::Cancelled,
            linked_durable_run_id: Some(cook_id.to_string()),
            child: Some(homeboy_core::daemon::step_job::StepChild {
                pid: u32::MAX,
                start_identity: homeboy_core::process::ProcessStartIdentity::Linux {
                    starttime_ticks: 1,
                },
            }),
            exit_code: None,
            cancelled: true,
            log_path: std::path::PathBuf::new(),
            daemon_scope: None,
        };
        super::cook_step::observe_cook_step_exit(&exit).expect("observe cancelled exit");

        assert_eq!(
            agent_task_lifecycle::exact_record(&attempt_id)
                .expect("attempt")
                .state(),
            RunExecutionState::Cancelled
        );
    });
}

#[test]
fn workflow_cook_step_refused_before_its_cook_record_acknowledges_its_exit() {
    with_isolated_home(|home| {
        use homeboy_core::daemon::step_job::StepJobDriver;
        use homeboy_core::test_support::ControllerJobHarness;
        super::cook_step::register_cook_step_hooks();
        // The child is refused at admission and never writes its Cook record.
        let key = "wf-refused/cook/1/item-0/1";
        let request = homeboy_core::daemon::step_job::StepJobRequest::new(
            key,
            "/bin/sh",
            vec!["-c".to_string(), "exit 2".to_string()],
            home.path().display().to_string(),
            Default::default(),
            super::cook_step::COOK_STEP_TERMINAL_CONSUMER,
        )
        .with_linked_durable_run_id("wf-refused-cook-i1-n0-a1");
        let harness = ControllerJobHarness::durable_queued(
            std::sync::Arc::new(StepJobDriver),
            serde_json::to_value(request).unwrap(),
            &home.path().join("refused-jobs.sqlite"),
            "refused-lease",
        )
        .unwrap();
        harness.start_via_controller_boundary().unwrap();
        harness.wait_until_terminal().unwrap();
        harness.store().deliver_pending_step_terminals().unwrap();
        assert!(harness
            .store()
            .pending_step_terminal_deliveries()
            .unwrap()
            .is_empty());
        assert!(!test_lifecycle_store()
            .record_exists("wf-refused-cook-i1-n0-a1")
            .unwrap());
    });
}

#[test]
fn cook_step_reconciliation_failure_retains_delivery_until_lifecycle_is_available() {
    with_isolated_home(|home| {
        use homeboy_core::daemon::step_job::StepJobDriver;
        use homeboy_core::test_support::ControllerJobHarness;
        super::cook_step::register_cook_step_hooks();
        let cook_id = "cook-terminal-retry";
        let request = super::cook_step::cook_launch_step_request(
            cook_id,
            "launcher",
            std::path::Path::new("/bin/sh"),
            vec!["-c".to_string(), "exit 1".to_string()],
            home.path(),
            Default::default(),
        );
        let path = home.path().join("cook-jobs.sqlite");
        let harness = ControllerJobHarness::durable_queued(
            std::sync::Arc::new(StepJobDriver),
            serde_json::to_value(request).unwrap(),
            &path,
            "cook-lease",
        )
        .unwrap();
        harness.start_via_controller_boundary().unwrap();
        harness.wait_until_terminal().unwrap();
        assert!(
            harness.store().deliver_pending_step_terminals().is_err(),
            "missing lifecycle must not ACK"
        );
        assert_eq!(
            harness
                .store()
                .pending_step_terminal_deliveries()
                .unwrap()
                .len(),
            1
        );
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .unwrap();
        let restarted =
            homeboy_core::api_jobs::JobStore::open_without_reconciliation(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        restarted.deliver_pending_step_terminals().unwrap();
        assert!(restarted
            .pending_step_terminal_deliveries()
            .unwrap()
            .is_empty());
        assert_eq!(
            agent_task_lifecycle::exact_record(cook_id).unwrap().state(),
            RunExecutionState::Failed
        );
        restarted.deliver_pending_step_terminals().unwrap();
    });
}

#[test]
fn cook_step_missing_redirected_index_settles_and_acks_after_daemon_restart() {
    with_isolated_home(|home| {
        use homeboy_core::daemon::step_job::StepJobDriver;
        use homeboy_core::test_support::ControllerJobHarness;

        super::cook_step::register_cook_step_hooks();
        let cook_id = "cook-terminal-missing-index";
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Succeeded);
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
            record.detached_handoff_for_test().attempt_run_id =
                Some(("missing-attempt").to_string());
        })
        .unwrap();

        let request = super::cook_step::cook_launch_step_request(
            cook_id,
            "launcher",
            std::path::Path::new("/bin/sh"),
            vec!["-c".to_string(), "exit 1".to_string()],
            home.path(),
            Default::default(),
        );
        let path = home.path().join("missing-index-jobs.sqlite");
        let harness = ControllerJobHarness::durable_queued(
            std::sync::Arc::new(StepJobDriver),
            serde_json::to_value(request).unwrap(),
            &path,
            "missing-index-lease",
        )
        .unwrap();
        harness.start_via_controller_boundary().unwrap();
        harness.wait_until_terminal().unwrap();
        assert_eq!(
            harness
                .store()
                .pending_step_terminal_deliveries()
                .unwrap()
                .len(),
            1
        );
        // Model death after the lifecycle disposition commits but before the
        // daemon ACK: only the consumer runs, leaving its delivery pending.
        let delivery = harness.store().pending_step_terminal_deliveries().unwrap();
        super::cook_step::observe_cook_step_exit(&delivery[0]).unwrap();
        let settled_revision = agent_task_lifecycle::exact_record(cook_id)
            .unwrap()
            .revision;
        drop(harness);

        let restarted =
            homeboy_core::api_jobs::JobStore::open_without_reconciliation(&path).unwrap();
        restarted.deliver_pending_step_terminals().unwrap();
        assert!(restarted
            .pending_step_terminal_deliveries()
            .unwrap()
            .is_empty());
        let record = agent_task_lifecycle::exact_record(cook_id).unwrap();
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(record.revision, settled_revision);
        assert_eq!(
            record.controller_failure().unwrap().diagnostic["retryable"],
            false
        );
        assert_eq!(
            record.controller_failure().unwrap().diagnostic["phase"],
            "step_terminal_missing_cook_index"
        );
        assert!(record.controller_failure().unwrap().diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("canonical Cook alias projection not found"));
        let revision = record.revision;
        restarted.deliver_pending_step_terminals().unwrap();
        assert_eq!(
            agent_task_lifecycle::exact_record(cook_id)
                .unwrap()
                .revision,
            revision
        );
    });
}

#[test]
fn scoped_reconcile_keeps_exact_attempts_separate_and_expands_cook_aliases_to_their_parent() {
    with_isolated_home(|_| {
        let cook_id = "cook-reconcile-alias";
        let attempt_id = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .expect("parent");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some(&attempt_id)).expect("attempt");
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            // Model the durable parent/attempt link while both projections are
            // stale after normal handoff completion has redirected the parent.
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
            record.detached_handoff_for_test().attempt_run_id = Some((&attempt_id).to_string());
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
        })
        .expect("link stale parent projection");
        for run_id in [cook_id, attempt_id.as_str()] {
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
                record.set_runner_pid_for_test(u32::MAX);
                if record.run_id == attempt_id {
                    record.set_cook_id_for_test(cook_id);
                }
            })
            .expect("stale record");
        }
        index_cook_attempt(cook_id, &attempt_id);

        let exact = reconcile_run(&attempt_id, true).expect("exact attempt preview");
        assert_eq!(exact.scope, format!("run:{attempt_id}"));
        assert_eq!(exact.resolved_run_ids, vec![attempt_id.clone()]);
        assert_eq!(exact.runs.len(), 1);

        let alias = reconcile_run(cook_id, true).expect("logical Cook preview");
        assert_eq!(alias.scope, format!("run:{cook_id}"));
        assert_eq!(alias.requested_run_id.as_deref(), Some(cook_id));
        assert_eq!(
            alias.resolved_run_ids,
            vec![cook_id.to_string(), attempt_id.clone()]
        );
        assert_eq!(alias.runs.len(), 2);

        let applied = reconcile_run(cook_id, false).expect("logical Cook apply");
        assert_eq!(applied.reconciled, 2, "{applied:?}");
        assert!(applied.runs.iter().all(|run| run.action == "reconciled"));
        for run_id in [cook_id, attempt_id.as_str()] {
            assert_eq!(
                agent_task_lifecycle::exact_record(run_id)
                    .expect("exact durable record")
                    .state(),
                RunExecutionState::Cancelled,
                "{run_id} must be cancelled through its own exact record"
            );
        }
    });
}

#[test]
fn upgrade_admission_dedupes_linked_parent_and_attempt_recovery_commands() {
    with_isolated_home(|_| {
        let cook_id = "cook-upgrade-alias";
        let attempt_id = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
        let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
            RunnerAuthorityFixture::configured_disconnected(),
        ));
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .expect("parent");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some(&attempt_id)).expect("attempt");
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
            record.detached_handoff_for_test().attempt_run_id = Some((&attempt_id).to_string());
        })
        .expect("link parent");
        for run_id in [cook_id, attempt_id.as_str()] {
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
                if record.run_id == cook_id {
                    record.set_runner_pid_for_test(std::process::id());
                } else {
                    record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
                    record.updated_at = None;
                    record.set_cook_id_for_test(cook_id);
                    record.set_runner_binding_for_test(Some("lab"), Some("stale-job"));
                }
            })
            .expect("live linked record");
        }
        index_cook_attempt(cook_id, &attempt_id);

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
        assert_eq!(admission.blockers.len(), 1);
        assert_eq!(admission.blockers[0].run_id, cook_id);
        assert_eq!(admission.blockers[0].owner, "runner_session");
        assert_eq!(admission.blockers[0].action, "homeboy runner reconcile lab");
    });
}

#[test]
fn upgrade_admission_allows_unmaterialized_cook_blocked_on_runner_convergence() {
    with_isolated_home(|_| {
        let stale_cook_id = "cook-blocked-on-runner-convergence";
        let unavailable_cook_id = "cook-blocked-on-runner-unavailable";
        for (cook_id, state) in [
            (stale_cook_id, "blocked_runner_stale"),
            (unavailable_cook_id, "blocked_runner_unavailable"),
        ] {
            agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &test_lifecycle_store(),
                cook_id,
                serde_json::json!({ "placement": { "local_fallback": false } }),
                state,
                "waiting for Lab runner admission",
            )
            .expect("unmaterialized Cook admission");
        }

        let stale = agent_task_lifecycle::exact_record(stale_cook_id).expect("stale Cook");
        assert_eq!(stale.state(), RunExecutionState::Queued);
        assert!(stale.tasks.is_empty());
        assert_eq!(
            serde_json::to_value(stale.unmaterialized_admission()).unwrap()["state"],
            "blocked_runner_stale"
        );

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());

        assert!(
            !admission.allows_controller_replacement(),
            "the unrelated unavailable runner remains fail-closed: {admission:?}"
        );
        assert_eq!(admission.blockers.len(), 1);
        assert_eq!(admission.blockers[0].run_id, unavailable_cook_id);
        assert!(
            !admission
                .blockers
                .iter()
                .any(|blocker| blocker.run_id == stale_cook_id),
            "the zero-task runner-skew admission must not deadlock its controller upgrade"
        );
        assert_eq!(
            agent_task_lifecycle::exact_record(stale_cook_id)
                .expect("unchanged stale Cook")
                .state(),
            RunExecutionState::Queued
        );
    });
}

#[test]
fn fleet_reconcile_removed_runner_with_real_attempt_id() {
    with_isolated_home(|_| {
        let run_id = "agent-task-b9b30a3d-e8b7-4e2b-806b-5e1bd0d2aa7e-attempt-1-f99b31c4";
        let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
            RunnerAuthorityFixture::removed(),
        ));
        record_stale_accepted_lab_handoff(run_id, "fixture-lab");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.updated_at = Some("2000-01-01T00:00:00.123456789+00:00".to_string());
        })
        .expect("real-length timestamp");
        let report = reconcile_stale_active_runs(false).expect("fleet reconciliation");
        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(report.reconciled, 1, "{report:?}");
        assert_eq!(
            report.runs[0].stale_reason.as_deref(),
            Some("runner_removed")
        );
        assert!(agent_task_lifecycle::exact_record(run_id)
            .expect("record")
            .state()
            .is_terminal());
        let replay = reconcile_stale_active_runs(false).expect("repeat sweep");
        assert_eq!(replay.failed, 0);
        assert_eq!(replay.reconciled, 0);
    });
}

#[test]
fn upgrade_admission_inspects_an_ambiguous_removed_runner_record_locally() {
    with_isolated_home(|_| {
        let cook_id = "concurrent-first-cook-run";
        let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
            RunnerAuthorityFixture::removed(),
        ));
        record_stale_accepted_lab_handoff(cook_id, "fixture-lab");

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
        assert_eq!(admission.blockers.len(), 1);
        let blocker = &admission.blockers[0];
        assert_eq!(blocker.run_id, cook_id);
        assert_eq!(blocker.owner, "durable_agent_tasks");
        assert_eq!(
            blocker.action,
            "homeboy --placement local agent-task reconcile concurrent-first-cook-run --dry-run"
        );
        assert!(!blocker.action.contains("cancel"));
    });
}

#[test]
fn upgrade_admission_keeps_disconnected_or_unknown_runner_ownership() {
    for (cook_id, fixture) in [
        (
            "configured-offline-cook-run",
            RunnerAuthorityFixture::configured_disconnected(),
        ),
        (
            "unknown-offline-cook-run",
            RunnerAuthorityFixture::unknown(),
        ),
    ] {
        with_isolated_home(|_| {
            let _runner =
                agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(fixture));
            record_stale_accepted_lab_handoff(cook_id, "fixture-lab");

            let (records, health) =
                agent_task_lifecycle::read_all_records_with_health().expect("records");
            let admission =
                controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
            assert_eq!(admission.blockers.len(), 1, "{cook_id}");
            assert_eq!(admission.blockers[0].owner, "runner_session");
            assert_eq!(
                admission.blockers[0].action,
                "homeboy runner reconcile fixture-lab"
            );
            let report = reconcile_run(cook_id, false).expect("runner remains fail-closed");
            assert_eq!(report.reconciled, 0, "{cook_id}");
            assert_eq!(report.runs[0].action, "no-op");
            assert_eq!(
                lifecycle_status(cook_id)
                    .expect("remote record retained")
                    .state(),
                RunExecutionState::Running
            );
        });
    }
}

#[test]
fn upgrade_admission_repairs_ownerless_queued_runner_record_after_zero_live_reconciliation() {
    with_isolated_home(|_| {
        let cook_id = "cook-queued-after-runner-reconcile";
        let run_id = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
        let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
            RunnerAuthorityFixture::configured_idle(),
        ));
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some(&run_id)).expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test(&run_id, |record| {
            record.set_cook_id_for_test(cook_id);
            record.set_runner_binding_for_test(Some("homeboy-lab"), Some("stale-zero-live-job"));
            record.release_run_owner(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                crate::agent_task_lifecycle::RunOwnerRole::Runner,
            );
        })
        .expect("record ownerless queued runner child");

        let queued = agent_task_lifecycle::exact_record(&run_id).expect("queued record");
        assert!(queued.is_ownerless_zero_artifact_queued_runner_record());
        assert!(queued.is_locally_reconcilable_after_runner_idle());
        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let blocked =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
        assert_eq!(blocked.blockers.len(), 1);
        assert_eq!(blocked.blockers[0].run_id, run_id);
        assert_eq!(blocked.blockers[0].owner, "durable_agent_tasks");
        assert_eq!(
            blocked.blockers[0].reason,
            "ownerless_queued_after_runner_reconciliation"
        );
        assert_eq!(
            blocked.blockers[0].action,
            format!("homeboy --placement local agent-task reconcile {run_id} --apply")
        );
        assert!(!blocked.blockers[0].action.contains("runner reconcile"));

        let repaired = reconcile_run(&run_id, false).expect("bounded agent-task repair");
        assert_eq!(repaired.reconciled, 1, "{repaired:?}");
        assert_eq!(repaired.runs[0].action, "reconciled");
        assert_eq!(
            agent_task_lifecycle::exact_record(&run_id)
                .expect("terminal repaired record")
                .state(),
            RunExecutionState::Cancelled
        );
        assert!(
            !discover_runs(AgentTaskDiscoveryFilter::Active)
                .expect("fresh active discovery")
                .runs
                .iter()
                .any(|run| run.run_id == run_id),
            "a successful runner-owned reconciliation must not survive rediscovery"
        );

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admitted =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
        assert!(admitted.allows_controller_replacement(), "{admitted:?}");
        assert!(admitted.blockers.is_empty());
    });
}

#[test]
fn control_plane_reconciliation_completes_its_effect_across_runner_terminal_projection() {
    with_isolated_home(|_| {
        let run_id = "cook-runner-reconcile-claim-attempt-1-transport-retry";
        let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
            RunnerAuthorityFixture::configured_idle(),
        ));
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
        let execution_context =
            homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                Some(run_id),
                "homeboy-lab",
                "00000000-0000-4000-8000-000000000001",
                "homeboy",
                "reservation-1",
            )
            .expect("accepted runner execution context");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
            record.updated_at = Some("2000-01-01T00:00:00+00:00".to_string());
            record.set_runner_binding_for_test(
                Some("homeboy-lab"),
                Some(execution_context.runner_job_id()),
            );
            record.provider_execution_for_test().execution_context = Some(
                execution_context
                    .evidence_record()
                    .expect("execution context evidence"),
            );
            record.release_run_owner(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                crate::agent_task_lifecycle::RunOwnerRole::Runner,
            );
        })
        .expect("ownerless runner record");
        let request = homeboy_control_plane_contract::ControlPlaneActionRequest {
            schema: homeboy_control_plane_contract::CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
            effect_id: homeboy_control_plane_contract::EffectId(
                "test:reconcile-runner-claim-1".to_string(),
            ),
            action: homeboy_control_plane_contract::ControlPlaneAction::Reconcile,
            idempotency_key: "reconcile-runner-claim-1".to_string(),
            actor: "test".to_string(),
            expected_updated_at: None,
            parameters: homeboy_control_plane_contract::ControlPlaneActionPayload::empty(),
            confirmed: true,
        };

        let first = crate::orchestration::execute_action_from_current_environment(run_id, &request)
            .expect("reconciliation action");
        assert_eq!(
            first.outcome,
            homeboy_control_plane_contract::ControlPlaneActionOutcome::Succeeded
        );
        assert_eq!(
            agent_task_lifecycle::exact_record(run_id)
                .expect("terminal record")
                .state(),
            RunExecutionState::Cancelled
        );
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .expect("lifecycle store");
        let effect = store
            .open_observation_initialized()
            .expect("observation store")
            .control_plane_effect_status(&request.effect_id)
            .expect("effect status")
            .expect("durable effect");
        assert_eq!(
            effect.state,
            homeboy_control_plane_contract::ControlPlaneEffectState::Terminal
        );
        assert_eq!(
            effect.terminal.expect("completed effect").acknowledgement,
            first
        );
        assert_eq!(
            crate::orchestration::execute_action_from_current_environment(run_id, &request)
                .expect("replayed reconciliation"),
            first
        );
    });
}

#[test]
fn control_plane_action_rejects_idempotency_key_intent_mismatch() {
    with_isolated_home(|_| {
        let run_id = "action-intent-mismatch";
        agent_task_lifecycle::submit_plan(&test_plan(), Some(run_id)).expect("queued run");
        let mut request = homeboy_control_plane_contract::ControlPlaneActionRequest {
            schema: homeboy_control_plane_contract::CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
            effect_id: homeboy_control_plane_contract::EffectId("test:same-key".to_string()),
            action: homeboy_control_plane_contract::ControlPlaneAction::Cancel,
            idempotency_key: "same-key".to_string(),
            actor: "test".to_string(),
            expected_updated_at: None,
            parameters: homeboy_control_plane_contract::ControlPlaneActionPayload {
                schema: homeboy_control_plane_contract::CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA
                    .to_string(),
                data: serde_json::json!({ "reason": "first hold" }),
            },
            confirmed: true,
        };
        crate::orchestration::execute_action_from_current_environment(run_id, &request)
            .expect("first action");
        request.parameters.data = serde_json::json!({ "reason": "different hold" });
        let error = crate::orchestration::execute_action_from_current_environment(run_id, &request)
            .expect_err("key cannot be reused for another intent");
        assert!(error.message.contains("different action intent"));
    });
}

/// `runs list --kind agent-task` and the daemon's `GET /v1/control-plane/runs` must cover
/// the same runs. A plain agent-task run (no Cook identity, so no mission) is
/// listed by discovery; the daemon's list used to contain only mission-bound
/// runs, so API clients could not see it (#13697).
#[test]
fn daemon_run_list_includes_a_mission_less_agent_task_run_that_discovery_lists() {
    with_isolated_home(|_| {
        let run_id = "plain-run-without-mission";
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
        assert!(
            discover_runs(AgentTaskDiscoveryFilter::All)
                .expect("discovery")
                .runs
                .iter()
                .any(|run| run.run_id == run_id),
            "fixture: discovery lists the plain run"
        );

        crate::orchestration::register();
        let page = homeboy_core::control_plane::runs(
            &homeboy_control_plane_contract::ControlPlaneRunListRequest::default(),
        )
        .expect("daemon run list");

        assert!(
            page.runs.iter().any(|run| run.run.as_str() == run_id),
            "the control-plane run list must include it: {:?}",
            page.runs
                .iter()
                .map(|run| run.run.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            page.runs.iter().all(|run| run.action_eligibility.is_none()),
            "control-plane run list rows are summaries without action eligibility"
        );
        let detail = homeboy_core::control_plane::run(
            &homeboy_control_plane_contract::RunId::new(run_id).expect("run id"),
        )
        .expect("daemon single-run read");
        assert!(
            detail.action_eligibility.is_some(),
            "the single-run read owns action eligibility"
        );
    });
}

#[test]
fn record_scoped_reconciliation_stays_with_its_explicit_lifecycle_store() {
    with_isolated_home(|home| {
        let run_id = "queued-in-explicit-store";
        let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(
            home.path().join("explicit-lifecycle"),
        );
        agent_task_lifecycle::submit_plan_in_store(
            &lifecycle_store,
            &discovery_plan(),
            Some(run_id),
        )
        .expect("submitted in explicit store");
        lifecycle_store
            .mutate_record(run_id, |record| {
                record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
                record.updated_at = None;
                true
            })
            .expect("stale explicit record");

        let repaired = reconcile_run_in_store(&lifecycle_store, run_id, false)
            .expect("explicit-store reconciliation");
        assert_eq!(repaired.reconciled, 1, "{repaired:?}");
        assert_eq!(repaired.runs[0].action, "reconciled");
        assert_eq!(
            lifecycle_store
                .read_record(run_id)
                .expect("terminal explicit record")
                .state(),
            RunExecutionState::Cancelled
        );
        assert!(agent_task_lifecycle::exact_record(run_id).is_err());
    });
}

/// A candidate adoption whose owner process is gone. A reconciling read
/// interrupts it (`reconcile_candidate_adoption`), so a preview that reconciles
/// is caught by the durable state changing. (`plan_path` was the canary until
/// #15718 stopped persisting that read-time projection.)
fn orphaned_candidate_adoption() -> serde_json::Value {
    serde_json::json!({
        "candidate_sha": "preview-canary",
        "ai_model": "test",
        "state": "verification_running",
        "phase": "verification",
        "active_gate": "canary",
        "started_at": "2000-01-01T00:00:00+00:00",
        "updated_at": "2000-01-01T00:00:00+00:00",
        "owner_pid": u32::MAX,
        "heartbeat_at": "2000-01-01T00:00:00+00:00",
    })
}

/// A stale queued record carrying an orphaned candidate adoption that any
/// reconciling read would interrupt and persist.
fn stale_record_that_a_reconciling_read_would_rewrite(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) {
    agent_task_lifecycle::submit_plan_in_store(lifecycle_store, &discovery_plan(), Some(run_id))
        .expect("submitted");
    lifecycle_store
        .rewrite_record_for_test(run_id, |record| {
            record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
            record.updated_at = None;
            *record.candidate_adoption_for_test() =
                Some(serde_json::from_value(orphaned_candidate_adoption()).expect("adoption"));
            true
        })
        .expect("stale record");
}

#[test]
fn scoped_reconcile_preview_writes_nothing() {
    with_isolated_home(|home| {
        let run_id = "preview-must-not-write";
        let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(
            home.path().join("explicit-lifecycle"),
        );
        stale_record_that_a_reconciling_read_would_rewrite(&lifecycle_store, run_id);
        let before = agent_task_lifecycle::durable_state_for_test(&lifecycle_store);

        let preview = reconcile_run_in_store(&lifecycle_store, run_id, true).expect("preview");

        assert_eq!(preview.reconciled, 0, "{preview:?}");
        assert_eq!(preview.runs[0].action, "would-reconcile", "{preview:?}");
        assert_eq!(
            agent_task_lifecycle::durable_state_for_test(&lifecycle_store),
            before,
            "a reconcile preview must leave the durable run untouched"
        );

        // Apply still reconciles the same run from an authoritative read.
        let applied = reconcile_run_in_store(&lifecycle_store, run_id, false).expect("apply");
        assert_eq!(applied.reconciled, 1, "{applied:?}");
    });
}

#[test]
fn active_reconcile_preview_writes_nothing() {
    // Only runner-backed candidates were refreshed through the writing status
    // path, so the fixture must be an accepted Lab run whose controller owner
    // has exited.
    with_isolated_home(|_| {
        let run_id = "sweep-preview-must-not-write";
        let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .expect("ambient store");
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        lifecycle_store
            .record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: "00000000-0000-0000-0000-000000015560",
                remote_workspace: "/runner/workspace/homeboy",
                remote_command: &command,
            })
            .expect("accepted Lab run");
        lifecycle_store
            .rewrite_record_for_test(run_id, |record| {
                record.set_runner_pid_for_test(u32::MAX);
                *record.candidate_adoption_for_test() =
                    Some(serde_json::from_value(orphaned_candidate_adoption()).expect("adoption"));
                true
            })
            .expect("dead controller owner");
        let before = agent_task_lifecycle::durable_state_for_test(&lifecycle_store);

        let preview = reconcile_stale_active_runs(true).expect("preview");

        assert!(
            preview.runs.iter().any(|run| run.run_id == run_id),
            "the dead-owner Lab run is a preview candidate: {preview:?}"
        );
        assert_eq!(
            agent_task_lifecycle::durable_state_for_test(&lifecycle_store),
            before,
            "a reconcile preview must leave the durable run untouched"
        );
    });
}

#[test]
fn upgrade_admission_keeps_ownerless_queued_runner_record_on_runner_plane_without_idle_evidence() {
    with_isolated_home(|_| {
        let run_id = "queued-without-idle-runner-evidence";
        let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
            RunnerAuthorityFixture::configured_disconnected(),
        ));
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_runner_binding_for_test(Some("homeboy-lab"), Some("unverified-job"));
            record.release_run_owner(
                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                crate::agent_task_lifecycle::RunOwnerRole::Runner,
            );
        })
        .expect("record ownerless queued runner child");

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
        assert_eq!(admission.blockers.len(), 1);
        assert_eq!(admission.blockers[0].owner, "runner_session");
        assert_eq!(
            admission.blockers[0].action,
            "homeboy runner reconcile homeboy-lab"
        );
        let report = reconcile_run(run_id, false).expect("runner plane remains fail-closed");
        assert_eq!(report.reconciled, 0);
        assert_eq!(report.runs[0].action, "no-op");
    });
}

#[test]
fn idle_runner_evidence_does_not_reclaim_live_or_ambiguous_queued_records() {
    with_isolated_home(|_| {
        let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
            RunnerAuthorityFixture::configured_idle(),
        ));
        for run_id in ["queued-without-job", "queued-planned", "queued-supervised"] {
            agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.set_runner_binding_for_test(Some("homeboy-lab"), Some("stale-job"));
                match run_id {
                    "queued-without-job" => {
                        record.set_runner_binding_for_test(Some("homeboy-lab"), None);
                    }
                    "queued-planned" => {
                        record.set_runner_execution_for_test(
                            homeboy_core::runner_execution_envelope::RunnerExecutionRecord::planned(
                                run_id,
                                "homeboy-lab",
                                "daemon",
                            ),
                        );
                    }
                    "queued-supervised" => {
                        record.set_cook_id_for_test("supervised-cook");
                        agent_task_lifecycle::record_execution_step_fixture(record, "cook");
                    }
                    _ => unreachable!(),
                }
            })
            .expect("record queued runner state");

            let record = agent_task_lifecycle::exact_record(run_id).expect("queued record");
            assert!(!record.is_ownerless_zero_artifact_queued_runner_record());
            assert!(!record.is_locally_reconcilable_after_runner_idle());
        }

        record_stale_accepted_lab_handoff("accepted-idle-runner", "homeboy-lab");
        let accepted = agent_task_lifecycle::exact_record("accepted-idle-runner")
            .expect("accepted runner record");
        assert!(!accepted.is_ownerless_zero_artifact_queued_runner_record());
        assert!(!accepted.is_locally_reconcilable_after_runner_idle());
    });
}

#[test]
fn scoped_reconcile_rejects_an_unproven_parent_child_link() {
    for (cook_id, child_cook_id, indexed, message) in [
        (
            "cook-reconcile-parent",
            Some("other-cook"),
            true,
            "does not belong",
        ),
        (
            "cook-reconcile-unindexed",
            None,
            false,
            "no Cook index authority",
        ),
    ] {
        with_isolated_home(|_| {
            let attempt_id = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
            agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
                &test_lifecycle_store(),
                cook_id,
            )
            .expect("parent");
            agent_task_lifecycle::submit_plan(&discovery_plan(), Some(&attempt_id))
                .expect("attempt");
            agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
                record.detached_handoff_for_test().admission =
                    agent_task_lifecycle::DetachedAdmission::Materialized;
                record.detached_handoff_for_test().attempt_run_id = Some((&attempt_id).to_string());
            })
            .expect("link parent");
            agent_task_lifecycle::rewrite_record_for_test(&attempt_id, |record| {
                record.set_cook_id_for_test(child_cook_id.unwrap_or(cook_id));
            })
            .expect("write child Cook identity");
            if indexed {
                index_cook_attempt(cook_id, &attempt_id);
            }

            let error = reconcile_run(cook_id, true).expect_err("reject unproven child link");
            assert_eq!(error.code.as_str(), "validation.invalid_argument");
            assert!(error.message.contains(message), "{}", error.message);
        });
    }
}

#[test]
fn upgrade_admission_keeps_an_unindexed_handoff_child_independent_with_executable_remediation() {
    with_isolated_home(|_| {
        let cook_id = "cook-upgrade-unindexed";
        let attempt_id = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .expect("parent");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some(&attempt_id)).expect("attempt");
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.set_runner_pid_for_test(std::process::id());
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
            record.detached_handoff_for_test().attempt_run_id = Some((&attempt_id).to_string());
        })
        .expect("unindexed parent link");
        agent_task_lifecycle::rewrite_record_for_test(&attempt_id, |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.set_runner_pid_for_test(std::process::id());
            record.set_cook_id_for_test(cook_id);
        })
        .expect("unindexed child");

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
        assert_eq!(admission.blockers.len(), 2);
        assert!(admission.blockers.iter().any(|blocker| {
            blocker.run_id == cook_id
                && blocker.action
                    == format!("homeboy --placement local agent-task status {cook_id}")
                && blocker.owner == "durable_agent_tasks"
        }));
        assert!(admission.blockers.iter().any(|blocker| {
            blocker.run_id == attempt_id
                && blocker.action
                    == format!("homeboy --placement local agent-task status {attempt_id}")
        }));
    });
}

#[test]
fn scoped_reconcile_uses_validated_handoff_child_not_later_index_attempt() {
    with_isolated_home(|_| {
        let cook_id = "cook-reconcile-accepted-child";
        let attempt_one = agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
        let attempt_two = agent_task_lifecycle::cook_attempt_run_id(cook_id, 2);
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(
            &test_lifecycle_store(),
            cook_id,
        )
        .expect("parent");
        for run_id in [&attempt_one, &attempt_two] {
            agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("attempt");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.set_cook_id_for_test(cook_id);
            })
            .expect("record Cook identity");
        }
        agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
            record.detached_handoff_for_test().admission =
                agent_task_lifecycle::DetachedAdmission::Materialized;
            record.detached_handoff_for_test().attempt_run_id = Some((&attempt_one).to_string());
        })
        .expect("bind accepted child");
        index_cook_attempts(cook_id, &attempt_one, &attempt_two);

        let scope = agent_task_lifecycle::reconcile_scope_run_ids_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store"),
            cook_id,
        )
        .expect("scope");
        assert_eq!(scope, vec![cook_id.to_string(), attempt_one]);
        assert!(!scope.contains(&attempt_two));
    });
}

#[test]
fn scoped_reconcile_is_a_no_op_when_the_owner_becomes_live_after_preview() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-owner-changed"))
            .expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test("run-owner-changed", |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.tasks[0].set_state_for_test(ControlPlaneState::Running);
            *record.metadata_for_test() = serde_json::json!({});
            record.set_runner_pid_for_test(u32::MAX);
        })
        .expect("stale record stored");

        assert_eq!(
            reconcile_run("run-owner-changed", true)
                .expect("preview")
                .runs[0]
                .action,
            "would-reconcile"
        );
        agent_task_lifecycle::rewrite_record_for_test("run-owner-changed", |record| {
            *record.metadata_for_test() = serde_json::json!({});
            record.set_runner_pid_for_test(std::process::id());
        })
        .expect("live owner stored");

        let report = reconcile_run("run-owner-changed", false).expect("apply after owner change");
        assert_eq!(report.reconciled, 0);
        assert_eq!(report.runs[0].action, "no-op");
        assert_eq!(
            lifecycle_status("run-owner-changed")
                .expect("owner-changed record")
                .state(),
            RunExecutionState::Running
        );
    });
}

#[test]
fn concurrent_provider_children_do_not_replace_controller_liveness() {
    with_isolated_home(|_| {
        let mut child_a = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("start first provider child");
        let mut child_b = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("start second provider child");

        let result = (|| {
            for (run_id, pid) in [("run-child-a", child_a.id()), ("run-child-b", child_b.id())] {
                let plan = discovery_plan();
                agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit child");
                agent_task_lifecycle::mark_running(run_id).expect("mark child running");
                agent_task_lifecycle::reserve_provider_execution_in_store(
                    &test_lifecycle_store(),
                    run_id,
                    &plan.tasks[0],
                    1,
                )
                .expect("reserve provider execution");
                agent_task_lifecycle::record_provider_execution_process_in_store(
                    &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                        .expect("lifecycle store"),
                    run_id,
                    &plan.tasks[0].task_id,
                    1,
                    pid,
                )
                .expect("bind provider process");
            }

            let active =
                discover_runs(AgentTaskDiscoveryFilter::Active).expect("discover children");
            assert!(active
                .runs
                .iter()
                .all(|run| run.liveness == Some(AgentTaskLiveness::Active)));

            child_a.kill().expect("kill first provider child");
            child_a.wait().expect("reap first provider child");
            let observed =
                discover_runs(AgentTaskDiscoveryFilter::Active).expect("rediscover children");
            assert_eq!(
                observed
                    .runs
                    .iter()
                    .find(|run| run.run_id == "run-child-a")
                    .expect("first child")
                    .liveness,
                Some(AgentTaskLiveness::Active)
            );
            assert_eq!(
                observed
                    .runs
                    .iter()
                    .find(|run| run.run_id == "run-child-a")
                    .expect("first child")
                    .stale_reason
                    .as_deref(),
                None
            );
            assert_eq!(
                observed
                    .runs
                    .iter()
                    .find(|run| run.run_id == "run-child-b")
                    .expect("second child")
                    .liveness,
                Some(AgentTaskLiveness::Active)
            );
        })();

        let _ = child_b.kill();
        let _ = child_b.wait();
        result
    });
}

#[test]
fn discovery_rejects_invalid_pagination_and_timestamp_options() {
    with_isolated_home(|_| {
        for (options, message) in [
            (
                AgentTaskDiscoveryOptions {
                    limit: Some(0),
                    ..Default::default()
                },
                "greater than zero",
            ),
            (
                AgentTaskDiscoveryOptions {
                    submitted_after: Some("yesterday".to_string()),
                    ..Default::default()
                },
                "RFC3339",
            ),
        ] {
            let error = discover_runs_with_options(AgentTaskDiscoveryFilter::All, options)
                .expect_err("invalid discovery option is rejected");
            assert_eq!(error.code.as_str(), "validation.invalid_argument");
            assert!(error.message.contains(message), "{}", error.message);
        }
    });
}

#[test]
fn active_discovery_finds_records_beyond_a_thousand_terminal_rows() {
    with_isolated_home(|_| {
        for run_id in ["old-active-a", "old-active-b"] {
            agent_task_lifecycle::seed_queued_run_for_tests(&discovery_plan(), Some(run_id))
                .unwrap();
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.submitted_at = "2020-01-01T00:00:00Z".to_string();
            })
            .unwrap();
        }
        let observation = homeboy_core::observation::ObservationStore::open_initialized().unwrap();
        let mut terminal = observation.get_run("old-active-a").unwrap().unwrap();
        terminal.started_at = "2026-01-01T00:00:00Z".to_string();
        terminal.finished_at = Some("2026-01-01T00:01:00Z".to_string());
        terminal.status = "cancelled".to_string();
        for index in 0..1001 {
            terminal.id = format!("terminal-{index:04}");
            terminal.metadata_json["agent_task_run"]["run_id"] = serde_json::json!(terminal.id);
            terminal.metadata_json["agent_task_run"]["state"] = serde_json::json!("cancelled");
            terminal.metadata_json["agent_task_run"]["submitted_at"] =
                serde_json::json!(terminal.started_at);
            observation.upsert_imported_run(&terminal).unwrap();
        }
        assert_eq!(
            observation
                .list_runs(homeboy_core::observation::RunListFilter {
                    kind: Some("agent-task".to_string()),
                    limit: Some(1000),
                    ..Default::default()
                })
                .unwrap()
                .len(),
            1000
        );
        let full = discover_runs(AgentTaskDiscoveryFilter::Active).unwrap();
        assert_eq!(full.count, 2);
        assert_eq!(full.global_record_health.healthy, 2);
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        assert_eq!(
            discover_runs_in_store(&store, AgentTaskDiscoveryFilter::Active, Default::default())
                .unwrap()
                .count,
            2
        );
        let complete = discover_runs_page(
            AgentTaskDiscoveryFilter::Active,
            AgentTaskDiscoveryPageOptions {
                limit: 100,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            complete
                .runs
                .iter()
                .map(|run| &run.run_id)
                .collect::<Vec<_>>(),
            full.runs.iter().map(|run| &run.run_id).collect::<Vec<_>>()
        );
        assert_eq!(
            complete.search_status,
            AgentTaskDiscoverySearchStatus::Complete
        );
        assert!(!complete.truncated);
        assert_eq!(complete.physical_count, 2);
        let first = discover_runs_page(
            AgentTaskDiscoveryFilter::Active,
            AgentTaskDiscoveryPageOptions {
                limit: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            first.search_status,
            AgentTaskDiscoverySearchStatus::MatchingLimitReached
        );
        let second = discover_runs_page(
            AgentTaskDiscoveryFilter::Active,
            AgentTaskDiscoveryPageOptions {
                limit: 1,
                cursor: first.next_cursor,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            second.search_status,
            AgentTaskDiscoverySearchStatus::Complete
        );
        assert_eq!(second.count, 1);
        assert_ne!(first.runs[0].run_id, second.runs[0].run_id);
    });
}

#[test]
fn discovery_history_and_active_pages_do_not_repeat_or_lose_records() {
    with_isolated_home(|_| {
        // Discovery reads observation snapshots, not admission artifacts.
        // Build one real queued snapshot, then vary only its durable identity,
        // for one record more than a 100-row storage page holds.
        agent_task_lifecycle::seed_queued_run_for_tests(&discovery_plan(), Some("run-page-0000"))
            .expect("seed queued snapshot");
        let observation = homeboy_core::observation::ObservationStore::open_initialized().unwrap();
        let mut connection = rusqlite::Connection::open(observation.database_path()).unwrap();
        let transaction = connection.transaction().unwrap();
        for index in 1..101 {
            let id = format!("run-page-{index:04}");
            transaction.execute(
                "INSERT INTO runs (id, kind, component_id, started_at, finished_at, status, command, cwd, homeboy_version, git_sha, rig_id, metadata_json)
                 SELECT ?1, kind, component_id, started_at, finished_at, status, command, cwd, homeboy_version, git_sha, rig_id,
                        json_set(metadata_json, '$.agent_task_run.run_id', ?1)
                 FROM runs WHERE id = 'run-page-0000'",
                [&id],
            ).expect("persist discovery snapshot");
        }
        transaction.commit().expect("commit discovery fixture");

        let page = |filter, state: Option<&str>, limit, cursor| {
            let options = AgentTaskDiscoveryOptions {
                limit,
                cursor,
                state: state.map(str::to_string),
                ..Default::default()
            };
            discover_runs_with_options(filter, options).expect("discovery page")
        };
        use AgentTaskDiscoveryFilter::{Active, All};
        let first = page(All, Some("queued"), Some(20), 0);
        let second = page(All, Some("queued"), Some(20), first.next_cursor.unwrap());
        let exhaustive = page(All, Some("queued"), None, 0);
        let active_first = page(Active, None, Some(20), 0);
        let active_second = page(Active, None, Some(20), active_first.next_cursor.unwrap());

        assert_eq!(first.total, 101);
        assert_eq!(first.count, 20);
        assert_eq!(first.limit, Some(20));
        assert_eq!(first.next_cursor, Some(20));
        assert!(first.truncated);
        assert_eq!(second.total, 101);
        assert_eq!(second.count, 20);
        assert_ne!(first.runs[0].run_id, second.runs[0].run_id);
        assert_eq!(exhaustive.count, 101);
        assert!(!exhaustive.truncated);
        assert_eq!(exhaustive.next_cursor, None);
        assert_eq!(active_first.total, 101);
        assert_eq!(active_first.next_cursor, Some(20));
        assert_eq!(active_second.count, 20);
        assert_ne!(active_first.runs[0].run_id, active_second.runs[0].run_id);
        let expected = (0..101)
            .map(|index| format!("run-page-{index:04}"))
            .collect::<std::collections::BTreeSet<_>>();
        let observed = exhaustive
            .runs
            .iter()
            .map(|run| run.run_id.clone())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            observed, expected,
            "history must retain each seeded identity exactly once"
        );
        for (first, second) in [(&first, &second), (&active_first, &active_second)] {
            let ids = first
                .runs
                .iter()
                .chain(&second.runs)
                .map(|run| &run.run_id)
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(
                ids.len(),
                40,
                "consecutive discovery pages must not overlap: {ids:?}"
            );
        }
    });
}

#[test]
fn discovery_filters_by_cook_identity_and_classifies_only_live_queued_records_as_active() {
    with_isolated_home(|_| {
        let mut matching = discovery_plan();
        matching.group_key = Some("matching-repo".to_string());
        matching.tasks[0].workspace.root = Some("/work/matching".to_string());
        matching.tasks[0].workspace.task_url =
            Some("https://example.test/issues/11086".to_string());
        matching.tasks[0].parent_plan_id = Some("batch-11086".to_string());
        agent_task_lifecycle::submit_plan(&matching, Some("run-matching")).expect("matching run");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-other")).expect("other run");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-queued-ghost"))
            .expect("ghost run");
        agent_task_lifecycle::rewrite_record_for_test("run-queued-ghost", |record| {
            record.tasks[0].set_state_for_test(ControlPlaneState::Succeeded);
            record.updated_at = Some("2000-01-01T00:00:00+00:00".to_string());
        })
        .expect("age ghost");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-no-update-ghost"))
            .expect("no-update ghost run");
        agent_task_lifecycle::rewrite_record_for_test("run-no-update-ghost", |record| {
            record.tasks[0].set_state_for_test(ControlPlaneState::Succeeded);
            record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
            record.updated_at = None;
        })
        .expect("remove ghost heartbeat");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-ancient-queued-task"))
            .expect("ancient queued task run");
        agent_task_lifecycle::rewrite_record_for_test("run-ancient-queued-task", |record| {
            // Keep the serialized queued task to prove it alone is not ownership.
            record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
            record.updated_at = None;
        })
        .expect("age queued task without ownership");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-fresh-queued-task"))
            .expect("fresh queued task run");

        let filtered = discover_runs_with_options(
            AgentTaskDiscoveryFilter::All,
            AgentTaskDiscoveryOptions {
                repo: Some("matching-repo".to_string()),
                workspace: Some("/work/matching".to_string()),
                task_url: Some("https://example.test/issues/11086".to_string()),
                parent_id: Some("batch-11086".to_string()),
                ..Default::default()
            },
        )
        .expect("filtered discovery");
        let active = discover_runs(AgentTaskDiscoveryFilter::Active).expect("active discovery");

        assert_eq!(filtered.runs.len(), 1);
        assert_eq!(filtered.runs[0].run_id, "run-matching");
        let ghost = active
            .runs
            .iter()
            .find(|run| run.run_id == "run-queued-ghost")
            .expect("stale ghost remains reconcilable");
        assert_eq!(ghost.liveness, Some(AgentTaskLiveness::Stale));
        let no_update_ghost = active
            .runs
            .iter()
            .find(|run| run.run_id == "run-no-update-ghost")
            .expect("no-update ghost remains reconcilable");
        assert_eq!(no_update_ghost.liveness, Some(AgentTaskLiveness::Stale));
        let ancient_queued_task = active
            .runs
            .iter()
            .find(|run| run.run_id == "run-ancient-queued-task")
            .expect("ancient queued task remains reconcilable");
        assert_eq!(ancient_queued_task.counts.queued, 1);
        assert_eq!(ancient_queued_task.liveness, Some(AgentTaskLiveness::Stale));
        let fresh_queued_task = active
            .runs
            .iter()
            .find(|run| run.run_id == "run-fresh-queued-task")
            .expect("ownerless queued task remains reconcilable");
        assert_eq!(fresh_queued_task.liveness, Some(AgentTaskLiveness::Stale));
        assert_eq!(active.liveness_summary.expect("summary").stale, 6);

        let applied = reconcile_run("run-fresh-queued-task", false)
            .expect("ownerless queued task reconciles");
        assert_eq!(applied.reconciled, 1);
        assert_eq!(applied.runs[0].action, "reconciled");
        assert_eq!(
            lifecycle_status("run-fresh-queued-task")
                .expect("reconciled queued task")
                .state(),
            RunExecutionState::Cancelled
        );
    });
}

#[test]
fn discovery_federates_unmaterialized_cook_admissions_by_task_identity() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            "cook-pending-admission",
            serde_json::json!({
                "schema": "homeboy/unmaterialized-cook-binding/v1",
                "source": {
                    "repository": "Extra-Chill/homeboy",
                    "task_refs": ["https://github.com/Extra-Chill/homeboy/issues/14463"]
                },
                "worktree_ref": "/work/homeboy@fix-14463"
            }),
            "queued",
            "awaiting runner admission",
        )
        .expect("persist admission");
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("unrelated-materialized"))
            .expect("persist unrelated lifecycle record");

        let report = discover_runs_with_options(
            AgentTaskDiscoveryFilter::All,
            AgentTaskDiscoveryOptions {
                repo: Some("Extra-Chill/homeboy".to_string()),
                workspace: Some("/work/homeboy@fix-14463".to_string()),
                task_url: Some("https://github.com/Extra-Chill/homeboy/issues/14463".to_string()),
                ..Default::default()
            },
        )
        .expect("discover matching admission");

        assert_eq!(report.total, 1);
        assert_eq!(report.runs.len(), 1);
        let admission = &report.runs[0];
        assert_eq!(admission.run_id, "cook-pending-admission");
        assert_eq!(admission.state, RunExecutionState::Queued);
        assert_eq!(
            admission.task_url.as_deref(),
            Some("https://github.com/Extra-Chill/homeboy/issues/14463")
        );
        assert!(admission
            .commands
            .status
            .ends_with("cook-pending-admission"));
        assert_eq!(report.record_health.healthy, 1);
        assert_eq!(report.global_record_health.healthy, 2);
    });
}

#[test]
fn discovery_keeps_cancelled_unmaterialized_admissions_in_filtered_history() {
    with_isolated_home(|_| {
        let store = test_lifecycle_store();
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            "cook-cancelled-admission",
            serde_json::json!({
                "schema": "homeboy/unmaterialized-cook-binding/v1",
                "source": {
                    "repository": "Extra-Chill/homeboy",
                    "task_refs": ["https://github.com/Extra-Chill/homeboy/issues/14463"]
                }
            }),
            "queued",
            "awaiting runner admission",
        )
        .expect("persist admission");
        agent_task_lifecycle::rewrite_record_for_test("cook-cancelled-admission", |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Cancelled);
        })
        .expect("cancel admission");

        let report = discover_runs_with_options(
            AgentTaskDiscoveryFilter::All,
            AgentTaskDiscoveryOptions {
                task_url: Some("https://github.com/Extra-Chill/homeboy/issues/14463".to_string()),
                state: Some("cancelled".to_string()),
                ..Default::default()
            },
        )
        .expect("discover cancelled admission");

        assert_eq!(report.total, 1);
        assert_eq!(report.runs[0].run_id, "cook-cancelled-admission");
        assert_eq!(report.runs[0].state, RunExecutionState::Cancelled);
    });
}

#[test]
fn upgrade_admission_ignores_terminal_records_with_stale_owner_metadata() {
    with_isolated_home(|_| {
        for (run_id, state) in [
            ("terminal-succeeded", RunExecutionState::Succeeded),
            ("terminal-failed", RunExecutionState::Failed),
        ] {
            agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                agent_task_lifecycle::set_run_state(record, state);
                *record.metadata_for_test() = serde_json::json!({});
                record.set_runner_pid_for_test(u32::MAX);
            })
            .expect("terminal record stored");
        }

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
        assert!(admission.allows_controller_replacement());
        assert!(admission.blockers.is_empty());
    });
}

#[test]
fn upgrade_admission_ignores_a_stranded_runner_attempt_only_when_its_cook_is_terminal() {
    // A runner daemon restart can strand an attempt in `running`: runner
    // reconcile retires generations without touching it and the durable
    // reconciler leaves runner-owned records alone. A terminal Cook is
    // authoritative over its attempts; a live Cook proves nothing about them.
    for cook_terminal in [true, false] {
        with_isolated_home(|_| {
            let (cook_id, attempt_id) = ("stranded-cook", "stranded-cook-attempt-1");
            for run_id in [cook_id, attempt_id] {
                agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id))
                    .expect("submitted");
            }
            if cook_terminal {
                agent_task_lifecycle::rewrite_record_for_test(cook_id, |record| {
                    agent_task_lifecycle::set_run_state(record, RunExecutionState::Succeeded);
                })
                .expect("terminal cook stored");
            }
            agent_task_lifecycle::rewrite_record_for_test(attempt_id, |record| {
                record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
                record.updated_at = None;
                record.set_cook_id_for_test(cook_id);
                record.set_runner_binding_for_test(Some("lab"), Some("old-job"));
            })
            .expect("stranded attempt stored");

            let (records, health) =
                agent_task_lifecycle::read_all_records_with_health().expect("records");
            let admission =
                controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());
            let blocks_attempt = admission
                .blockers
                .iter()
                .any(|blocker| blocker.run_id == attempt_id);
            assert_eq!(
                blocks_attempt, !cook_terminal,
                "cook terminal: {cook_terminal}; blockers: {:?}",
                admission.blockers
            );
            if cook_terminal {
                assert!(admission.allows_controller_replacement());
            }
        });
    }
}

#[test]
fn controller_upgrade_admission_uses_liveness_and_active_record_health() {
    with_isolated_home(|_| {
        for run_id in ["stale-local", "live-owner", "unverified-runner"] {
            agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
        }
        agent_task_lifecycle::rewrite_record_for_test("stale-local", |record| {
            record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
            record.updated_at = None;
        })
        .expect("age local record");
        agent_task_lifecycle::mark_running("live-owner").expect("running");
        agent_task_lifecycle::rewrite_record_for_test("live-owner", |record| {
            record.set_runner_pid_for_test(std::process::id());
        })
        .expect("record live owner");
        agent_task_lifecycle::rewrite_record_for_test("unverified-runner", |record| {
            record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
            record.updated_at = None;
            record.set_runner_binding_for_test(Some("lab"), Some("old-job"));
        })
        .expect("record unverified runner");

        let store = homeboy_core::observation::ObservationStore::open_initialized()
            .expect("observation store");
        for index in 0..crate::agent_task_lifecycle::HEALTH_SAMPLE_LIMIT * 3 {
            store
                .upsert_imported_run(&homeboy_core::observation::RunRecord {
                    id: format!("malformed-upgrade-{index}"),
                    kind: "agent-task".to_string(),
                    started_at: "2026-01-01T00:00:00Z".to_string(),
                    status: "running".to_string(),
                    metadata_json: serde_json::json!({}),
                    ..Default::default()
                })
                .expect("insert malformed record");
        }

        let (records, health) = test_lifecycle_store().read_active_records().expect("read");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());

        assert_eq!(admission.stale, 2);
        assert_eq!(admission.active, 1);
        assert_eq!(admission.blockers.len(), 2);
        assert!(admission.blockers.iter().any(|blocker| {
            blocker.run_id == "live-owner"
                && blocker.action == "homeboy --placement local agent-task status live-owner"
        }));
        let runner = admission
            .blockers
            .iter()
            .find(|blocker| blocker.run_id == "unverified-runner")
            .expect("unverified runner blocks");
        assert_eq!(runner.reason, "runner_heartbeat_stale");
        assert_eq!(runner.action, "homeboy runner reconcile lab");
        assert!(!admission
            .blockers
            .iter()
            .any(|blocker| blocker.run_id == "stale-local"));
        assert_eq!(admission.record_health["malformed"], 60);
        assert!(
            admission.record_health["samples"].as_array().unwrap().len()
                <= crate::agent_task_lifecycle::HEALTH_SAMPLE_LIMIT
        );
    });
}

#[test]
fn stale_runner_blocker_clears_only_with_direct_zero_job_evidence() {
    let blocker = homeboy_upgrade::upgrade::ControllerUpgradeBlocker {
        run_id: "stale-run".to_string(),
        owner: "runner_session".to_string(),
        scope: "runner `lab` and its current daemon session".to_string(),
        postcondition: "idle".to_string(),
        liveness: "stale",
        reason: "runner_heartbeat_stale".to_string(),
        action: "homeboy runner reconcile lab".to_string(),
    };

    let admission = homeboy_upgrade::upgrade::ControllerUpgradeAdmission {
        schema: "homeboy/controller-upgrade-admission/v1",
        active: 0,
        stale: 1,
        suspect: 0,
        unreconciled: 0,
        reconcilable: 0,
        record_health: serde_json::Value::Null,
        blockers: vec![blocker],
    };

    let idle = super::discovery::filter_idle_runner_stale_blockers(admission.clone(), |_| Some(0));
    assert!(
        idle.blockers.is_empty(),
        "direct zero proves no active owner"
    );
    let busy = super::discovery::filter_idle_runner_stale_blockers(admission.clone(), |_| Some(1));
    assert_eq!(busy.blockers.len(), 1, "active work still blocks");
    let unknown = super::discovery::filter_idle_runner_stale_blockers(admission, |_| None);
    assert_eq!(unknown.blockers.len(), 1, "unverified work still blocks");
}

#[test]
fn upgrade_admission_keeps_a_live_provider_owner_active_despite_heartbeat_lag() {
    with_isolated_home(|_| {
        let run_id = "lagging-heartbeat-advancing-provider";
        let plan = discovery_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
        agent_task_lifecycle::mark_running(run_id).expect("running");
        agent_task_lifecycle::reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            run_id,
            &plan.tasks[0],
            1,
        )
        .expect("provider reserved");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            // Simulate a lagging lifecycle heartbeat after the provider owner
            // refreshed its durable execution ownership.
            record.updated_at = Some("2000-01-01T00:00:00+00:00".to_string());
            // A legacy persisted latch is ignored; liveness is derived.
            record.metadata_for_test()["stale_running"] = serde_json::json!(true);
        })
        .expect("lagging heartbeat fixture");

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());

        assert_eq!(admission.active, 1);
        assert_eq!(admission.stale, 0);
        assert_eq!(admission.blockers.len(), 1);
        assert_eq!(admission.blockers[0].liveness, "active");
        assert_eq!(
            admission.blockers[0].action,
            format!("homeboy --placement local agent-task status {run_id}")
        );
        assert!(!admission.blockers[0].action.contains("cancel"));
    });
}

/// Every kind of live owner blocks as active: this process, and a queued run
/// whose daemon step holds custody without any recorded process.
#[test]
fn an_active_run_blocking_an_upgrade_is_not_called_stale() {
    with_isolated_home(|_| {
        for run_id in ["live-local", "live-step"] {
            agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
        }
        agent_task_lifecycle::mark_running("live-local").expect("running");
        agent_task_lifecycle::rewrite_record_for_test("live-step", |record| {
            record.set_current_execution_intent_for_test("agent-task-exec:live-step:1:0");
        })
        .expect("step custody");

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());

        assert_eq!(admission.blockers.len(), 2);
        for blocker in &admission.blockers {
            assert_eq!(blocker.liveness, "active", "{}", blocker.run_id);
            assert_eq!(blocker.reason, "active_run", "{}", blocker.run_id);
        }
    });
}

#[test]
fn upgrade_admission_keeps_ambiguous_controller_evidence_fail_closed_and_read_only() {
    with_isolated_home(|_| {
        let run_id = "ambiguous-provider-owner";
        let plan = discovery_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
        agent_task_lifecycle::mark_running(run_id).expect("running");
        agent_task_lifecycle::reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            run_id,
            &plan.tasks[0],
            1,
        )
        .expect("provider reserved");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.updated_at = Some("2000-01-01T00:00:00+00:00".to_string());
            // Zero is not a process identity and must not be treated as a dead
            // owner merely because the heartbeat is old.
            record.set_runner_pid_for_test(0);
            // A legacy persisted latch is ignored; liveness is derived.
            record.metadata_for_test()["stale_running"] = serde_json::json!(true);
        })
        .expect("ambiguous owner fixture");

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());

        assert_eq!(admission.unreconciled, 1);
        assert_eq!(admission.blockers.len(), 1);
        assert_eq!(admission.blockers[0].liveness, "unreconciled");
        assert_eq!(
            admission.blockers[0].action,
            format!("homeboy --placement local agent-task reconcile {run_id} --dry-run")
        );
        assert!(!admission.blockers[0].action.contains("cancel"));
    });
}

#[cfg(unix)]
#[test]
fn upgrade_admission_classifies_a_proven_dead_controller_owner_as_stale() {
    with_isolated_home(|_| {
        let run_id = "dead-provider-owner";
        let plan = discovery_plan();
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submitted");
        agent_task_lifecycle::mark_running(run_id).expect("running");
        agent_task_lifecycle::reserve_provider_execution_in_store(
            &test_lifecycle_store(),
            run_id,
            &plan.tasks[0],
            1,
        )
        .expect("provider reserved");
        let mut owner = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("owner process");
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.updated_at = Some("2000-01-01T00:00:00+00:00".to_string());
            record.set_runner_pid_for_test(owner.id());
        })
        .expect("dead owner fixture");
        owner.kill().expect("stop owner");
        owner.wait().expect("reap owner");

        let (records, health) =
            agent_task_lifecycle::read_all_records_with_health().expect("records");
        let admission =
            controller_upgrade_admission_for_records(&records, health, chrono::Utc::now());

        assert_eq!(admission.stale, 1);
        assert!(admission.blockers.is_empty());
        assert!(admission.allows_controller_replacement());
    });
}

#[test]
fn discovery_runner_backed_run_emits_runner_scoped_commands() {
    with_isolated_home(|_| {
        agent_task_lifecycle::submit_plan(&discovery_plan(), Some("run-runner-commands"))
            .expect("submitted");
        agent_task_lifecycle::rewrite_record_for_test("run-runner-commands", |record| {
            agent_task_lifecycle::set_run_state(record, RunExecutionState::Running);
            record.tasks[0].set_state_for_test(ControlPlaneState::Running);
            record.set_runner_binding_for_test(Some("homeboy-lab"), None);
        })
        .expect("runner-backed record stored");

        let report = discover_runs(AgentTaskDiscoveryFilter::All).expect("listed");
        let run = report
            .runs
            .iter()
            .find(|run| run.run_id == "run-runner-commands")
            .expect("runner-backed run listed");

        // Commands must be valid for the run's location: runner-scoped.
        assert_eq!(
            run.commands.status,
            "homeboy runner exec homeboy-lab -- homeboy agent-task status run-runner-commands"
        );
        assert_eq!(
            run.commands.logs,
            "homeboy runner exec homeboy-lab -- homeboy runs logs run-runner-commands"
        );
        assert_eq!(
            run.commands.review,
            "homeboy runner exec homeboy-lab -- homeboy agent-task review run-runner-commands"
        );
        assert_eq!(
            run.commands.reconcile,
            "homeboy runner exec homeboy-lab -- homeboy agent-task reconcile run-runner-commands --dry-run"
        );
    });
}

#[test]
fn discovery_keeps_controller_handoff_commands_resolvable_after_runner_reconnect() {
    with_isolated_home(|_| {
        let command = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
        ];
        agent_task_lifecycle::record_lab_offload_planned(
            agent_task_lifecycle::LabOffloadProxyPlan {
                run_id: "controller-handoff-reconnect",
                runner_id: "homeboy-lab",
                remote_workspace: "/runner/workspace/homeboy",
                remote_command: &command,
                durable_plan: Some(&discovery_plan()),
            },
        )
        .expect("controller handoff persisted before runner acceptance");
        let before_acceptance = discover_runs(AgentTaskDiscoveryFilter::Active).expect("listed");
        let queued = before_acceptance
            .runs
            .iter()
            .find(|run| run.run_id == "controller-handoff-reconnect")
            .expect("unaccepted controller handoff listed");
        assert_eq!(
            queued.commands.status,
            "homeboy --placement local agent-task status controller-handoff-reconnect"
        );
        agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
            run_id: "controller-handoff-reconnect",
            runner_id: "homeboy-lab",
            runner_job_id: "reconnected-daemon-job",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        })
        .expect("accepted handoff remains controller materialized");

        let report = discover_runs(AgentTaskDiscoveryFilter::Active).expect("listed");
        let run = report
            .runs
            .iter()
            .find(|run| run.run_id == "controller-handoff-reconnect")
            .expect("accepted controller handoff listed");

        assert_eq!(run.runner_id.as_deref(), Some("homeboy-lab"));
        assert_eq!(
            run.commands.status,
            "homeboy --placement local agent-task status controller-handoff-reconnect"
        );
        assert_eq!(
            run.commands.logs,
            "homeboy --placement local runs logs controller-handoff-reconnect"
        );
        assert!(agent_task_lifecycle::reconcile_status(&run.run_id).is_ok());
        assert!(agent_task_lifecycle::logs(&run.run_id).is_ok());
    });
}

fn record_stale_accepted_lab_handoff(run_id: &str, runner_id: &str) {
    let command = vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
    ];
    agent_task_lifecycle::submit_plan(&discovery_plan(), Some(run_id)).expect("submitted");
    agent_task_lifecycle::record_detached_lab_run(agent_task_lifecycle::DetachedLabRunRecord {
        run_id,
        runner_id,
        runner_job_id: "accepted-daemon-job",
        remote_workspace: "/runner/workspace/homeboy",
        remote_command: &command,
    })
    .expect("accepted Lab handoff");
    agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
        record.submitted_at = "2000-01-01T00:00:00+00:00".to_string();
        record.updated_at = Some("2000-01-01T00:00:00+00:00".to_string());
        record.set_detached_handoff_for_test(None);
    })
    .expect("age accepted handoff");
}

pub(super) struct RunnerAuthorityFixture {
    authority: agent_task_lifecycle::RunnerAuthority,
    connected: bool,
    live_job_authority: agent_task_lifecycle::RunnerLiveJobAuthority,
}

impl RunnerAuthorityFixture {
    pub(super) fn configured_disconnected() -> Self {
        Self {
            authority: agent_task_lifecycle::RunnerAuthority::Configured,
            connected: false,
            live_job_authority: agent_task_lifecycle::RunnerLiveJobAuthority::Unknown,
        }
    }

    fn configured_idle() -> Self {
        Self {
            authority: agent_task_lifecycle::RunnerAuthority::Configured,
            connected: true,
            live_job_authority: agent_task_lifecycle::RunnerLiveJobAuthority::Idle,
        }
    }

    pub(super) fn removed() -> Self {
        Self {
            authority: agent_task_lifecycle::RunnerAuthority::Removed,
            connected: false,
            live_job_authority: agent_task_lifecycle::RunnerLiveJobAuthority::Unknown,
        }
    }

    fn unknown() -> Self {
        Self {
            authority: agent_task_lifecycle::RunnerAuthority::Unknown,
            connected: false,
            live_job_authority: agent_task_lifecycle::RunnerLiveJobAuthority::Unknown,
        }
    }
}

impl agent_task_lifecycle::RunnerContinuationProvider for RunnerAuthorityFixture {
    fn runner_job_log_snapshot(
        &self,
        _runner_id: &str,
        _job_id: &str,
    ) -> homeboy_core::Result<homeboy_core::api_jobs::RunnerJobLogSnapshot> {
        Err(homeboy_core::Error::internal_unexpected(
            "unused in fixture",
        ))
    }

    fn is_runner_connected(&self, _runner_id: &str) -> bool {
        self.connected
    }

    fn runner_authority(&self, _runner_id: &str) -> agent_task_lifecycle::RunnerAuthority {
        self.authority
    }

    fn runner_live_job_authority(
        &self,
        _runner_id: &str,
    ) -> agent_task_lifecycle::RunnerLiveJobAuthority {
        self.live_job_authority
    }

    fn run_continuation_exec(
        &self,
        _runner_id: &str,
        _cwd: &str,
        _command: &[String],
        _run_id: &str,
    ) -> homeboy_core::Result<i32> {
        Err(homeboy_core::Error::internal_unexpected(
            "unused in fixture",
        ))
    }
}

#[derive(Clone)]
struct SucceedingExecutor;

impl AgentTaskExecutorAdapter for SucceedingExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("ok".to_string()),
            ..Default::default()
        }
    }
}

struct LocalBoundaryExecutor {
    run_id: String,
    observed: Arc<Mutex<Option<Value>>>,
}

impl AgentTaskExecutorAdapter for LocalBoundaryExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        let record = lifecycle_status(&self.run_id).expect("local provider record");
        *self.observed.lock().expect("provider boundary") =
            Some(serde_json::json!(record.provider_executions()[0].state));
        SucceedingExecutor.execute(request, context)
    }
}

struct TimeoutExecutor;

impl AgentTaskExecutorAdapter for TimeoutExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Timeout,
            summary: Some("provider exceeded timeout_ms=50".to_string()),
            failure_classification: Some(AgentTaskFailureClassification::Timeout),
            evidence_refs: vec![AgentTaskEvidenceRef {
                kind: "executor-result".to_string(),
                uri: "file:///tmp/executor-result.json".to_string(),
                label: Some("executor result".to_string()),
            }],
            diagnostics: vec![AgentTaskDiagnostic {
                class: "agent_task.provider_timeout".to_string(),
                message: "provider exceeded timeout_ms=50".to_string(),
                data: serde_json::json!({ "timeout_ms": 50 }),
            }],
            ..Default::default()
        }
    }
}

struct TimeoutAfterWritingPatchExecutor;

impl AgentTaskExecutorAdapter for TimeoutAfterWritingPatchExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        let workspace = request.workspace.root.expect("attempt workspace");
        std::fs::write(
            Path::new(&workspace).join("timeout-candidate.txt"),
            "recovered after timeout\n",
        )
        .expect("write candidate");
        std::thread::sleep(std::time::Duration::from_millis(25));
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("provider completed after its deadline".to_string()),
            ..Default::default()
        }
    }
}

struct CapturingExecutor {
    observed_request: Arc<Mutex<Option<AgentTaskRequest>>>,
}

#[derive(Clone)]
struct CountingExecutor {
    calls: Arc<AtomicUsize>,
}

impl AgentTaskExecutorAdapter for CountingExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("ok".to_string()),
            ..Default::default()
        }
    }
}

struct RotationThenSuccess {
    calls: Arc<AtomicUsize>,
}

impl AgentTaskExecutorAdapter for RotationThenSuccess {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        AgentTaskOutcome {
            task_id: request.task_id,
            status: if call == 0 {
                AgentTaskOutcomeStatus::ProviderError
            } else {
                AgentTaskOutcomeStatus::Succeeded
            },
            failure_classification: (call == 0).then_some(AgentTaskFailureClassification::Provider),
            ..Default::default()
        }
    }
}

impl AgentTaskExecutorAdapter for CapturingExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        *self
            .observed_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request.clone());
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("ok".to_string()),
            ..Default::default()
        }
    }
}

fn create_git_repo(path: &Path) {
    std::fs::create_dir_all(path).expect("repo dir");
    homeboy_core::test_support::run_git_fixture_command(path, &["init", "-q"]);
    homeboy_core::test_support::run_git_fixture_command(
        path,
        &["config", "user.email", "homeboy@example.com"],
    );
    homeboy_core::test_support::run_git_fixture_command(
        path,
        &["config", "user.name", "Homeboy Test"],
    );
    std::fs::write(path.join("README.md"), "initial\n").expect("readme");
    homeboy_core::test_support::run_git_fixture_command(path, &["add", "."]);
    homeboy_core::test_support::run_git_fixture_command(path, &["commit", "-q", "-m", "initial"]);
}

fn test_plan() -> AgentTaskPlan {
    AgentTaskPlan::new(
        "service-plan",
        vec![AgentTaskRequest {
            schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: "service-task".to_string(),
            group_key: None,
            parent_plan_id: None,
            executor: AgentTaskExecutor {
                backend: "test".to_string(),
                selector: Some("service".to_string()),
                runtime_selection: None,
                required_capabilities: Vec::new(),
                secret_env: Vec::new(),
                model: None,
                config: Value::Null,
            },
            instructions: "run".to_string(),
            inputs: Value::Null,
            source_refs: Vec::new(),
            workspace: AgentTaskWorkspace::default(),
            component_contracts: Vec::new(),
            policy: AgentTaskPolicy::default(),
            limits: AgentTaskLimits::default(),
            expected_artifacts: Vec::new(),
            artifact_declarations: Vec::new(),
            output_declarations: Vec::new(),
            runtime_tools: Vec::new(),
            metadata: Value::Null,
            provider_readiness_routing: None,
            cook_baseline: None,
        }],
    )
}

fn aggregate_with_outcome(metadata: Value) -> AgentTaskAggregate {
    AgentTaskAggregate {
        schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
        plan_id: "service-plan".to_string(),
        totals: AgentTaskAggregateTotals {
            succeeded: 1,
            ..Default::default()
        },
        outcomes: vec![AgentTaskOutcome {
            task_id: "service-task".to_string(),
            status: AgentTaskOutcomeStatus::Succeeded,
            metadata,
            ..Default::default()
        }],
        events: Vec::new(),
        artifact_lineage: Vec::new(),
        child_runs: Vec::new(),
        artifact_bindings: Vec::new(),
        queue: Default::default(),
    }
}

fn discovery_plan() -> AgentTaskPlan {
    let mut plan = test_plan();
    plan.group_key = Some("homeboy".to_string());
    plan.tasks[0].group_key = Some("homeboy".to_string());
    plan.tasks[0].source_refs = vec![AgentTaskSourceRef {
        kind: "task".to_string(),
        uri: "https://github.com/Extra-Chill/homeboy/issues/4386".to_string(),
        revision: None,
    }];
    plan.tasks[0].workspace.root = Some("/tmp/homeboy".to_string());
    plan.tasks[0].workspace.slug = Some("homeboy".to_string());
    plan
}

fn index_cook_attempt(cook_id: &str, run_id: &str) {
    index_cook_attempts(cook_id, run_id, run_id);
}

fn index_cook_attempts(cook_id: &str, first_run_id: &str, latest_run_id: &str) {
    agent_task_lifecycle::replace_cook_index_for_test(&agent_task_lifecycle::AgentTaskCookIndex {
        schema: "homeboy/agent-task-cook-index/v1".to_string(),
        cook_id: cook_id.to_string(),
        latest_run_id: latest_run_id.to_string(),
        latest_substantive_candidate: None,
        cancellation_fence: None,
        attempts: [first_run_id, latest_run_id]
            .into_iter()
            .enumerate()
            .map(
                |(index, run_id)| agent_task_lifecycle::AgentTaskCookIndexAttempt {
                    attempt: (index + 1) as u32,
                    run_id: run_id.to_string(),
                    recorded_at: chrono::Utc::now().to_rfc3339(),
                },
            )
            .collect(),
    })
    .expect("index Cook attempt");
}

/// #18377: a live daemon that admits work owns the queued submission, so a
/// refused build replacement is not reported as the scheduling blocker beside
/// `admits_work: true`.
#[test]
fn scheduling_blocker_never_pairs_a_serving_daemon_with_a_replacement_error() {
    use homeboy_control_plane_contract::ControlPlaneBlockerDaemon;
    let replacement_refused = || {
        Err(homeboy_core::Error::internal_unexpected(
            "service manager systemd did not bring up a replacement daemon: pid 1 is still serving lease `l`",
        ))
    };
    let serving = ControlPlaneBlockerDaemon {
        admits_work: true,
        summary: "daemon process is live and its API is reachable".into(),
    };
    assert_eq!(
        scheduling_daemon_blocker(replacement_refused(), Some(serving.clone())),
        None
    );
    assert_eq!(scheduling_daemon_blocker(Ok(()), Some(serving)), None);

    // A daemon that cannot admit work is the one cause, with its start error.
    let unavailable = ControlPlaneBlockerDaemon {
        admits_work: false,
        summary: "no live daemon".into(),
    };
    let blocker = scheduling_daemon_blocker(replacement_refused(), Some(unavailable))
        .expect("an unavailable daemon blocks scheduling");
    assert_eq!(blocker["daemon"]["admits_work"], false);
    assert_eq!(blocker["next_action"], "homeboy daemon recover");
    assert!(blocker["error"]
        .as_str()
        .unwrap()
        .contains("replacement daemon"));
    let blocker = scheduling_daemon_blocker(replacement_refused(), None)
        .expect("no daemon status blocks scheduling");
    assert!(blocker["daemon"].is_null());
}
