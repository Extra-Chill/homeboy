//! Cross-store boundary evidence. Subprocesses stop at durable boundaries; the
//! counted executor is reached only through the exact lifecycle claim.
use super::*;
use crate::agent_task_service::execution_step::execution_step_fixtures::kill_test_child_at_marker;
use homeboy_core::daemon::step_job::{self, StepJobDriver};
use homeboy_core::test_support::ControllerJobHarness;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn agent_task_execution_wait_blockers_and_budget() {
    use homeboy_core::daemon::controller_job_driver::ControllerJobDriver;
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        for (index, reason) in [
            "daemon_incompatible",
            "daemon_not_fresh",
            "stale_jobs",
            "capacity_reached",
            "pressure",
        ]
        .into_iter()
        .enumerate()
        {
            let subject = format!("wait-table-{index}");
            let binding = admission_binding(&home.path().join("inputs"), &subject, None);
            agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &store, &subject, binding, "queued", "test",
            )
            .unwrap();
            let intent = current_intent(&store, &subject);
            let mut request = intent.step.clone();
            request.wait.runner_eligible = Some("boundary-runner".into());
            request.wait.not_before = None;
            let harness = ControllerJobHarness::durable(
                Arc::new(StepJobDriver),
                serde_json::to_value(&request).unwrap(),
                &homeboy_core::paths::observation_db().unwrap(),
                "wait-table",
            )
            .unwrap();
            let since = (chrono::Utc::now() - chrono::Duration::minutes(11)).to_rfc3339();
            harness
                .handle()
                .progress(serde_json::json!({
                    "phase": "waiting", "runner_eligible": "boundary-runner",
                    "reason": reason, "waiting_since": since,
                }))
                .unwrap();
            let record = store.read_record(&subject).unwrap();
            let wait = execution_step_wait(&record).expect("live step wait");
            assert_eq!(wait["reason"], reason);
            assert_eq!(wait["waiting_since"], since);
            let action = wait["next_action"].as_str().unwrap();
            if matches!(reason, "daemon_incompatible" | "daemon_not_fresh") {
                assert_eq!(
                    action,
                    "homeboy runner refresh-homeboy boundary-runner --reconnect"
                );
            } else {
                assert!(!action.is_empty());
            }
            let resource = crate::orchestration::project_record(&record, None, None).unwrap();
            assert!(serde_json::to_value(resource)
                .unwrap()
                .to_string()
                .contains(reason));
            // #20380: busy and pressured runners wait; only convergence exhausts.
            let bounded = step_job::runner_wait_is_bounded(reason);
            assert_eq!(
                bounded,
                !matches!(reason, "capacity_reached" | "pressure"),
                "{reason}"
            );
            if bounded {
                let refusal = reason.to_string();
                step_job::register_step_runner_eligibility(Arc::new(move |_| Err(refusal.clone())));
                let resumed =
                    agent_task_lifecycle::rearm_unmaterialized_cook_admission(&subject).unwrap();
                assert_eq!(
                    serde_json::to_value(&resumed.execution_step().resume_probe).unwrap()["reason"],
                    reason
                );
                let prepared = StepJobDriver
                    .prepare(serde_json::to_value(&request).unwrap())
                    .unwrap();
                let error = StepJobDriver
                    .execute(prepared, harness.handle())
                    .unwrap_err();
                assert_eq!(error.details["step_outcome"], "runner_eligibility_timeout");
                assert_eq!(error.details["wait_reason"], reason);
            }
        }
        step_job::register_step_runner_eligibility(Arc::new(|_| Ok(())));
    });
}

/// #20178: a step held by the controller daemon's own host pressure is the
/// Cook's current blocker, naming the controller host with its load and
/// threshold, even when the source attempt is already settled (a recovery
/// step targets a terminal attempt).
#[test]
fn controller_pressure_deferred_step_is_the_cook_blocker_naming_the_controller() {
    use homeboy_core::test_support::EnvVarGuard;
    register_execution_step_hooks();
    with_isolated_home(|home| {
        let _sample = EnvVarGuard::set(
            homeboy_core::runner_pressure::SAMPLE_ENV,
            r#"{"cpu":30000,"load_fallback":true,"observed_load_per_cpu":30000,"logical_cpus":18}"#,
        );
        let store = test_lifecycle_store();
        let subject = "cook-controller-pressure";
        let binding = admission_binding(&home.path().join("inputs"), subject, None);
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store, subject, binding, "queued", "test",
        )
        .unwrap();
        let mut request = current_intent(&store, subject).step;
        request.wait = Default::default();
        let harness = ControllerJobHarness::durable_queued(
            Arc::new(StepJobDriver),
            serde_json::to_value(&request).unwrap(),
            &homeboy_core::paths::observation_db().unwrap(),
            "controller-pressure",
        )
        .unwrap();
        harness.start_via_controller_boundary().unwrap();
        assert_eq!(
            harness.job().unwrap().status,
            homeboy_core::api_jobs::JobStatus::Queued
        );

        let mut record = store.read_record(subject).unwrap();
        record.set_state_for_test(RunExecutionState::Succeeded);
        let wait = execution_step_wait(&record).expect("admission wait is the blocker");
        assert_eq!(wait["reason"], "pressure");
        assert_eq!(wait["host"], "controller");
        assert_eq!(wait["observed_load_per_cpu"], 3.0);
        assert_eq!(wait["load_per_cpu_threshold"], 1.0);
        let resource = crate::orchestration::project_record(&record, None, None).unwrap();
        let blocker = resource
            .blocker
            .expect("settled Cook still shows the step blocker");
        assert_eq!(blocker.reason.as_deref(), Some("pressure"));
        assert_eq!(
            blocker.message,
            "queued: held by controller pressure (observed load 3.00/CPU ≥ budget 1.00/CPU)"
        );
        assert_eq!(resource.phase.as_deref(), Some("admission"));
        harness
            .cancel_keyed(harness.job().unwrap().id, "test cleanup")
            .unwrap();
    });
}

/// Controller load from #20206: 3.0 per CPU on the load-average fallback,
/// against the default 1.0/CPU budget.
const CONTROLLER_LOAD: &str =
    r#"{"cpu":30000,"load_fallback":true,"observed_load_per_cpu":30000,"logical_cpus":18}"#;

/// A regate report for `run_id` whose gates run where `gates` says.
fn regate_report(
    run_id: &str,
    gates: homeboy_control_plane_contract::ControlPlaneGatePlacement,
) -> CookRecoveryReport {
    CookRecoveryReport {
        schema: "homeboy/agent-task-cook-recovery/v1",
        cook_id: run_id.into(),
        run_id: run_id.into(),
        status: "admitted".into(),
        step: CookRecoveryStep::Regate,
        preflight: false,
        overrides: None,
        regate: None,
        gate_placement: Some(gates),
        component_gate_summary: None,
        admission: None,
        result: None,
        failure: None,
    }
}

/// Admit the regate step for `report` and hand its frozen step to `submit`,
/// which returns the daemon job id it bound.
fn admit_regate(
    report: &CookRecoveryReport,
    submit: impl Fn(&step_job::StepJobRequest) -> String + 'static,
) {
    with_recovery_step_submit_for_test(
        move |intent| Ok(submit(&intent.step)),
        || admit_recovery_execution_step(report, &CookRecoveryOverrides::default()),
    )
    .unwrap();
}

/// Replace `step`'s child with one that touches `marker`, keeping its
/// recorded placement and identity.
fn touching(mut step: step_job::StepJobRequest, marker: &Path) -> step_job::StepJobRequest {
    step.program = "/bin/sh".into();
    step.args = vec![
        "-c".into(),
        "touch \"$1\"".into(),
        "sh".into(),
        marker.display().to_string(),
    ];
    step.wait = Default::default();
    step
}

/// #20206: a Cook execution step admitted to the Lab, and a `--placement lab`
/// regate of a locally placed Cook, are admitted while controller load is
/// over budget: their heavy work is admitted by the Lab, not this host.
#[test]
fn lab_placed_cook_and_regate_steps_are_admitted_under_controller_pressure() {
    use homeboy_core::test_support::EnvVarGuard;
    register_execution_step_hooks();
    with_isolated_home(|home| {
        let _sample = EnvVarGuard::set(homeboy_core::runner_pressure::SAMPLE_ENV, CONTROLLER_LOAD);
        let store = test_lifecycle_store();
        let cook = "cook-lab-pressure";
        let mut binding = admission_binding(&home.path().join("cook-inputs"), cook, None);
        binding["placement"] = serde_json::json!({"requested": "lab", "runner_ref": "lab-a"});
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store, cook, binding, "queued", "test",
        )
        .unwrap();
        let cook_step = current_intent(&store, cook).step;

        let regate = "cook-regate-lab-pressure";
        let binding = admission_binding(&home.path().join("regate-inputs"), regate, None);
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store, regate, binding, "queued", "test",
        )
        .unwrap();
        let captured = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&captured);
        admit_regate(
            &regate_report(
                regate,
                homeboy_control_plane_contract::ControlPlaneGatePlacement::Lab {
                    runner_id: "lab-a".into(),
                },
            ),
            move |step| {
                *slot.lock().unwrap() = Some(step.clone());
                "regate-lab-job".into()
            },
        );
        let regate_step = captured.lock().unwrap().take().expect("regate step");

        for (name, step) in [("cook", cook_step), ("regate", regate_step)] {
            assert_eq!(
                step.execution_placement,
                step_job::StepPlacement::Lab,
                "{name}"
            );
            let marker = home.path().join(format!("{name}-ran"));
            let harness = ControllerJobHarness::durable_queued(
                Arc::new(StepJobDriver),
                serde_json::to_value(touching(step, &marker)).unwrap(),
                &home.path().join(format!("{name}-jobs.sqlite")),
                name,
            )
            .unwrap();
            harness.start_via_controller_boundary().unwrap();
            let _ = harness.wait_until_terminal();
            assert!(marker.exists(), "{name} step was held by controller load");
        }
    });
}

/// #20206: a regate whose gates run on this controller is local work: it is
/// held by controller load, and status projects it as `queued` with the
/// recorded reason and observed load against the budget, not in flight.
#[test]
fn local_regate_held_by_controller_pressure_projects_as_queued() {
    use homeboy_core::test_support::EnvVarGuard;
    register_execution_step_hooks();
    with_isolated_home(|home| {
        let _sample = EnvVarGuard::set(homeboy_core::runner_pressure::SAMPLE_ENV, CONTROLLER_LOAD);
        let store = test_lifecycle_store();
        let run = "cook-regate-local-pressure";
        let mut binding = admission_binding(&home.path().join("inputs"), run, None);
        binding["placement"] = serde_json::json!({"requested": "lab", "runner_ref": "lab-a"});
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store, run, binding, "queued", "test",
        )
        .unwrap();
        let harness = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&harness);
        admit_regate(
            &regate_report(
                run,
                homeboy_control_plane_contract::ControlPlaneGatePlacement::Local,
            ),
            move |step| {
                assert_eq!(step.execution_placement, step_job::StepPlacement::Local);
                let marker = std::env::temp_dir().join(format!("never-{}", uuid::Uuid::new_v4()));
                let mut step = touching(step.clone(), &marker);
                step.wait = Default::default();
                let job = ControllerJobHarness::durable_queued(
                    Arc::new(StepJobDriver),
                    serde_json::to_value(step).unwrap(),
                    &homeboy_core::paths::observation_db().unwrap(),
                    "regate-local",
                )
                .unwrap();
                let id = job.job().unwrap().id.to_string();
                *slot.lock().unwrap() = Some(job);
                id
            },
        );
        let harness = harness.lock().unwrap().take().expect("regate job");
        harness.start_via_controller_boundary().unwrap();
        assert_eq!(
            harness.job().unwrap().status,
            homeboy_core::api_jobs::JobStatus::Queued
        );

        let record = store.read_record(run).unwrap();
        let projection = recovery_step_projection(&store, &record).expect("recovery step");
        assert_eq!(projection["state"], "queued", "{projection}");
        let blocker = &projection["blocker"];
        assert_eq!(blocker["reason"], "pressure", "{blocker}");
        assert_eq!(blocker["host"], "controller", "{blocker}");
        assert_eq!(blocker["observed_load_per_cpu"], 3.0, "{blocker}");
        assert_eq!(blocker["load_per_cpu_threshold"], 1.0, "{blocker}");
        assert_eq!(
            blocker["message"],
            "queued: held by controller pressure (observed load 3.00/CPU ≥ budget 1.00/CPU)"
        );
        harness
            .cancel_keyed(harness.job().unwrap().id, "test cleanup")
            .unwrap();
    });
}

#[test]
fn pressured_runner_admission_reports_wait_and_outlives_the_budget() {
    use homeboy_core::runner_pressure::{self, PressureThresholds};
    use homeboy_core::test_support::EnvVarGuard;
    use serde_json::json;

    with_isolated_home(|home| {
        let _sample = EnvVarGuard::set(
            runner_pressure::SAMPLE_ENV,
            r#"{"cpu":7,"io":1905,"observed_load_per_cpu":4700}"#,
        );
        let _budget = EnvVarGuard::set("HOMEBOY_RUNNER_WAIT_BUDGET_SECONDS", "0");
        let limits = PressureThresholds {
            io: 10,
            ..Default::default()
        };
        let sample = runner_pressure::sample(&limits);
        let reason = sample.admission_reason.clone().expect("pressured runner");
        let context = json!({"pressure": sample, "pressure_thresholds": limits});
        step_job::register_step_runner_wait_context(Arc::new(move |runner| {
            if runner == "pressured-fixture" {
                context.clone()
            } else {
                Value::Null
            }
        }));
        let probes = Arc::new(AtomicUsize::new(0));
        let probed = probes.clone();
        step_job::register_step_runner_eligibility(Arc::new(move |runner| {
            assert_eq!(runner, "pressured-fixture");
            probed.fetch_add(1, Ordering::SeqCst);
            Err(reason.clone())
        }));
        register_execution_step_hooks();

        let store = test_lifecycle_store();
        let subject = "cook-pressured-fixture";
        let binding = admission_binding(&home.path().join("inputs"), subject, None);
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store, subject, binding, "queued", "test",
        )
        .unwrap();
        let mut request = current_intent(&store, subject).step;
        let marker = home.path().join("child-started");
        request.program = "/bin/sh".into();
        request.args = vec![
            "-c".into(),
            "touch \"$1\"".into(),
            "sh".into(),
            marker.display().to_string(),
        ];
        request.wait.runner_eligible = Some("pressured-fixture".into());
        request.wait.not_before = None;
        let harness = ControllerJobHarness::durable_queued(
            Arc::new(StepJobDriver),
            json!(request),
            &homeboy_core::paths::observation_db().unwrap(),
            "pressure-fixture",
        )
        .unwrap();
        harness.start_via_controller_boundary().unwrap();
        let wait = (0..200)
            .find_map(|_| {
                let record = store.read_record(subject).unwrap();
                let wait = execution_step_wait(&record);
                if wait.is_none() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                wait
            })
            .expect("supervisor published a live admission wait");
        let headline = wait["headline"].as_str().unwrap();
        assert!(headline.starts_with("waiting for pressured-fixture: io pressure 19.05% > 10% (cpu 0.07%, load 0.47/CPU), "), "{headline}");
        assert!(headline.ends_with('s'));
        println!("{headline}");

        // #20380: pressure is never a bounded wait. The budget is checked
        // before each new probe, so a second probe proves the step outlived
        // its zero budget: still waiting, not spawned, not timed out.
        let deadline = Instant::now() + Duration::from_secs(30);
        while probes.load(Ordering::SeqCst) < 2 {
            assert!(
                !harness.job().unwrap().status.is_terminal(),
                "the wait budget ended a pressured step"
            );
            assert!(Instant::now() < deadline, "runner was not probed again");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!harness.job().unwrap().status.is_terminal());
        assert!(execution_step_wait(&store.read_record(subject).unwrap()).is_some());
        assert!(!marker.exists());
        harness
            .cancel_via_controller_boundary("test cleanup")
            .unwrap();
        assert_eq!(
            harness.wait_until_terminal().unwrap().status,
            homeboy_core::api_jobs::JobStatus::Cancelled
        );
        assert!(!marker.exists());
        step_job::register_step_runner_eligibility(Arc::new(|_| Ok(())));
    });
}

struct Materializer {
    subject: String,
    calls: Arc<AtomicUsize>,
}

impl ExecutionStepTransport for Materializer {
    fn admission(&self, _: Vec<String>, runner: Option<String>) -> homeboy_core::Result<i32> {
        let store = test_lifecycle_store();
        let child = format!("{}-attempt-1", self.subject);
        agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
            &store,
            &self.subject,
            &child,
        )?;
        if let Some(runner) = runner {
            use std::io::Write;
            assert_eq!(runner, "boundary-runner");
            // The counted runner adapter accepts the exact reservation key.
            // Persist its count across the real supervising subprocess.
            let mut accepted = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(store.data_root().join("runner-acceptances"))
                .unwrap();
            writeln!(accepted, "{child}").unwrap();
        }
        let result = run_loaded_plan(
            test_plan(),
            Some(&child),
            Arc::new(CountingExecutor {
                calls: self.calls.clone(),
            }),
        )?;
        agent_task_lifecycle::record_cook_attempt_in_store(&store, &self.subject, 1, &child)?;
        Ok(result.exit_code)
    }
}

fn admit_execution_intent(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    intent: &ExecutionStepIntent,
) {
    register_execution_step_hooks();
    let harness = step_harness(
        intent,
        &store.data_root().join("boundary-jobs.sqlite"),
        "materializer",
    );
    let receipt =
        schedule_execution_intent_with(&serde_json::to_value(intent).unwrap(), |request| {
            Ok(harness.admit_keyed(request)?.id.to_string())
        })
        .unwrap();
    store
        .open_observation_initialized()
        .unwrap()
        .acknowledge_work_intent(&intent.intent_id, &receipt.into_json())
        .unwrap();
}

fn execute_and_assert_one_initial_attempt(subject: &str) {
    let store = test_lifecycle_store();
    let intent = current_intent(&store, subject);
    admit_execution_intent(&store, &intent);
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = Materializer {
        subject: subject.into(),
        calls: calls.clone(),
    };
    for _ in 0..2 {
        assert_eq!(
            execute_counted(&intent.intent_id, &calls, &transport).unwrap(),
            0
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let child = format!("{subject}-attempt-1");
    assert_eq!(store.read_cook_index(subject).unwrap().latest_run_id, child);
    assert_eq!(
        store.read_record(&child).unwrap().state(),
        RunExecutionState::Succeeded
    );
    assert!(!store
        .record_exists(&format!("{subject}-attempt-2"))
        .unwrap());
}

#[test]
fn execution_step_publication_crash_entry() {
    let Ok(boundary) = std::env::var("S8_PUBLICATION_BOUNDARY") else {
        return;
    };
    let store = test_lifecycle_store();
    let subject = "publication-boundary";
    let root = store.data_root().join("agent-task-cook-admissions");
    let staging = root.join("staging");
    let published = root.join("published");
    let mut binding = admission_binding(&staging, subject, None);
    binding["admission_inputs"]["input_manifest"]["path"] =
        serde_json::json!(published.join("manifest.json"));
    binding["input_publication"] = serde_json::json!({"state": "staged", "staging_root": staging, "published_root": published});
    std::fs::File::open(staging.join("manifest.json"))
        .unwrap()
        .sync_all()
        .unwrap();
    std::fs::File::open(&staging).unwrap().sync_all().unwrap();
    agent_task_lifecycle::prepare_unmaterialized_cook_admission(subject, binding, "queued", "test")
        .unwrap();
    if boundary == "rename" {
        std::fs::rename(&staging, &published).unwrap();
    }
    std::fs::write(std::env::var_os("S8_BOUNDARY_MARKER").unwrap(), "committed").unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn execution_step_staging_committed_and_rename_before_binding_recover_same_initial_attempt() {
    for boundary in ["staging", "rename"] {
        with_isolated_home(|home| {
            let marker = home.path().join("boundary");
            kill_test_child_at_marker(
                "agent_task_service::tests::boundary_tests::execution_step_publication_crash_entry",
                &[
                    ("S8_PUBLICATION_BOUNDARY", boundary.as_ref()),
                    ("S8_BOUNDARY_MARKER", marker.as_os_str()),
                ],
                &marker,
            );
            let store = test_lifecycle_store();
            let subject = "publication-boundary";
            assert_eq!(
                serde_json::to_value(
                    store
                        .read_record(subject)
                        .unwrap()
                        .unmaterialized_admission()
                )
                .unwrap()["state"],
                "preparing_inputs"
            );
            execute_and_assert_one_initial_attempt(subject);
            let record = store.read_record(subject).unwrap();
            assert_eq!(
                serde_json::to_value(record.unmaterialized_admission()).unwrap()["binding"]
                    ["input_publication"]["state"],
                "published"
            );
            assert!(!store
                .data_root()
                .join("agent-task-cook-admissions/staging")
                .exists());
        });
    }
}

#[test]
fn execution_step_concurrent_drain_reuses_one_submission_and_executes_once() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        let subject = "concurrent-drain";
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            subject,
            admission_binding(&home.path().join("inputs"), subject, None),
            "queued",
            "test",
        )
        .unwrap();
        register_execution_step_hooks();
        let intent = current_intent(&store, subject);
        let path = store.data_root().join("boundary-jobs.sqlite");
        let harness = step_harness(&intent, &path, "drain");
        let barrier = Barrier::new(2);
        let receipts = std::thread::scope(|scope| {
            let drain = || {
                homeboy_core::daemon::orchestration::drain_work_intents_with(|work| {
                    barrier.wait();
                    schedule_execution_intent_with(&work.payload, |submission| {
                        Ok(harness.admit_keyed(submission)?.id.to_string())
                    })
                })
                .unwrap()
            };
            let first = scope.spawn(drain);
            let second = scope.spawn(drain);
            (first.join().unwrap(), second.join().unwrap())
        });
        assert_eq!(receipts.0, receipts.1);
        assert_eq!(harness.store().list().len(), 2);
        let restarted = harness.reopen(&path, "drain-restart").unwrap();
        assert_eq!(
            schedule_execution_intent_with(&serde_json::to_value(&intent).unwrap(), |submission| {
                Ok(restarted.admit_keyed(submission)?.id.to_string())
            })
            .unwrap()
            .into_json(),
            receipts.0["scheduled"][0]
        );
        execute_and_assert_one_initial_attempt(subject);
    });
}

#[test]
fn execution_step_concurrent_rearm_placement_and_cancel_fence_all_old_children() {
    for cancel in [false, true] {
        with_isolated_home(|home| {
            let store = test_lifecycle_store();
            let subject = "race-admission";
            agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
                &store,
                subject,
                admission_binding(&home.path().join("inputs"), subject, None),
                "queued",
                "test",
            )
            .unwrap();
            let original = current_intent(&store, subject);
            admit_execution_intent(&store, &original);
            let reserved_child = format!("{subject}-attempt-1");
            agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
                &store,
                subject,
                &reserved_child,
            )
            .unwrap();
            let barrier = Barrier::new(if cancel { 3 } else { 2 });
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    agent_task_lifecycle::rearm_unmaterialized_cook_admission(subject).unwrap();
                });
                scope.spawn(|| {
                    barrier.wait();
                    let _ = agent_task_lifecycle::update_unmaterialized_cook_placement_in_store(
                        &store, subject, "local", "test",
                    );
                });
                if cancel {
                    scope.spawn(|| {
                        barrier.wait();
                        agent_task_lifecycle::cancel_run_in_store(
                            &store,
                            subject,
                            Some("race cancellation"),
                        )
                        .unwrap();
                    });
                }
            });
            let calls = Arc::new(AtomicUsize::new(0));
            let transport = Materializer {
                subject: subject.into(),
                calls: calls.clone(),
            };
            execute_counted(&original.intent_id, &calls, &transport).unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            if cancel {
                let current = current_intent(&store, subject);
                execute_counted(&current.intent_id, &calls, &transport).unwrap();
                assert_eq!(calls.load(Ordering::SeqCst), 0);
                assert_eq!(
                    store.read_record(subject).unwrap().state(),
                    RunExecutionState::Cancelled
                );
                assert!(store.read_cook_index(subject).is_err());
                assert_eq!(
                    store
                        .read_record(subject)
                        .unwrap()
                        .detached_handoff()
                        .unwrap()
                        .materializing_attempt_run_id
                        .as_deref(),
                    Some(reserved_child.as_str())
                );
            } else {
                execute_and_assert_one_initial_attempt(subject);
            }
        });
    }
}

#[test]
fn execution_step_rearm_cancels_superseded_waiting_job_and_lost_cleanup_ack_is_idempotent() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        let subject = "superseded-wait";
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            subject,
            admission_binding(&home.path().join("inputs"), subject, None),
            "queued",
            "test",
        )
        .unwrap();
        register_execution_step_hooks();
        let initial = current_intent(&store, subject);
        let harness = step_harness(
            &initial,
            &home.path().join("cleanup-jobs.sqlite"),
            "cleanup",
        );
        let old_job = harness
            .admit_keyed(initial.step.submission().unwrap())
            .unwrap();
        agent_task_lifecycle::rearm_unmaterialized_cook_admission(subject).unwrap();
        let replacement = current_intent(&store, subject);
        let payload = serde_json::to_value(&replacement).unwrap();
        let schedule = |lose_ack| {
            super::super::execution_step::schedule_execution_intent_with_cleanup(
                &payload,
                |request| Ok(harness.admit_keyed(request)?.id.to_string()),
                |id| {
                    assert_eq!(id, old_job.id.to_string());
                    harness.cancel_keyed(old_job.id, "superseded")?;
                    if lose_ack {
                        Err(homeboy_core::Error::internal_unexpected(
                            "lost cancellation ACK",
                        ))
                    } else {
                        Ok(())
                    }
                },
            )
        };
        assert!(schedule(true).is_err());
        let receipt = schedule(false).unwrap();
        assert_eq!(schedule(false).unwrap(), receipt);
        assert_eq!(harness.store().list().len(), 3);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !harness
            .store()
            .get(old_job.id)
            .unwrap()
            .status
            .is_terminal()
        {
            assert!(
                Instant::now() < deadline,
                "superseded waiting job did not cancel"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            harness.store().get(old_job.id).unwrap().status,
            homeboy_core::api_jobs::JobStatus::Cancelled
        );
        execute_and_assert_one_initial_attempt(subject);
    });
}

#[test]
fn execution_step_gated_crash_child_entry() {
    let Ok(id) = std::env::var("S8_GATED_INTENT") else {
        return;
    };
    if !step_job::await_step_child_start().unwrap() {
        return;
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let store = test_lifecycle_store();
    let intent = load_execution_intent(&store, &id).unwrap();
    let materializer = Materializer {
        subject: intent.subject_id,
        calls: calls.clone(),
    };
    if matches!(intent.mode, ExecutionStepMode::Admission { .. }) {
        execute_counted(&id, &calls, &materializer).unwrap();
    } else {
        execute_counted(&id, &calls, &QueuedRunTransport).unwrap();
    }
    if calls.load(Ordering::SeqCst) > 0 {
        std::fs::write(std::env::var_os("S8_BOUNDARY_MARKER").unwrap(), "provider").unwrap();
    }
}

#[test]
fn execution_step_interrupted_spawn_gates_old_child_then_recovery_executes_once() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        agent_task_lifecycle::submit_plan(&test_plan(), Some("gate-source")).unwrap();
        agent_task_lifecycle::retry_with_force_and_preflight_in_store(
            &store,
            "gate-source",
            Some("gate-retry"),
            false,
            &|_| Ok(()),
        )
        .unwrap();
        let intent = current_intent(&store, "gate-retry");
        register_execution_step_hooks();
        let path = home.path().join("gate-jobs.sqlite");
        let harness = ControllerJobHarness::durable(
            Arc::new(StepJobDriver),
            serde_json::to_value(&intent.step).unwrap(),
            &path,
            "gate-original",
        )
        .unwrap();
        harness
            .handle()
            .checkpoint(serde_json::json!({"schema": "homeboy/step-job-checkpoint/v1", "request": intent.step, "phase": "spawning"}))
            .unwrap();
        let marker = home.path().join("provider");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "agent_task_service::tests::boundary_tests::execution_step_gated_crash_child_entry",
                "--nocapture",
            ])
            .env(
                step_job::STEP_JOB_ID_ENV,
                harness.job().unwrap().id.to_string(),
            )
            .env(step_job::STEP_JOB_STORE_ENV, &path)
            .env("S8_GATED_INTENT", &intent.intent_id)
            .env("S8_BOUNDARY_MARKER", &marker)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(250));
        assert!(child.try_wait().unwrap().is_none());
        assert!(!marker.exists());
        let restarted = harness.reopen(&path, "gate-restarted").unwrap();
        restarted.recover_after_restart();
        restarted.wait_until_terminal().unwrap();
        assert!(child.wait().unwrap().success());
        assert!(!marker.exists());
        restarted.store().deliver_pending_step_terminals().unwrap();
        let recovered = current_intent(&store, "gate-retry");
        assert_eq!(recovered.subject_id, intent.subject_id);
        assert_eq!(recovered.recovery_attempt, 1);
        let calls = Arc::new(AtomicUsize::new(0));
        for id in [
            &intent.intent_id,
            &recovered.intent_id,
            &recovered.intent_id,
        ] {
            execute_counted(id, &calls, &QueuedRunTransport).unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.read_record("gate-retry").unwrap().state(),
            RunExecutionState::Succeeded
        );
    });
}

#[test]
fn execution_step_runner_ineligible_then_eligible_across_daemon_restart_executes_once() {
    with_isolated_home(|home| {
        let store = test_lifecycle_store();
        let subject = "runner-restart";
        let mut binding = admission_binding(&home.path().join("inputs"), subject, None);
        binding["placement"] =
            serde_json::json!({"requested": "lab", "runner_ref": "boundary-runner"});
        binding["admission_inputs"]["argv"]
            .as_array_mut()
            .unwrap()
            .splice(
                1..1,
                [
                    serde_json::json!("--runner"),
                    serde_json::json!("boundary-runner"),
                ],
            );
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store, subject, binding, "queued", "test",
        )
        .unwrap();
        let intent = current_intent(&store, subject);
        assert_eq!(intent.runner.as_deref(), Some("boundary-runner"));
        assert_eq!(intent.step.wait.runner_eligible, intent.runner);
        let eligible = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = eligible.clone();
        step_job::register_step_runner_eligibility(Arc::new(move |runner| {
            assert_eq!(runner, "boundary-runner");
            if observed.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err("boundary runner is not eligible yet".into())
            }
        }));
        let marker = home.path().join("accepted-provider");
        let mut request = intent.step.clone();
        // The test-binary parsing adapter invokes the same agents entry and real
        // start gate, without requiring an installed CLI in a unit fixture.
        request.args = vec![
            "--exact".into(),
            "agent_task_service::tests::boundary_tests::execution_step_gated_crash_child_entry"
                .into(),
            "--nocapture".into(),
        ];
        request
            .env
            .public_env
            .insert("S8_GATED_INTENT".into(), intent.intent_id.clone());
        request
            .env
            .public_env
            .insert("S8_BOUNDARY_MARKER".into(), marker.display().to_string());
        request.wait.not_before = None;
        request.wait.runner_eligible = Some("boundary-runner".into());
        register_execution_step_hooks();
        let path = home.path().join("runner-jobs.sqlite");
        let harness = ControllerJobHarness::durable(
            Arc::new(StepJobDriver),
            serde_json::to_value(&request).unwrap(),
            &path,
            "runner-original",
        )
        .unwrap();
        harness.handle().checkpoint(serde_json::json!({"schema": "homeboy/step-job-checkpoint/v1", "request": request, "phase": "waiting"})).unwrap();
        let restarted = harness.reopen(&path, "runner-restarted").unwrap();
        restarted.recover_after_restart();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!marker.exists());
        assert!(!store.data_root().join("runner-acceptances").exists());
        assert!(
            store.read_cook_index(subject).is_err(),
            "no destination work before eligibility"
        );
        assert_eq!(current_intent(&store, subject).intent_id, intent.intent_id);
        assert_eq!(
            serde_json::to_value(store.read_record(subject).unwrap().execution_scheduling())
                .unwrap()["recovery_failures"],
            0
        );
        eligible.store(true, Ordering::SeqCst);
        // This fixture materializes a controller executable as well as running
        // the gated child. Allow bounded filesystem latency under the full
        // workspace suites; the ineligible assertions above are independent of
        // this completion deadline.
        let deadline = Instant::now() + Duration::from_secs(60);
        while !restarted.job().unwrap().status.is_terminal() {
            assert!(
                Instant::now() < deadline,
                "eligible exact child did not finish"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            restarted.wait_until_terminal().unwrap().status,
            homeboy_core::api_jobs::JobStatus::Succeeded
        );
        assert!(marker.exists());
        let child = format!("{subject}-attempt-1");
        assert_eq!(
            std::fs::read_to_string(store.data_root().join("runner-acceptances"))
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            vec![child.as_str()]
        );
        assert_eq!(store.read_cook_index(subject).unwrap().latest_run_id, child);
        assert_eq!(
            store.read_record(&child).unwrap().state(),
            RunExecutionState::Succeeded
        );
        assert_eq!(
            store
                .read_record(&child)
                .unwrap()
                .provider_executions_consumed(),
            1
        );
        let calls = Arc::new(AtomicUsize::new(0));
        execute_counted(
            &intent.intent_id,
            &calls,
            &Materializer {
                subject: subject.into(),
                calls: calls.clone(),
            },
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        step_job::register_step_runner_eligibility(Arc::new(|_| Ok(())));
    });
}
