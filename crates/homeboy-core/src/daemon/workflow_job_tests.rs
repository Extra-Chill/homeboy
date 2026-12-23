//! The `workflow` driver against a real durable job store and real `step`
//! children: gates, iteration, approval, cancellation cascade, and recovery
//! after a crash between a committed decision and its step start.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;
use crate::api_jobs::JobStore;
use crate::test_support::{with_isolated_home, EnvVarGuard};

#[path = "workflow_notify_queue_tests.rs"]
mod notification_queue_tests;
#[path = "workflow_notify_tests.rs"]
mod notification_tests;
#[cfg(target_os = "linux")]
#[path = "scope_adoption_tests.rs"]
mod scope_adoption_tests;

#[test]
fn workflow_job_stall_watchdog_reports_and_only_settles_proven_runs() {
    for (resolved, age, expected_action) in [
        (
            WorkflowRunOutcome::Settled {
                outcome: "failed".into(),
                reason: Some("budget_exhausted".into()),
                blocker_code: None,
                recovery: None,
            },
            1_801_000,
            Some("settled as failed"),
        ),
        (
            WorkflowRunOutcome::Pending,
            1_801_000,
            Some("reported only"),
        ),
        (
            WorkflowRunOutcome::Unknown,
            1_801_000,
            Some("reported only"),
        ),
        (WorkflowRunOutcome::Pending, 1_000, None),
    ] {
        with_isolated_home(|home| {
            let mut manifest: homeboy_extension_contract::ExtensionManifest = serde_json::from_value(json!({
                "name": "Offline transport", "version": "1.0.0",
                "notification_transports": [{
                    "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                    "id": "offline.test", "command": ["false"]
                }]
            })).unwrap();
            manifest.id = "offline-test".into();
            crate::config::save(&manifest).unwrap();
            let store = JobStore::open_without_reconciliation(
                &home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
            )
            .unwrap();
            let mut request = request(
                json!({
                    "schema": "homeboy/workflow/v1", "id": "watchdog",
                    "steps": [{"id": "cook", "foreach": [1], "cook": {"prompt": "fix {{item}}"}}]
                }),
                home.path(),
            );
            request.notification_route = Some(
                crate::notification_route::NotificationRoute::new("offline.test", "thread")
                    .unwrap(),
            );
            let outcome = resolved.clone();
            register_workflow_run_outcome_resolver(Arc::new(move |_| outcome.clone()));
            register_workflow_run_progress_resolver(Arc::new(|_| None));
            let id = admit(&store, &request);
            let (state, commands) = advance(
                &request.definition,
                &request.initial_state(),
                &Event::Start,
                now_ms(),
            );
            commit_without_start(&request, id, &state, &commands, &store);
            let key = state.steps["cook"].items[0].key.as_ref().unwrap();
            let child = store.controller_job_for_key(key).unwrap();
            store.claim_controller_execution(child.id, false).unwrap();
            let now = now_ms() + age;
            stall_watchdog::observe_stalls(&store, now, Duration::from_secs(1800)).unwrap();
            let pending = crate::notify_outbox::pending_entries();
            assert_eq!(pending.len(), usize::from(expected_action.is_some()));
            if let Some(action) = expected_action {
                assert!(serde_json::to_string(&pending[0]).unwrap().contains(action));
            }
            stall_watchdog::observe_stalls(&store, now, Duration::from_secs(1800)).unwrap();
            assert_eq!(crate::notify_outbox::pending_entries().len(), pending.len());
            if matches!(resolved, WorkflowRunOutcome::Settled { .. }) {
                assert_eq!(store.get(child.id).unwrap().status, JobStatus::Failed);
                // Consume the normal terminal observation through the public
                // workflow driver, not a watchdog-specific checkpoint writer.
                crate::daemon::start_controller_job(id, &store).unwrap();
                wait_terminal(&store, id, 20);
                let view = workflow_status(&store, &request.instance).unwrap();
                assert_eq!(view["steps"]["cook"]["items"][0]["outcome"], "failed");
            } else {
                assert_eq!(store.get(child.id).unwrap().status, JobStatus::Running);
                let view = workflow_status(&store, &request.instance).unwrap();
                assert_eq!(view["steps"]["cook"]["items"][0]["phase"], "running");
            }
        });
    }
}

#[test]
fn workflow_job_stall_watchdog_names_the_recorded_wait() {
    // (step-child progress, Cook run wait, expected kind/status, expected reason)
    for (child_progress, run_wait, kind, reason) in [
        (
            Some(json!({"waiting_for": "lab_capacity", "queue_position": 17, "active_slots": 25})),
            None,
            "\"progress\"",
            "Lab capacity (queue position 17, 25 live) for 31 min",
        ),
        (
            None,
            Some(json!({
                "waiting_for": "gate_readiness_probe",
                "detail": "gate readiness probe (gate toolchains)",
            })),
            "\"needs_attention\"",
            "gate readiness probe (gate toolchains) for 31 min",
        ),
    ] {
        with_isolated_home(|home| {
            let mut manifest: homeboy_extension_contract::ExtensionManifest = serde_json::from_value(json!({
                "name": "Offline transport", "version": "1.0.0",
                "notification_transports": [{
                    "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                    "id": "offline.test", "command": ["false"]
                }]
            })).unwrap();
            manifest.id = "offline-test".into();
            crate::config::save(&manifest).unwrap();
            let store = JobStore::open_without_reconciliation(
                &home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
            )
            .unwrap();
            let mut request = request(
                json!({
                    "schema": "homeboy/workflow/v1", "id": "watchdog",
                    "steps": [{"id": "cook", "foreach": [1], "cook": {"prompt": "fix {{item}}"}}]
                }),
                home.path(),
            );
            request.notification_route = Some(
                crate::notification_route::NotificationRoute::new("offline.test", "thread")
                    .unwrap(),
            );
            register_workflow_run_outcome_resolver(Arc::new(|_| WorkflowRunOutcome::Pending));
            let started = now_ms();
            let wait = run_wait.clone().map(|mut wait| {
                wait["since"] = json!(chrono::DateTime::from_timestamp_millis(started as i64)
                    .unwrap()
                    .to_rfc3339());
                wait
            });
            register_workflow_run_progress_resolver(Arc::new(move |_| {
                wait.clone()
                    .map(|wait| json!({"state": "running", "wait": wait}))
            }));
            let id = admit(&store, &request);
            let (state, commands) = advance(
                &request.definition,
                &request.initial_state(),
                &Event::Start,
                started,
            );
            commit_without_start(&request, id, &state, &commands, &store);
            let key = state.steps["cook"].items[0].key.as_ref().unwrap();
            let child = store.controller_job_for_key(key).unwrap();
            store.claim_controller_execution(child.id, false).unwrap();
            if let Some(progress) = &child_progress {
                store
                    .append_event(
                        child.id,
                        JobEventKind::Progress,
                        None,
                        Some(progress.clone()),
                    )
                    .unwrap();
            }
            let now = now_ms() + 31 * 60_000;
            stall_watchdog::observe_stalls(&store, now, Duration::from_secs(1800)).unwrap();
            let pending = crate::notify_outbox::pending_entries();
            assert_eq!(pending.len(), 1);
            let entry = serde_json::to_string(&pending[0]).unwrap();
            assert!(entry.contains(kind), "{entry}");
            assert!(entry.contains(reason), "{entry}");
            assert_eq!(
                entry.contains("\"stalled\""),
                kind.contains("needs_attention"),
                "{entry}"
            );
            stall_watchdog::observe_stalls(&store, now, Duration::from_secs(1800)).unwrap();
            assert_eq!(crate::notify_outbox::pending_entries().len(), 1);
        });
    }
}

#[test]
fn workflow_job_errors_preserve_redacted_io_and_lock_diagnostics() {
    use crate::daemon::step_job::StepJobDriver;

    let mut io = Error::internal_io(
        "Permission denied; token=private-value",
        Some("create /state/workflows/output.json".into()),
    );
    io.details["env"] = json!({"SECRET": "must-not-be-published"});
    let busy = Error::observation_store_busy("/state/observation.db", "begin commit", 10_000);
    for driver in [
        &WorkflowJobDriver as &dyn ControllerJobDriver,
        &StepJobDriver,
    ] {
        let public = driver.public_error(&io);
        let diagnostic = &public.data["diagnostic"];
        assert_eq!(diagnostic["context"], "create /state/workflows/output.json");
        assert!(diagnostic["error"]
            .as_str()
            .unwrap()
            .contains("Permission denied"));
        assert!(!public.data.to_string().contains("private-value"));
        assert!(!public.data.to_string().contains("must-not-be-published"));
        let public = driver.public_error(&busy);
        assert_eq!(public.data["diagnostic"]["path"], "/state/observation.db");
        assert_eq!(public.data["diagnostic"]["operation"], "begin commit");
        assert_eq!(public.data["diagnostic"]["timeout_ms"], 10_000);
    }
}

fn request(definition: Value, cwd: &Path) -> WorkflowJobRequest {
    register_workflow_step_terminal_consumer(crate::daemon::step_job::STEP_RECEIPT_CONSUMER);
    let definition = WorkflowDefinition::from_value(definition).unwrap();
    definition.validate(&|_| true).unwrap();
    let inputs = definition.resolve_inputs(&BTreeMap::new()).unwrap();
    let mut env = EnvMaterializationPlan::default();
    env.public_env
        .insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    WorkflowJobRequest {
        schema: WORKFLOW_JOB_REQUEST_SCHEMA.to_string(),
        instance: definition.instance_id(&inputs, None),
        instance_name: None,
        resumed_from: None,
        definition_source: None,
        definition_digest: definition.digest(),
        definition,
        upgraded: None,
        inputs,
        homeboy_program: "/bin/sh".to_string(),
        cwd: cwd.display().to_string(),
        parent: None,
        notification_route: None,
        env,
        homeboy_env: EnvMaterializationPlan::default(),
        programs: BTreeMap::from([("sh".to_string(), "/bin/sh".to_string())]),
    }
}

fn admit(store: &JobStore, request: &WorkflowJobRequest) -> Uuid {
    match admit_with_outcome(store, request).0 {
        crate::api_jobs::ControllerJobSubmissionOutcome::Submitted(id) => id,
        crate::api_jobs::ControllerJobSubmissionOutcome::Existing(job) => job.id,
    }
}

/// Admit the request and report the durable admission outcome, so a test can
/// tell a created instance from an existing one.
fn admit_with_outcome(
    store: &JobStore,
    request: &WorkflowJobRequest,
) -> (crate::api_jobs::ControllerJobSubmissionOutcome, String) {
    register_workflow_job_driver();
    let envelope: crate::daemon::ControllerJobRequest =
        serde_json::from_value(request.submission().unwrap()).unwrap();
    let key = envelope.idempotency_key.clone();
    let state = crate::daemon::controller_job_state(&envelope).unwrap();
    let outcome = store
        .admit_controller_job(
            "controller.workflow".to_string(),
            envelope.idempotency_key,
            state,
        )
        .unwrap();
    (outcome, key)
}

fn wait_terminal(store: &JobStore, job_id: Uuid, seconds: u64) -> crate::api_jobs::Job {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        let job = store.get(job_id).unwrap();
        if job.status.is_terminal() {
            return job;
        }
        assert!(
            Instant::now() < deadline,
            "job did not finish: {:?}",
            workflow_status(store, &instance_of(store, job_id))
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn instance_of(store: &JobStore, job_id: Uuid) -> String {
    let state = store.controller_job_state(job_id).unwrap();
    state.request["instance"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn sh(script: &str) -> Value {
    json!({ "program": "sh", "args": ["-c", script] })
}

#[test]
fn resume_digest_uses_resolved_inputs_and_requires_success() {
    let old = request(
        json!({
            "schema": "homeboy/workflow/v1", "id": "resume-inputs",
            "inputs": {"value": {"default": "one"}, "unused": {"default": "x"}},
            "steps": [
                {"id": "a", "exec": sh("echo {{inputs.value}}")},
                {"id": "b", "needs": ["a"], "exec": sh("echo b")},
                {"id": "c", "exec": sh("echo c")}
            ]
        }),
        Path::new("/tmp"),
    );
    let mut source = old.initial_state();
    for id in ["a", "b"] {
        source.steps.get_mut(id).unwrap().phase = StepPhase::Done;
        source.steps.get_mut(id).unwrap().outcome = Some("succeeded".into());
    }
    source.steps.get_mut("c").unwrap().phase = StepPhase::Done;
    source.steps.get_mut("c").unwrap().outcome = Some("skipped".into());
    for (input, expected) in [("unused", true), ("value", false)] {
        let mut new = old.clone();
        new.inputs.insert(input.into(), json!("changed"));
        let mut target = new.initial_state();
        reuse_steps(&new, &old, &source, &mut target).unwrap();
        assert_eq!(target.steps["a"].reused, expected);
        assert_eq!(target.steps["b"].reused, expected);
        assert!(!target.steps["c"].reused);
    }
    // Equivalent templated definitions compare after substitution.
    let mut literal = old.clone();
    literal.definition.steps[0].exec.as_mut().unwrap().args[1] = "echo one".into();
    let mut target = literal.initial_state();
    reuse_steps(&literal, &old, &source, &mut target).unwrap();
    assert!(target.steps["a"].reused);
}

#[test]
fn resume_reuses_only_unchanged_succeeded_dependency_chains() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-resume-test".to_string());
        let definition = json!({
            "schema": "homeboy/workflow/v1", "id": "resume-chain",
            "steps": [
                {"id": "a", "exec": sh("touch a; printf '{\"value\":42}' > \"$HOMEBOY_STEP_OUTPUT\"")},
                {"id": "b", "needs": ["a"], "exec": sh("touch b")},
                {"id": "c", "needs": ["b"], "exec": sh("exit 7")}
            ]
        });
        let original = request(definition.clone(), home.path());
        let job = admit(&store, &original);
        crate::daemon::start_controller_job(job, &store).unwrap();
        assert_eq!(wait_terminal(&store, job, 30).status, JobStatus::Failed);
        std::fs::remove_file(home.path().join("a")).unwrap();
        std::fs::remove_file(home.path().join("b")).unwrap();

        for change_b in [false, true] {
            let mut fixed = definition.clone();
            fixed["steps"][2]["exec"] = sh("touch c");
            if change_b {
                fixed["steps"][1]["exec"] = sh("touch b; echo changed");
            }
            let mut resumed = request(fixed, home.path());
            resumed.resumed_from = Some(original.instance.clone());
            resumed.instance = resumed.definition.instance_id_with_resume(
                &resumed.inputs,
                None,
                resumed.resumed_from.as_deref(),
            );
            assert_ne!(
                resumed.instance,
                resumed.definition.instance_id(&resumed.inputs, None)
            );
            let job = admit(&store, &resumed);
            crate::daemon::start_controller_job(job, &store).unwrap();
            assert_eq!(wait_terminal(&store, job, 30).status, JobStatus::Succeeded);
            let view = workflow_status(&store, &resumed.instance).unwrap();
            assert_eq!(view["resumed_from"], original.instance);
            assert_eq!(view["steps"]["a"]["reused"], true);
            assert_eq!(view["steps"]["b"]["reused"], !change_b);
            assert_eq!(view["steps"]["c"]["launched"], true);
            assert!(!home.path().join("a").exists());
            assert_eq!(home.path().join("b").exists(), change_b);
            assert!(home.path().join("c").exists());
            let controller = store.controller_job_state(job).unwrap();
            let state: InstanceState =
                serde_json::from_value(controller.checkpoint.unwrap()).unwrap();
            assert_eq!(state.steps["a"].output, Some(json!({"value": 42})));
            assert_eq!(state.step_runs, if change_b { 2 } else { 1 });
            std::fs::remove_file(home.path().join("c")).unwrap();
        }
    });
}

#[test]
fn resume_from_a_next_pass_instance_keeps_its_iteration_and_previous() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-resume-pass-test".into());
        let definition = json!({
            "schema": "homeboy/workflow/v1", "id": "resume-pass",
            "inputs": {"slug": {"default": "default"}},
            "next_pass": {"max_iterations": 3},
            "steps": [
                {"id": "import", "exec": sh("touch import-{{inputs.iteration}}")},
                {"id": "evaluate", "needs": ["import"], "exec": sh("touch evaluate")},
                {"id": "finish", "needs": ["evaluate"], "exec": sh("exit 7")}
            ]
        });
        let mut original = request(definition.clone(), home.path());
        let previous =
            json!({"outputs": {"evaluate": {"verdict": "retry"}}, "unchanged_passes": 1});
        original.inputs.insert("iteration".into(), json!(3));
        original.inputs.insert("previous".into(), previous.clone());
        original.inputs.insert("slug".into(), json!("chain-20"));
        original.instance = original.definition.instance_id(&original.inputs, None);
        let job = admit(&store, &original);
        crate::daemon::start_controller_job(job, &store).unwrap();
        assert_eq!(wait_terminal(&store, job, 30).status, JobStatus::Failed);
        std::fs::remove_file(home.path().join("import-3")).unwrap();
        std::fs::remove_file(home.path().join("evaluate")).unwrap();

        let mut fixed = definition;
        fixed["steps"][2]["exec"] = sh("touch finish");
        let mut resumed = request(fixed, home.path());
        assert_eq!(resumed.inputs["iteration"], 1);
        resumed.inputs = resumed
            .definition
            .resolve_resumed_inputs(&BTreeMap::new(), &original.inputs)
            .unwrap();
        resumed.resumed_from = Some(original.instance.clone());
        resumed.instance = resumed.definition.instance_id_with_resume(
            &resumed.inputs,
            None,
            resumed.resumed_from.as_deref(),
        );
        let job = admit(&store, &resumed);
        crate::daemon::start_controller_job(job, &store).unwrap();
        assert_eq!(wait_terminal(&store, job, 30).status, JobStatus::Succeeded);
        let view = workflow_status(&store, &resumed.instance).unwrap();
        assert_eq!(view["inputs"]["iteration"], 3);
        assert_eq!(view["inputs"]["previous"], previous);
        assert_eq!(view["inputs"]["slug"], "chain-20");
        assert_eq!(view["steps"]["import"]["reused"], true);
        assert_eq!(view["steps"]["evaluate"]["reused"], true);
        assert!(!home.path().join("import-3").exists());
        assert!(!home.path().join("evaluate").exists());
        assert!(home.path().join("finish").exists());
    });
}

#[test]
fn workflow_history_survives_unrelated_terminal_byte_budget_churn() {
    with_isolated_home(|home| {
        let path = home.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let store = JobStore::open_without_reconciliation_with_retention_and_terminal_byte_limit(
            &path, 1000, 1000, 1_048_576,
        )
        .unwrap()
        .with_daemon_lease("workflow-retention-test".to_string());
        let original = request(
            json!({
                "schema": "homeboy/workflow/v1", "id": "retained",
                "steps": [{"id": "a", "exec": sh("echo done")}]
            }),
            home.path(),
        );
        let job = admit(&store, &original);
        crate::daemon::start_controller_job(job, &store).unwrap();
        assert_eq!(wait_terminal(&store, job, 30).status, JobStatus::Succeeded);

        // Each unrelated result exceeds the default 1 MiB budget. Multiple
        // completions must evict old jobs, never the workflow checkpoint.
        let mut first = None;
        for _ in 0..3 {
            let unrelated = store.create("unrelated");
            first.get_or_insert(unrelated.id);
            store.start(unrelated.id).unwrap();
            store
                .complete(
                    unrelated.id,
                    Some(json!({"payload": "x".repeat(1_100_000)})),
                )
                .unwrap();
        }
        store.compact_retained_history().unwrap();
        assert!(store.get(first.unwrap()).is_err());
        drop(store);
        let store = JobStore::open_without_reconciliation(&path)
            .unwrap()
            .with_daemon_lease("workflow-retention-test".to_string());
        assert_eq!(
            workflow_status(&store, &original.instance).unwrap()["status"],
            "succeeded"
        );

        let mut resumed = original.clone();
        resumed.resumed_from = Some(original.instance.clone());
        resumed.instance = resumed.definition.instance_id_with_resume(
            &resumed.inputs,
            None,
            resumed.resumed_from.as_deref(),
        );
        let job = admit(&store, &resumed);
        crate::daemon::start_controller_job(job, &store).unwrap();
        assert_eq!(wait_terminal(&store, job, 30).status, JobStatus::Succeeded);
        assert_eq!(
            workflow_status(&store, &resumed.instance).unwrap()["steps"]["a"]["reused"],
            true
        );
    });
}

/// `/workflows` reads only each instance's summary fields from retained
/// history; a finished instance read back from SQLite lists the same row its
/// full status view reports.
#[test]
fn a_retained_instance_lists_its_status_view_summary() {
    with_isolated_home(|home| {
        let path = home.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let store = JobStore::open_without_reconciliation(&path)
            .unwrap()
            .with_daemon_lease("workflow-list-test".to_string());
        let original = request(
            json!({
                "schema": "homeboy/workflow/v1", "id": "listed",
                "steps": [{"id": "a", "exec": sh("echo done")}]
            }),
            home.path(),
        );
        let job = admit(&store, &original);
        crate::daemon::start_controller_job(job, &store).unwrap();
        wait_terminal(&store, job, 30);
        drop(store);
        let store = JobStore::open_without_reconciliation(&path).unwrap();
        let view = workflow_status(&store, &original.instance).unwrap();
        let list = workflow_list(&store);
        let rows = list["entities"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{list}");
        for field in [
            "instance",
            "workflow",
            "status",
            "iteration",
            "step_runs",
            "parent",
        ] {
            assert_eq!(rows[0][field], view[field], "{field}: {list}");
        }
        assert_eq!(rows[0]["status"], "succeeded");
    });
}

#[test]
fn workflow_expiry_reports_when_and_persists_a_small_marker() {
    with_isolated_home(|home| {
        let path = home.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let store = JobStore::open_without_reconciliation(&path)
            .unwrap()
            .with_daemon_lease("workflow-expiry-test".to_string());
        let original = request(
            json!({
                "schema": "homeboy/workflow/v1", "id": "expires",
                "steps": [{"id": "a", "exec": sh("echo done")}]
            }),
            home.path(),
        );
        let job = admit(&store, &original);
        crate::daemon::start_controller_job(job, &store).unwrap();
        let terminal = wait_terminal(&store, job, 30);
        assert!(workflow_status(&store, &original.instance).is_ok());
        let mut config = crate::defaults::load_config();
        config.retention.workflow_instance_days = 0;
        crate::defaults::save_config(&config).unwrap();
        // A read enforces the deadline even without a compaction write.
        let error = workflow_status(&store, &original.instance)
            .unwrap_err()
            .to_string();
        assert!(error.contains("expired at"), "{error}");
        assert!(
            error.contains(&terminal.finished_at_ms.unwrap().to_string()),
            "{error}"
        );
        store.compact_retained_history().unwrap();
        drop(store);
        let store = JobStore::open_without_reconciliation(&path).unwrap();
        let marker = store.controller_job_state(job).unwrap();
        assert_eq!(
            marker.request,
            json!({"expired_at_ms": terminal.finished_at_ms.unwrap()})
        );
        assert!(marker.checkpoint.is_none());
        assert!(store.events(job).unwrap().is_empty());
        assert!(workflow_status(&store, &original.instance)
            .unwrap_err()
            .to_string()
            .contains("expired at"));
    });
}

#[test]
fn failed_step_cause_reaches_the_workflow_status() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-failure-test".to_string());
        let request = request(
            json!({
                "schema": "homeboy/workflow/v1",
                "id": "failure-cause",
                "steps": [{"id": "prepare", "exec": sh("echo repository-does-not-exist >&2; exit 7")}]
            }),
            home.path(),
        );
        let job_id = admit(&store, &request);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        assert_eq!(wait_terminal(&store, job_id, 30).status, JobStatus::Failed);

        let initial = InstanceState::new(
            &request.definition,
            &request.instance,
            request.inputs.clone(),
        );
        let (running, _) = advance(&request.definition, &initial, &Event::Start, 0);
        let key = running.steps["prepare"].key.as_deref().unwrap();
        let result = step_result(&request, &running, key, &store).unwrap();
        let error = result.error.clone().expect("failed child has an error");
        assert!(error.contains("repository-does-not-exist"), "{error}");
        let reason = format!("step `prepare` did not succeed: {error}");
        let (finished, _) = advance(
            &request.definition,
            &running,
            &Event::StepFinished(result),
            1,
        );
        assert_eq!(
            finished.steps["prepare"].error.as_deref(),
            Some(error.as_str())
        );
        assert_eq!(finished.reason.as_deref(), Some(reason.as_str()));
        let status = workflow_status(&store, &request.instance).unwrap();
        assert_eq!(status["steps"]["prepare"]["error"], error);
        assert_eq!(status["reason"], reason);
    });
}

#[test]
fn repeated_stderr_failure_stops_workflow_retries() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-repeat-test".to_string());
        let request = request(
            json!({
                "schema": "homeboy/workflow/v1",
                "id": "repeated-failure",
                "steps": [{"id": "check", "retry": {"max": 2}, "exec": sh(
                    "echo 'Error: this is stdout'; \
                     awk 'BEGIN {for (i = 0; i < 2000; i++) print \"[triage] predicate failed on candidate\"}' >&2; \
                     echo \"Error: spawn E2BIG in /tmp/$$.js\" >&2; exit 7"
                )}]
            }),
            home.path(),
        );
        let job_id = admit(&store, &request);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        assert_eq!(wait_terminal(&store, job_id, 30).status, JobStatus::Failed);

        let status = workflow_status(&store, &request.instance).unwrap();
        let step = &status["steps"]["check"];
        assert_eq!(step["attempt"], 2);
        assert_eq!(step["retry_stopped"], "repeated_failure");
        assert_eq!(
            step["failure_fingerprint"],
            json!({
                "exit_code": 7,
                "error_line": "Error: spawn E2BIG in"
            })
        );
    });
}

/// A step whose output is over the limit fails the workflow with the byte
/// count instead of succeeding with an output downstream steps read as empty.
#[test]
fn an_output_over_the_limit_fails_its_step() {
    with_isolated_home(|home| {
        let runs = home.path().join("runs.log");
        let definition = json!({
            "schema": "homeboy/workflow/v1",
            "id": "oversize",
            "steps": [
                {"id": "triage", "exec": sh(
                    "head -c 300000 /dev/zero | tr '\\0' x > \"$HOMEBOY_STEP_OUTPUT\"")},
                {"id": "cook", "needs": ["triage"],
                 "exec": sh(&format!("echo cook >> {}", runs.display()))}
            ]
        });
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-test".to_string());
        let request = request(definition, home.path());
        let job_id = admit(&store, &request);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        assert_eq!(wait_terminal(&store, job_id, 30).status, JobStatus::Failed);
        let status = workflow_status(&store, &request.instance).unwrap();
        assert_eq!(status["steps"]["triage"]["outcome"], "failed");
        let error = status["steps"]["triage"]["error"].as_str().unwrap();
        assert!(
            error.starts_with("output_too_large: step output is 300000 bytes"),
            "{error}"
        );
        assert!(status["reason"]
            .as_str()
            .unwrap()
            .contains("output_too_large"));
        assert!(
            !runs.exists(),
            "a step depending on the failed step never runs"
        );
    });
}

/// An output gate on an upstream step decides whether the next step runs:
/// `evaluate` reports findings, `fix` runs because of it, and a step whose
/// gate is false is skipped. Every step job runs exactly once. The driver's
/// next poll is an hour away, so only the end of a step can launch the next.
#[test]
fn when_gates_launch_the_next_step_and_skip_the_rest() {
    with_isolated_home(|home| {
        let _poll = EnvVarGuard::set("HOMEBOY_TEST_WORKFLOW_POLL_MS", "3600000");
        let runs = home.path().join("runs.log");
        let definition = json!({
            "schema": "homeboy/workflow/v1",
            "id": "proof",
            "steps": [
                {"id": "evaluate", "exec": sh(&format!(
                    "echo evaluate >> {runs}; \
                     printf '{{\"verdict\":\"findings\"}}' > \"$HOMEBOY_STEP_OUTPUT\"",
                    runs = runs.display()))},
                {"id": "fix", "needs": ["evaluate"],
                 "when": {"step": "evaluate", "output": "/verdict", "equals": "findings"},
                 "exec": sh(&format!("echo fix >> {}", runs.display()))},
                {"id": "release", "needs": ["evaluate"],
                 "when": {"step": "evaluate", "output": "/verdict", "equals": "accepted"},
                 "exec": sh(&format!("echo release >> {}", runs.display()))}
            ]
        });
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-test".to_string());
        let request = request(definition, home.path());
        let job_id = admit(&store, &request);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        let job = wait_terminal(&store, job_id, 30);
        assert_eq!(job.status, JobStatus::Succeeded);
        let status = workflow_status(&store, &request.instance).unwrap();
        assert_eq!(status["status"], "succeeded");
        assert_eq!(status["steps"]["fix"]["outcome"], "succeeded");
        assert_eq!(status["steps"]["release"]["outcome"], "skipped");
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "evaluate\nfix\n");
        for key in ["evaluate/1/1", "fix/1/1"] {
            let child = store
                .controller_job_for_key(&format!("{}/{key}", request.instance))
                .unwrap_or_else(|| panic!("{key} was submitted"));
            assert_eq!(child.status, JobStatus::Succeeded);
            assert_eq!(
                store.controller_job_state(child.id).unwrap().parent_job_id,
                Some(job_id)
            );
        }
        assert!(store
            .controller_job_for_key(&format!("{}/release/1/1", request.instance))
            .is_none());
    });
}

/// Exercise the serving loop, live step supervision, and startup recovery
/// together. The service-manager fixture owns replacement, just as systemd
/// does in production; no alternate workflow adoption path is involved.
#[test]
fn stale_daemon_hands_a_running_workflow_step_to_its_replacement() {
    use crate::daemon::*;
    use crate::paths;
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    with_isolated_home(|home| {
        let wait = |condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !condition() {
                assert!(Instant::now() < deadline, "handoff timed out");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let store = JobStore::open_without_reconciliation(paths::observation_db().unwrap())
            .unwrap()
            .with_daemon_scope(daemon_scope_for_state_path(
                &crate::paths::daemon_state_file().unwrap(),
            ));
        let started = home.path().join("started");
        let release = home.path().join("release");
        let next = home.path().join("next");
        let request = request(
            json!({
                "schema": "homeboy/workflow/v1", "id": "stale-handoff",
                "steps": [
                    {"id": "a", "exec": sh(&format!(
                        "touch {}; n=0; while [ ! -f {} ] && [ $n -lt 2400 ]; do sleep 0.05; n=$((n+1)); done",
                        started.display(), release.display()))},
                    {"id": "b", "needs": ["a"], "exec": sh(&format!("touch {}", next.display()))}
                ]
            }),
            home.path(),
        );
        let job_id = admit(&store, &request);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let owner = acquire_daemon_owner_lock().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = shutdown.clone();
        let server = std::thread::spawn(move || {
            serve::serve_locked(
                listener,
                UnsupportedAnalysisJobRunner,
                owner,
                None,
                Some(flag),
                Some(DaemonServiceManager::Systemd),
            )
        });
        wait(&|| started.exists());
        let lease: DaemonState = serde_json::from_slice(
            &std::fs::read(crate::paths::daemon_state_file().unwrap()).unwrap(),
        )
        .unwrap();
        let snapshot = || {
            JobStore::open_without_reconciliation(paths::observation_db().unwrap())
                .unwrap()
                .with_daemon_scope(daemon_scope_for_state_path(
                    &crate::paths::daemon_state_file().unwrap(),
                ))
                .with_daemon_lease(lease.lease_id.clone())
        };
        let store = snapshot();
        // Installation made the serving lease stale. The running step's
        // process is detached and its driver re-adopts it, so it does not hold
        // the old daemon: the upgrade stops it while the step is still running
        // (#17870), and nothing waits for it before new work is admitted.
        let mut stale = lease.clone();
        stale.build_identity.version = "0.0.0".to_string();
        std::fs::write(
            crate::paths::daemon_state_file().unwrap(),
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();
        let child = store
            .controller_job_for_key(&format!("{}/a/1/1", request.instance))
            .unwrap();
        let evidence = store.active_daemon_job_recovery_evidence(Some(&lease.lease_id));
        for id in [job_id, child.id] {
            assert_eq!(
                evidence
                    .iter()
                    .find(|e| e.job_id == id)
                    .unwrap()
                    .disposition,
                crate::api_jobs::DaemonActiveJobRecoveryDisposition::DriverRecovery
            );
        }
        shutdown.store(true, Ordering::Release);
        wait(&|| server.is_finished());
        shutdown.store(false, Ordering::Release);
        server.join().unwrap().unwrap();
        let store = snapshot();
        assert!(!release.exists(), "the step is still running");
        assert!(!store.get(child.id).unwrap().status.is_terminal());
        assert!(!next.exists(), "old daemon must not schedule the next step");
        assert!(!store.get(job_id).unwrap().status.is_terminal());
        // This test's old daemon is a thread, so its workflow runtime outlives
        // the serve loop that a real process exit would end. It yields at the
        // step boundary without scheduling the next step.
        std::fs::write(&release, "go").unwrap();
        let runtime = controller_job_runtime_key(&store, job_id);
        wait(&|| {
            !controller_job_runtimes()
                .lock()
                .unwrap()
                .contains_key(&runtime)
        });
        assert!(!next.exists(), "old daemon must not schedule the next step");

        // A service manager starts the replacement. Its normal startup calls
        // recover_controller_jobs and adopts the checkpoint under its new lease.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let owner = acquire_daemon_owner_lock().unwrap();
        let flag = shutdown.clone();
        let replacement = std::thread::spawn(move || {
            serve::serve_locked(
                listener,
                UnsupportedAnalysisJobRunner,
                owner,
                None,
                Some(flag),
                Some(DaemonServiceManager::Systemd),
            )
        });
        wait(&|| next.exists());
        wait(&|| snapshot().get(job_id).unwrap().status.is_terminal());
        let step = snapshot().get(child.id).unwrap();
        assert_eq!(step.status, JobStatus::Succeeded);
        let adopted = snapshot().get(job_id).unwrap();
        assert_eq!(adopted.status, JobStatus::Succeeded);
        assert_ne!(
            adopted.daemon_lease_id.as_deref(),
            Some(lease.lease_id.as_str())
        );
        shutdown.store(true, Ordering::Release);
        wait(&|| replacement.is_finished());
        replacement.join().unwrap().unwrap();
    });
}

/// The daemon committed a decision (checkpoint + queued step job) and died
/// before starting the step. Recovery resumes the instance from its
/// checkpoint, starts the admitted step once, and finishes.
#[test]
fn recovery_after_a_commit_starts_each_admitted_step_exactly_once() {
    with_isolated_home(|home| {
        let runs = home.path().join("runs.log");
        let path = home.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let definition = json!({
            "schema": "homeboy/workflow/v1",
            "id": "resume",
            "steps": [
                {"id": "a", "exec": sh(&format!("echo a >> {}; printf '{{\"n\":1}}' > \"$HOMEBOY_STEP_OUTPUT\"", runs.display()))},
                {"id": "b", "needs": ["a"], "exec": sh(&format!("echo b-{{{{steps.a.output/n}}}} >> {}", runs.display()))}
            ]
        });
        let request = request(definition, home.path());
        let store = JobStore::open_without_reconciliation(&path)
            .unwrap()
            .with_daemon_lease("dead-daemon".to_string());
        let job_id = admit(&store, &request);
        // The dead daemon's last act: claim the instance and commit the first
        // decision without starting the step it admitted.
        store.claim_controller_execution(job_id, false).unwrap();
        let (state, commands) = advance(
            &request.definition,
            &request.initial_state(),
            &Event::Start,
            now_ms(),
        );
        commit_without_start(&request, job_id, &state, &commands, &store);
        let queued = store
            .controller_job_for_key(&format!("{}/a/1/1", request.instance))
            .unwrap();
        assert_eq!(queued.status, JobStatus::Queued);

        let restarted = JobStore::open_without_reconciliation(&path)
            .unwrap()
            .with_daemon_lease("replacement".to_string());
        crate::daemon::recover_controller_jobs(&restarted);
        let job = wait_terminal(&restarted, job_id, 30);
        assert_eq!(job.status, JobStatus::Succeeded);
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "a\nb-1\n");
        // Replaying the committed decision converges on the same step jobs.
        let replay = restarted.commit_controller_advance(
            job_id,
            to_value(&state).unwrap(),
            Vec::new(),
            Vec::new(),
        );
        assert!(replay.is_err(), "a terminal instance admits nothing more");
        assert_eq!(
            restarted
                .controller_job_for_key(&format!("{}/a/1/1", request.instance))
                .unwrap()
                .id,
            queued.id
        );
    });
}

/// A restarted daemon resumes the workflow its predecessor created, so the
/// instance's run row stays running while the controller job is active and
/// settles only once the job is gone.
#[test]
fn a_workflow_row_outlives_its_creating_daemon_while_its_job_is_active() {
    with_isolated_home(|home| {
        let request = request(
            json!({
                "schema": "homeboy/workflow/v1",
                "id": "owned",
                "steps": [{"id": "hold", "approval": {"prompt": "continue?"}}]
            }),
            home.path(),
        );
        let store =
            JobStore::open_without_reconciliation(crate::paths::observation_db().unwrap()).unwrap();
        let job_id = admit(&store, &request);
        let observations = crate::observation::ObservationStore::open_initialized().unwrap();
        observations
            .start_run_with_id(
                crate::observation::NewRunRecordBuilder::new("workflow").build(),
                request.instance.clone(),
            )
            .unwrap();
        // The daemon that created the row has exited.
        observations
            .update_run_metadata(
                &request.instance,
                json!({"homeboy_run_owner": {"pid": u32::MAX}}),
            )
            .unwrap();
        let reconcile = || {
            crate::observation::runs_service::reconcile_owned_stale_running_runs(&observations, 100)
                .unwrap()
                .len()
        };

        assert_eq!(reconcile(), 0, "an active job owns its row");
        crate::daemon::cancel_controller_job(job_id, "test", &store).unwrap();
        assert_eq!(reconcile(), 1, "an orphaned row still settles");
    });
}

/// #15830: a daemon died mid-workflow. Two replacements race to restart it in
/// place; the directory's exclusive owner lock admits exactly one. The winner
/// resumes the instance from its checkpoint: every step key is submitted once,
/// every step runs once, and the work is attributed to the lease now executing
/// it.
#[test]
fn a_dead_daemons_workflow_is_adopted_once_and_resumes_in_place() {
    with_isolated_home(|home| {
        let runs = home.path().join("runs.log");
        let dead_dir = home.path().join("daemon");
        std::fs::create_dir_all(&dead_dir).unwrap();
        let definition = json!({
            "schema": "homeboy/workflow/v1",
            "id": "adopted",
            "steps": [
                {"id": "evaluate", "exec": sh(&format!("echo evaluate >> {}", runs.display()))},
                {"id": "hold", "needs": ["evaluate"], "approval": {"prompt": "continue?"}},
                {"id": "record", "needs": ["hold"], "exec": sh(&format!("echo record >> {}", runs.display()))}
            ]
        });
        let request = request(definition, home.path());

        // Daemon DEAD admitted the instance and committed its first decision;
        // then it died.
        let store = JobStore::open_without_reconciliation(
            dead_dir.join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("DEAD".to_string());
        let job_id = admit(&store, &request);
        store.claim_controller_execution(job_id, false).unwrap();
        let (state, commands) = advance(
            &request.definition,
            &request.initial_state(),
            &Event::Start,
            now_ms(),
        );
        commit_without_start(&request, job_id, &state, &commands, &store);
        drop(store);

        // Two replacement daemons race for the dead daemon's directory.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let contenders = ["REPLACEMENT-A", "REPLACEMENT-B"].map(|lease| {
            let barrier = barrier.clone();
            let state_path = dead_dir.join("state.json");
            std::thread::spawn(move || {
                barrier.wait();
                crate::daemon::try_acquire_daemon_owner_lock_at(&state_path)
                    .unwrap()
                    .map(|lock| (lease, lock))
            })
        });
        let mut winners = contenders
            .into_iter()
            .filter_map(|contender| contender.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(winners.len(), 1, "exactly one replacement owns the store");
        let (winner, _owner_lock) = winners.pop().unwrap();

        // The winner's startup resumes the checkpointed instance.
        let restarted = JobStore::open_without_reconciliation(
            dead_dir.join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease(winner.to_string());
        crate::daemon::recover_controller_jobs(&restarted);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let status = workflow_status(&restarted, &request.instance).unwrap();
            if status["steps"]["hold"]["status"] == "awaiting_approval" {
                break;
            }
            assert!(Instant::now() < deadline, "{status}");
            std::thread::sleep(Duration::from_millis(50));
        }
        workflow_approve(&restarted, &request.instance, Some(json!({"step": "hold"}))).unwrap();
        assert_eq!(
            wait_terminal(&restarted, job_id, 20).status,
            JobStatus::Succeeded
        );

        assert_eq!(
            std::fs::read_to_string(&runs).unwrap(),
            "evaluate\nrecord\n"
        );
        let children = restarted
            .list()
            .into_iter()
            .filter(|job| {
                restarted
                    .controller_job_state(job.id)
                    .is_ok_and(|state| state.parent_job_id == Some(job_id))
            })
            .collect::<Vec<_>>();
        assert_eq!(children.len(), 2, "one step job per submission key");
        for key in ["evaluate/1/1", "record/1/1"] {
            let child = restarted
                .controller_job_for_key(&format!("{}/{key}", request.instance))
                .unwrap_or_else(|| panic!("{key} was submitted"));
            assert_eq!(child.status, JobStatus::Succeeded);
            assert_eq!(child.daemon_lease_id.as_deref(), Some(winner));
        }
        assert_eq!(
            restarted.get(job_id).unwrap().daemon_lease_id.as_deref(),
            Some(winner),
            "the instance is attributed to the lease executing it"
        );
    });
}

/// A runner binary convergence restarts a busy daemon only when every active
/// job is re-adopted (#20244). A running workflow instance and its exec step
/// both resume from checkpoints on a daemon restarted in place, so neither
/// may defer the restart.
#[test]
fn a_running_workflow_and_its_exec_step_are_re_adoptable_across_a_daemon_restart() {
    with_isolated_home(|home| {
        let definition = json!({
            "schema": "homeboy/workflow/v1",
            "id": "replay",
            "steps": [{"id": "import", "exec": sh("sleep 60")}]
        });
        let request = request(definition, home.path());
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("LAB".to_string());
        let job_id = admit(&store, &request);
        store.claim_controller_execution(job_id, false).unwrap();
        let (state, commands) = advance(
            &request.definition,
            &request.initial_state(),
            &Event::Start,
            now_ms(),
        );
        commit_without_start(&request, job_id, &state, &commands, &store);
        let step = store
            .controller_job_for_key(&format!("{}/import/1/1", request.instance))
            .expect("exec step submitted");

        let active = store.active_runner_jobs();
        for id in [job_id, step.id] {
            let job = active
                .iter()
                .find(|job| job.job_id == id.to_string())
                .unwrap_or_else(|| panic!("{id} is active: {active:?}"));
            assert!(job.re_adoptable, "{job:?}");
        }
    });
}

fn commit_without_start(
    request: &WorkflowJobRequest,
    job_id: Uuid,
    next: &InstanceState,
    commands: &[Command],
    store: &JobStore,
) {
    let admissions = commands
        .iter()
        .filter_map(|command| match command {
            Command::SubmitStep(submission) => Some(submission),
            _ => None,
        })
        .map(|submission| {
            let envelope: crate::daemon::ControllerJobRequest = serde_json::from_value(
                step_request(request, submission)
                    .unwrap()
                    .submission()
                    .unwrap(),
            )
            .unwrap();
            (
                "controller.step".to_string(),
                envelope.idempotency_key.clone(),
                crate::daemon::controller_job_state(&envelope).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    let admitted = store
        .commit_controller_advance(
            job_id,
            to_value(next).unwrap(),
            admissions.clone(),
            Vec::new(),
        )
        .unwrap();
    // A replayed decision returns the same jobs instead of new ones.
    let replayed = store
        .commit_controller_advance(job_id, to_value(next).unwrap(), admissions, Vec::new())
        .unwrap();
    assert_eq!(admitted, replayed);
}

#[test]
fn approval_waits_for_a_recorded_approval() {
    with_isolated_home(|home| {
        let runs = home.path().join("runs.log");
        let definition = json!({
            "schema": "homeboy/workflow/v1",
            "id": "gated",
            "steps": [
                {"id": "ship", "approval": {"prompt": "ship {{instance}}?"}},
                {"id": "after", "needs": ["ship"], "exec": sh(&format!("echo after >> {}", runs.display()))}
            ]
        });
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-test".to_string());
        let request = request(definition, home.path());
        let job_id = admit(&store, &request);
        assert!(
            workflow_approve(&store, &request.instance, Some(json!({"step": "ship"}))).is_err()
        );
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = workflow_status(&store, &request.instance).unwrap();
            if status["steps"]["ship"]["status"] == "awaiting_approval" {
                assert_eq!(
                    status["steps"]["ship"]["prompt"],
                    format!("ship {}?", request.instance)
                );
                break;
            }
            assert!(Instant::now() < deadline, "{status}");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!runs.exists());
        assert!(
            workflow_approve(&store, &request.instance, Some(json!({"step": "after"}))).is_err()
        );
        workflow_approve(&store, &request.instance, Some(json!({"step": "ship"}))).unwrap();
        assert_eq!(
            wait_terminal(&store, job_id, 15).status,
            JobStatus::Succeeded
        );
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "after\n");
    });
}

#[test]
fn approval_decisions_route_branches_and_template_feedback() {
    for decision in ["approved", "rejected"] {
        with_isolated_home(|home| {
            let runs = home.path().join("decision.log");
            let definition = json!({
                "schema": "homeboy/workflow/v1", "id": "decision",
                "steps": [
                    {"id": "review", "approval": {"prompt": "ship?"}},
                    {"id": "merge", "needs": ["review"],
                     "when": {"step": "review", "output": "/decision", "equals": "approved"},
                     "exec": sh(&format!("echo merge >> {}", runs.display()))},
                    {"id": "revise", "needs": ["review"],
                     "when": {"step": "review", "output": "/decision", "equals": "rejected"},
                     "exec": sh(&format!("echo '{{{{steps.review.output/reason}}}}' >> {}", runs.display()))},
                    {"id": "default", "needs": ["review"],
                     "exec": sh(&format!("echo default >> {}", runs.display()))}
                ]
            });
            let store = JobStore::open_without_reconciliation(
                home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
            )
            .unwrap()
            .with_daemon_lease("workflow-test".to_string());
            let request = request(definition, home.path());
            let job_id = admit(&store, &request);
            crate::daemon::start_controller_job(job_id, &store).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let status = workflow_status(&store, &request.instance).unwrap();
                if status["steps"]["review"]["status"] == "awaiting_approval" {
                    break;
                }
                assert!(Instant::now() < deadline, "{status}");
                std::thread::sleep(Duration::from_millis(50));
            }
            let mut body =
                json!({"step": "review", "reason": "fix projection", "actor": "reviewer"});
            // The existing approval API defaults to approved for compatibility.
            if decision == "rejected" {
                body["decision"] = json!(decision);
            }
            workflow_approve(&store, &request.instance, Some(body)).unwrap();
            assert_eq!(
                wait_terminal(&store, job_id, 15).status,
                JobStatus::Succeeded
            );
            let status = workflow_status(&store, &request.instance).unwrap();
            assert_eq!(status["steps"]["review"]["output"]["decision"], decision);
            assert_eq!(
                status["steps"]["review"]["output"]["reason"],
                "fix projection"
            );
            assert_eq!(status["steps"]["review"]["output"]["actor"], "reviewer");
            if decision == "rejected" {
                assert_eq!(status["steps"]["review"]["outcome"], "rejected");
                assert_eq!(status["steps"]["merge"]["outcome"], "skipped");
                assert_eq!(status["steps"]["default"]["outcome"], "skipped");
                assert_eq!(std::fs::read_to_string(&runs).unwrap(), "fix projection\n");
            } else {
                assert_eq!(status["steps"]["revise"]["outcome"], "skipped");
                let output = std::fs::read_to_string(&runs).unwrap();
                assert!(output.contains("merge\n") && output.contains("default\n"));
            }
        });
    }
}

#[test]
fn cancelling_the_instance_cancels_its_running_step() {
    with_isolated_home(|home| {
        let definition = json!({
            "schema": "homeboy/workflow/v1",
            "id": "long",
            "steps": [{"id": "sleep", "exec": sh("sleep 60")}]
        });
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-test".to_string());
        let request = request(definition, home.path());
        let job_id = admit(&store, &request);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        let key = format!("{}/sleep/1/1", request.instance);
        let deadline = Instant::now() + Duration::from_secs(10);
        let child = loop {
            if let Some(child) = store.controller_job_for_key(&key) {
                if child.status == JobStatus::Running {
                    break child;
                }
            }
            assert!(Instant::now() < deadline, "step never started");
            std::thread::sleep(Duration::from_millis(50));
        };
        crate::daemon::cancel_controller_job(job_id, "test cancel", &store).unwrap();
        assert_eq!(
            wait_terminal(&store, job_id, 20).status,
            JobStatus::Cancelled
        );
        assert_eq!(
            wait_terminal(&store, child.id, 20).status,
            JobStatus::Cancelled
        );
        assert_eq!(
            workflow_status(&store, &request.instance).unwrap()["status"],
            "cancelled"
        );
    });
}

#[test]
fn workflow_step_timeout_retries_only_when_listed_and_never_on_operator_cancel() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-test".to_string());
        for (id, retry_on, operator_cancel, expected_status, expected_attempts) in [
            ("timeout-no-retry", json!(["failed"]), false, "timed_out", 1),
            ("timeout-retry", json!(["timed_out"]), false, "timed_out", 2),
            (
                "operator-cancel",
                json!(["failed", "timed_out"]),
                true,
                "cancelled",
                1,
            ),
        ] {
            let request = request(
                json!({
                    "schema": "homeboy/workflow/v1", "id": id,
                    "steps": [{"id": "sleep", "exec": sh("exec sleep 60"), "capacity": "none",
                        "timeout": if operator_cancel { "1m" } else { "1s" },
                        "retry": {"max": 1, "on": retry_on}}]
                }),
                home.path(),
            );
            let job_id = admit(&store, &request);
            crate::daemon::start_controller_job(job_id, &store).unwrap();
            if operator_cancel {
                let key = format!("{}/sleep/1/1", request.instance);
                let deadline = Instant::now() + Duration::from_secs(10);
                let child = loop {
                    if store.step_spawned_at_ms(&key).is_some() {
                        break store.controller_job_for_key(&key).unwrap();
                    }
                    assert!(Instant::now() < deadline, "step never spawned");
                    std::thread::sleep(Duration::from_millis(50));
                };
                // Cancel the child, not its parent, so the workflow actually
                // observes the cancelled result and makes the retry decision.
                crate::daemon::cancel_controller_job(child.id, "operator cancel", &store).unwrap();
            }
            assert_eq!(wait_terminal(&store, job_id, 20).status, JobStatus::Failed);
            let view = workflow_status(&store, &request.instance).unwrap();
            let step = &view["steps"]["sleep"];
            assert_eq!(step["status"], expected_status, "{view}");
            assert_eq!(step["outcome"], expected_status);
            let attempts = step["attempts"].as_array().unwrap();
            assert_eq!(attempts.len(), expected_attempts);
            for attempt in attempts {
                assert_eq!(attempt["status"], expected_status);
                if !operator_cancel {
                    let error = attempt["error"].as_str().unwrap();
                    let elapsed = error
                        .strip_prefix("wall-clock limit of 1000 ms exceeded; timed out after ")
                        .and_then(|text| text.strip_suffix(" ms"))
                        .and_then(|text| text.parse::<u64>().ok());
                    assert!(elapsed.is_some_and(|ms| ms >= 1000), "{error}");
                }
            }
            let error = step["error"].as_str().unwrap();
            if operator_cancel {
                assert_eq!(error, "operator cancel");
            } else {
                assert_eq!(step["error"], attempts.last().unwrap()["error"]);
            }
            assert!(view["reason"].as_str().unwrap().contains(error));
        }
    });
}

fn fan_out(join: Value, item_script: &str) -> Value {
    json!({
        "schema": "homeboy/workflow/v1",
        "id": "fan",
        "steps": [
            {"id": "prepare", "exec": sh(
                "printf '{\"children\":[{\"n\":1},{\"n\":2},{\"n\":3}]}' > \"$HOMEBOY_STEP_OUTPUT\"")},
            {"id": "work", "needs": ["prepare"],
             "foreach": "{{steps.prepare.output/children}}", "max_parallel": 2, "join": join,
             "exec": {"program": "sh", "args": ["-c", item_script, "item", "{{item.n}}"]}},
            {"id": "report", "needs": ["work"], "always": true, "exec": sh("true")}
        ]
    })
}

/// Three items, two at a time, item 2 fails: `join: all` fails the instance
/// and `min_succeeded: 2` passes it. No more than two items ever run at once,
/// and the always-on report runs either way.
#[test]
fn fan_out_runs_items_two_at_a_time_and_joins() {
    for (join, expected) in [
        (json!("all"), JobStatus::Failed),
        (json!({"min_succeeded": 2}), JobStatus::Succeeded),
    ] {
        with_isolated_home(|home| {
            let log = home.path().join("items.log");
            let script = format!(
                "echo start-$1 >> {log}; \
                 running=$(( $(grep -c start {log}) - $(grep -c end {log}) )); \
                 echo running-$running >> {log}; sleep 0.3; echo end-$1 >> {log}; \
                 [ \"$1\" != 2 ]",
                log = log.display()
            );
            let store = JobStore::open_without_reconciliation(
                home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
            )
            .unwrap()
            .with_daemon_lease("workflow-test".to_string());
            let request = request(fan_out(join.clone(), &script), home.path());
            let job_id = admit(&store, &request);
            crate::daemon::start_controller_job(job_id, &store).unwrap();
            assert_eq!(wait_terminal(&store, job_id, 60).status, expected, "{join}");
            let status = workflow_status(&store, &request.instance).unwrap();
            let items = status["steps"]["work"]["items"].as_array().unwrap();
            assert_eq!(
                items
                    .iter()
                    .map(|item| item["outcome"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                vec!["succeeded", "failed", "succeeded"]
            );
            assert_eq!(status["steps"]["report"]["outcome"], "succeeded");
            // Progress events say where the instance is; the checkpoint holds
            // what it produced. The last one counts the settled items.
            let progress = store
                .events(job_id)
                .unwrap()
                .into_iter()
                .filter(|event| event.kind == crate::api_jobs::JobEventKind::Progress)
                .filter_map(|event| event.data)
                .collect::<Vec<_>>();
            assert!(!progress.is_empty());
            assert!(progress
                .iter()
                .all(|data| data["steps"]["work"]["items"].is_object()
                    && data["steps"]["work"]["output"].is_null()));
            assert_eq!(
                progress.last().unwrap()["steps"]["work"]["items"]["done"],
                3
            );
            let log = std::fs::read_to_string(&log).unwrap();
            assert_eq!(log.matches("start-").count(), 3, "{log}");
            assert!(!log.contains("running-3"), "more than two items ran: {log}");
            for index in 0..3 {
                let key = format!("{}/work/1/item-{index}/1", request.instance);
                let child = store.controller_job_for_key(&key).unwrap();
                assert_eq!(
                    store.controller_job_state(child.id).unwrap().parent_job_id,
                    Some(job_id)
                );
            }
        });
    }
}

/// A store that retains one terminal job compacts each settled step as soon as
/// the next one settles, usually before the driver's next poll. The driver
/// still observes every item from its durable tombstone and finishes, and the
/// instance still reports when each step, item and attempt was queued, started
/// and finished once none of their jobs is left.
#[test]
fn workflow_job_times_and_settlement_survive_step_compaction() {
    with_isolated_home(|home| {
        let path = home.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let store = JobStore::open_with_retention(&path, 100, 1)
            .unwrap()
            .with_daemon_lease("workflow-test".to_string());
        // `prepare` and item 2 both fail their first attempt.
        let mut definition = fan_out(
            json!("all"),
            "sleep 0.2; [ $1 != 2 ] || ! mkdir item 2>/dev/null",
        );
        let script = format!(
            "if mkdir prepared 2>/dev/null; then exit 1; fi; {}",
            definition["steps"][0]["exec"]["args"][1].as_str().unwrap()
        );
        definition["steps"][0]["exec"]["args"][1] = json!(script);
        definition["steps"][0]["retry"] = json!({"max": 1, "on": ["failed"], "backoff": "1s"});
        definition["steps"][1]["retry"] = json!({"max": 1, "on": ["failed"]});
        let original = request(definition, home.path());
        let job_id = admit(&store, &original);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        assert_eq!(
            wait_terminal(&store, job_id, 30).status,
            JobStatus::Succeeded
        );
        // Resuming the finished instance reuses every step it ran.
        let mut resumed = original.clone();
        resumed.resumed_from = Some(original.instance.clone());
        resumed.instance = resumed.definition.instance_id_with_resume(
            &resumed.inputs,
            None,
            resumed.resumed_from.as_deref(),
        );
        let job_id = admit(&store, &resumed);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        assert_eq!(
            wait_terminal(&store, job_id, 30).status,
            JobStatus::Succeeded
        );
        for _ in 0..2 {
            let unrelated = store.create("unrelated");
            store.start(unrelated.id).unwrap();
            store.complete(unrelated.id, None).unwrap();
        }
        store.compact_retained_history().unwrap();
        drop(store);
        let store = JobStore::open_without_reconciliation(&path).unwrap();
        for key in [
            "prepare/1/1",
            "prepare/1/2",
            "work/1/item-0/1",
            "work/1/item-1/1",
            "work/1/item-1/2",
            "work/1/item-2/1",
            "report/1/1",
        ] {
            let child = store
                .controller_job_for_key(&format!("{}/{key}", original.instance))
                .unwrap();
            assert!(store.get(child.id).is_err(), "{key} was not compacted");
        }

        for instance in [&original.instance, &resumed.instance] {
            let view = workflow_status(&store, instance).unwrap();
            let at = |entry: &Value, field: &str| {
                let text = entry[field]
                    .as_str()
                    .unwrap_or_else(|| panic!("no {field}: {entry}"));
                chrono::DateTime::parse_from_rfc3339(text)
                    .unwrap()
                    .timestamp_millis()
            };
            let ran = |entry: &Value, attempts: &[&str]| {
                let rows = entry["attempts"].as_array().unwrap();
                assert_eq!(rows.len(), attempts.len(), "{entry}");
                for (index, (row, status)) in rows.iter().zip(attempts).enumerate() {
                    assert_eq!(row["attempt"], index + 1);
                    assert_eq!(row["status"], *status);
                    for timed in [row, entry] {
                        let (queued, started, finished) = (
                            at(timed, "queued_at"),
                            at(timed, "started_at"),
                            at(timed, "finished_at"),
                        );
                        assert_eq!(timed["queued_ms"], started - queued, "{timed}");
                        assert_eq!(timed["elapsed_ms"], finished - started, "{timed}");
                        assert!(queued <= started && started <= finished, "{timed}");
                    }
                }
                assert_eq!(entry["finished_at"], rows.last().unwrap()["finished_at"]);
            };
            let steps = &view["steps"];
            ran(&steps["prepare"], &["failed", "succeeded"]);
            // The backoff before the retry is queue time, not execution time.
            let retry = &steps["prepare"]["attempts"][1];
            assert!(retry["queued_ms"].as_u64().unwrap() >= 900, "{retry}");
            let work = &steps["work"];
            for (index, attempts) in [&["succeeded"][..], &["failed", "succeeded"], &["succeeded"]]
                .into_iter()
                .enumerate()
            {
                let item = &work["items"][index];
                assert_eq!(item["outcome"], "succeeded", "{view}");
                ran(item, attempts);
                assert!(at(work, "started_at") <= at(item, "started_at"));
                assert!(at(item, "finished_at") <= at(work, "finished_at"));
            }
            ran(&steps["report"], &["succeeded"]);
        }
        // Reused work is timed on the resumed instance but not charged to it.
        assert!(crate::observation::ObservationStore::open_initialized()
            .unwrap()
            .phase_spans(&resumed.instance)
            .unwrap()
            .is_empty());

        // A checkpoint written before queue time was kept still separates a
        // measured child's execution from its wait.
        let job = store.controller_job_for_key(&original.instance).unwrap();
        let checkpoint = store.controller_job_state(job.id).unwrap().checkpoint;
        let mut state: InstanceState = serde_json::from_value(checkpoint.unwrap()).unwrap();
        for span in &mut state.timing.completed.spans {
            span.attributes.clear();
        }
        let view = projection(&state, None);
        let retry = &view["steps"]["prepare"]["attempts"][1];
        assert!(retry["queued_ms"].as_u64().unwrap() >= 900, "{retry}");
        assert!(retry["finished_at"].is_string(), "{retry}");
    });
}

/// Cancelling mid-wave stops every running item and admits no further one.
#[test]
fn cancelling_mid_wave_stops_every_running_item() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-test".to_string());
        let request = request(fan_out(json!("all"), "sleep 60"), home.path());
        let job_id = admit(&store, &request);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        let key = |index: usize| format!("{}/work/1/item-{index}/1", request.instance);
        let deadline = Instant::now() + Duration::from_secs(20);
        let running = loop {
            let running = (0..2)
                .filter_map(|index| store.controller_job_for_key(&key(index)))
                .filter(|child| child.status == JobStatus::Running)
                .collect::<Vec<_>>();
            if running.len() == 2 {
                break running;
            }
            assert!(Instant::now() < deadline, "the first wave never started");
            std::thread::sleep(Duration::from_millis(50));
        };
        crate::daemon::cancel_controller_job(job_id, "operator cancel", &store).unwrap();
        assert_eq!(
            wait_terminal(&store, job_id, 20).status,
            JobStatus::Cancelled
        );
        for child in running {
            assert_eq!(
                wait_terminal(&store, child.id, 20).status,
                JobStatus::Cancelled
            );
        }
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            store.controller_job_for_key(&key(2)).is_none(),
            "a cancelled fan-out admitted another item"
        );
        let view = workflow_status(&store, &request.instance).unwrap();
        assert_eq!(view["status"], "cancelled");
        assert_eq!(view["job"]["cancellation_reason"], "operator cancel");
    });
}

#[test]
fn a_cook_step_that_exits_without_recording_its_run_fails() {
    assert_eq!(
        cook_step_outcome(Some(WorkflowRunOutcome::Unknown), FinishedStatus::Succeeded),
        Some(Some("failed".to_string())),
        "a clean exit with no Cook record must not settle as succeeded"
    );
    assert_eq!(
        cook_step_outcome(Some(WorkflowRunOutcome::Unknown), FinishedStatus::Cancelled),
        Some(None),
        "a cancelled step keeps its own status"
    );
    assert_eq!(
        cook_step_outcome(Some(WorkflowRunOutcome::Pending), FinishedStatus::Succeeded),
        None,
        "a clean exit waits for the Cook's terminal continuation"
    );
    assert_eq!(
        cook_step_outcome(Some(WorkflowRunOutcome::Pending), FinishedStatus::Failed),
        Some(None),
        "a failed step settles even while its Cook record looks pending (#18229)"
    );
    assert_eq!(
        cook_step_outcome(
            Some(WorkflowRunOutcome::Settled {
                outcome: "succeeded".to_string(),
                reason: None,
                blocker_code: None,
                recovery: None,
            }),
            FinishedStatus::Succeeded
        ),
        Some(Some("succeeded".to_string()))
    );
}

/// #18229: the child finishes without an observing workflow runner. Recovery
/// must settle the persisted running item even if its Cook record is pending.
#[test]
fn workflow_recovery_settles_a_terminal_foreach_job_with_a_pending_cook() {
    with_isolated_home(|home| {
        let path = home.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let store = JobStore::open_without_reconciliation(&path)
            .unwrap()
            .with_daemon_lease("absent-workflow-observer".to_string());
        let request = request(
            json!({
                "schema": "homeboy/workflow/v1",
                "id": "terminal-item-recovery",
                "steps": [
                    {"id": "cook", "foreach": [1], "cook": {"prompt": "fix {{item}}"}},
                    {"id": "after", "needs": ["cook"], "always": true,
                     "exec": sh("true")}
                ]
            }),
            home.path(),
        );
        register_workflow_run_outcome_resolver(Arc::new(|_| WorkflowRunOutcome::Pending));
        let job_id = admit(&store, &request);
        store.claim_controller_execution(job_id, false).unwrap();
        let (state, commands) = advance(
            &request.definition,
            &request.initial_state(),
            &Event::Start,
            now_ms(),
        );
        commit_without_start(&request, job_id, &state, &commands, &store);
        let key = state.steps["cook"].items[0].key.as_ref().unwrap();
        let child = store.controller_job_for_key(key).unwrap();
        // /bin/sh rejects the Cook CLI arguments and exits nonzero. Only the
        // child runs: no workflow observer is present to consume its result.
        crate::daemon::start_controller_job(child.id, &store).unwrap();
        assert_eq!(
            wait_terminal(&store, child.id, 20).status,
            JobStatus::Failed
        );
        let before = workflow_status(&store, &request.instance).unwrap();
        assert_eq!(before["steps"]["cook"]["items"][0]["phase"], "running");
        assert_eq!(
            before["steps"]["cook"]["items"][0]["job"]["status"],
            "failed"
        );

        let restarted = JobStore::open_without_reconciliation(&path)
            .unwrap()
            .with_daemon_lease("replacement-workflow-observer".to_string());
        crate::daemon::recover_controller_jobs(&restarted);
        assert_eq!(
            wait_terminal(&restarted, job_id, 20).status,
            JobStatus::Failed
        );
        let after = workflow_status(&restarted, &request.instance).unwrap();
        assert_eq!(after["steps"]["cook"]["items"][0]["phase"], "done");
        assert_eq!(after["steps"]["cook"]["items"][0]["outcome"], "failed");
        assert_eq!(after["steps"]["cook"]["status"], "failed");
        assert_eq!(after["steps"]["after"]["outcome"], "succeeded");
    });
}

/// #17758: a failed cook foreach item reports its Cook's terminal reason and
/// the Cook id it launched, not the exit JSON of the process that waited on it.
#[test]
fn a_failed_cook_item_error_carries_the_cooks_terminal_reason() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-cook-reason-test".to_string());
        let request = request(
            json!({
                "schema": "homeboy/workflow/v1",
                "id": "cook-reason",
                "steps": [
                    {"id": "prepare", "exec": sh(
                        "printf '{\"children\":[{\"n\":1}]}' > \"$HOMEBOY_STEP_OUTPUT\"")},
                    {"id": "cook", "needs": ["prepare"],
                     "foreach": "{{steps.prepare.output/children}}",
                     "cook": {"prompt": "fix {{item.n}}"}}
                ]
            }),
            home.path(),
        );
        let instance = request.instance.clone();
        let prefix = instance.clone();
        register_workflow_run_outcome_resolver(Arc::new(move |cook_id: &str| {
            if cook_id.starts_with(&prefix) {
                WorkflowRunOutcome::Settled {
                    outcome: "failed".to_string(),
                    reason: Some("gate `cargo-test` failed".to_string()),
                    blocker_code: None,
                    recovery: None,
                }
            } else {
                WorkflowRunOutcome::Unknown
            }
        }));
        let job_id = admit(&store, &request);
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        assert_eq!(wait_terminal(&store, job_id, 30).status, JobStatus::Failed);

        let status = workflow_status(&store, &instance).unwrap();
        let item = &status["steps"]["cook"]["items"][0];
        let cook_id = format!("{instance}-cook-i1-n0-a1");
        assert_eq!(item["run_id"], cook_id.as_str(), "{status}");
        assert_eq!(item["outcome"], "failed", "{status}");
        assert_eq!(
            item["error"],
            format!("Cook `{cook_id}` ended `failed`: gate `cargo-test` failed"),
            "{status}"
        );
    });
}

/// #20478: a batch whose member Cooks all end recoverable ends `recoverable`,
/// not `failed`: each member keeps the command that recovers it, members stay
/// silent while their instance runs, and the instance's end announces one
/// notification per blocker, naming every affected Cook and its recover command.
#[test]
fn a_recoverable_cook_batch_announces_each_blocker_once() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(crate::paths::observation_db().unwrap())
            .unwrap()
            .with_daemon_lease("workflow-recoverable-test".to_string());
        let delivered = home.path().join("deliveries.jsonl");
        let mut manifest: homeboy_extension_contract::ExtensionManifest = serde_json::from_value(json!({
            "name": "Batch transport", "version": "1.0.0",
            "notification_transports": [{
                "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                "id": "batch.test",
                "command": ["/bin/sh", "-c", format!("printf '%s\\n' \"$HOMEBOY_NOTIFY_PAYLOAD\" >> '{}'", delivered.display())]
            }]
        })).unwrap();
        manifest.id = "batch-test".into();
        crate::config::save(&manifest).unwrap();
        let mut request = request(
            json!({
                "schema": "homeboy/workflow/v1",
                "id": "cook-recoverable",
                "steps": [
                    {"id": "cook", "max_parallel": 1,
                     "foreach": (1..=4).map(|n| json!({"task_url": format!("https://example.test/issues/{n}")})).collect::<Vec<_>>(),
                     "cook": {"prompt": "fix {{item.task_url}}"}}
                ]
            }),
            Path::new("/"),
        );
        request.notification_route = Some(
            crate::notification_route::NotificationRoute::new("batch.test", "thread").unwrap(),
        );
        let instance = request.instance.clone();
        let prefix = instance.clone();
        register_workflow_run_outcome_resolver(Arc::new(move |cook_id: &str| {
            if cook_id.starts_with(&prefix) {
                WorkflowRunOutcome::Settled {
                    outcome: "candidate_recoverable".to_string(),
                    reason: Some(format!("{cook_id}: recovery required")),
                    blocker_code: Some(
                        match cook_id.ends_with("-n3-a1") {
                            true => "base_conflict",
                            false => "gate_failed",
                        }
                        .into(),
                    ),
                    recovery: Some(format!("homeboy agent-task recover {cook_id} --regate")),
                }
            } else {
                WorkflowRunOutcome::Unknown
            }
        }));
        let members = [0, 1, 2, 3].map(|index| format!("{instance}-cook-i1-n{index}-a1"));
        let job_id = admit(&store, &request);
        assert!(announced_by_live_instance(&members[0]));
        crate::daemon::start_controller_job(job_id, &store).unwrap();
        wait_terminal(&store, job_id, 30);
        assert!(!announced_by_live_instance(&members[0]));

        let status = workflow_status(&store, &instance).unwrap();
        assert_eq!(status["status"], "recoverable", "{status}");
        assert_eq!(
            status["steps"]["cook"]["outcome"], "recoverable",
            "{status}"
        );
        for (item, member) in status["steps"]["cook"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&members)
        {
            assert_eq!(
                item["recovery"],
                format!("homeboy agent-task recover {member} --regate")
            );
        }

        let run = crate::observation::ObservationStore::open_initialized()
            .unwrap()
            .get_run(&instance)
            .unwrap()
            .expect("the instance records its run");
        // Replaying the terminal checkpoint cannot resend either group, and
        // the generic notifier must not also send a pass-wide alert.
        let messages = std::fs::read_to_string(&delivered).unwrap();
        super::super::workflow_notify::announce_cook_attention(&run);
        assert_eq!(std::fs::read_to_string(delivered).unwrap(), messages);
        assert!(crate::daemon::completion_notifications(vec![(instance, Some(run))]).is_empty());
        let payloads: Vec<crate::notification_payload::NotifyPayload> = messages
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(payloads.len(), 2, "{messages}");
        for (payload, expected) in payloads.iter().zip([&members[3..], &members[..3]]) {
            assert_eq!(
                payload.kind,
                crate::notification_payload::NotifyEventKind::NeedsAttention
            );
            let body = payload.render_body();
            for (index, member) in members.iter().enumerate() {
                let included = expected.contains(member);
                assert_eq!(body.contains(member), included, "{body}");
                assert_eq!(
                    body.contains(&format!("https://example.test/issues/{}", index + 1)),
                    included,
                    "{body}"
                );
            }
            for member in expected {
                let command = format!("homeboy agent-task recover {member} --regate");
                assert!(payload
                    .actions
                    .iter()
                    .any(|action| action.command == command));
            }
        }
    });
}

/// A self-admitting chain: the `again` step runs `workflow run <same
/// definition> --input iteration=N+1`, gated on the evaluate output. The step
/// process sees `HOMEBOY_WORKFLOW_INSTANCE`, so `workflow run` records the
/// admitting instance as the child's `parent`; a replayed admission converges
/// on the existing child; and a watcher follows the chain to its last
/// instance and reports that instance's terminal status.
#[test]
fn a_step_that_readmits_the_definition_chains_child_instances() {
    with_isolated_home(|home| {
        let definition = json!({
            "schema": "homeboy/workflow/v1",
            "id": "chain",
            "inputs": {"iteration": {"default": 1}},
            "steps": [
                {"id": "evaluate",
                 "exec": sh("printf '{\"iteration\":{{inputs.iteration}}}' > \"$HOMEBOY_STEP_OUTPUT\"")},
                {"id": "again", "needs": ["evaluate"],
                 "when": {"step": "evaluate", "output": "/iteration", "lt": 3},
                 "homeboy": ["workflow", "run", "-", "--input", "iteration=2"]}
            ]
        });
        // Stands in for the `homeboy` binary: records the instance environment
        // its step ran with, which is what `workflow run` reads at admission.
        let parent_env = home.path().join("step-instance.txt");
        homeboy_test_support::write_executable(
            home.path().join("fake-homeboy"),
            format!(
                "#!/bin/sh\nprintf '%s' \"$HOMEBOY_WORKFLOW_INSTANCE\" > {}\n",
                parent_env.display()
            ),
            0o755,
        )
        .unwrap();
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-chain-test".to_string());

        // Pass 1: the parent instance runs its `again` step.
        let mut parent = request(definition.clone(), home.path());
        parent.homeboy_program = home.path().join("fake-homeboy").display().to_string();
        let parent_id = parent.instance.clone();
        let parent_job = admit(&store, &parent);
        crate::daemon::start_controller_job(parent_job, &store).unwrap();
        assert_eq!(
            wait_terminal(&store, parent_job, 30).status,
            JobStatus::Succeeded
        );
        assert_eq!(
            std::fs::read_to_string(&parent_env).unwrap(),
            parent_id,
            "the re-admitting step ran with HOMEBOY_WORKFLOW_INSTANCE set"
        );

        // `workflow run` inside that step admits pass 2 with the parent env.
        let chain_definition = WorkflowDefinition::from_value(definition.clone()).unwrap();
        chain_definition.validate(&|_| true).unwrap();
        let step_program = parent.homeboy_program.clone();
        let child_request = |iteration: i64, parent: &str| {
            let provided = BTreeMap::from([("iteration".to_string(), json!(iteration))]);
            let mut child = request(definition.clone(), home.path());
            child.homeboy_program = step_program.clone();
            child.inputs = chain_definition
                .resolve_inputs(&provided)
                .expect("declared input");
            child.instance = chain_definition.instance_id(&child.inputs, None);
            child.definition_digest = chain_definition.digest();
            child.parent = Some(parent.to_string());
            child
        };
        let child = child_request(2, &parent_id);
        let (outcome, _) = admit_with_outcome(&store, &child);
        assert!(
            matches!(
                outcome,
                crate::api_jobs::ControllerJobSubmissionOutcome::Submitted(_)
            ),
            "the first admission creates the child"
        );
        // A replayed admission of the same definition and inputs converges on
        // the existing child instance.
        let child_job = store.controller_job_for_key(&child.instance).unwrap().id;
        let (replay, _) = admit_with_outcome(&store, &child);
        match replay {
            crate::api_jobs::ControllerJobSubmissionOutcome::Existing(job) => {
                assert_eq!(job.id, child_job, "the replay returned the existing child")
            }
            crate::api_jobs::ControllerJobSubmissionOutcome::Submitted(_) => {
                panic!("the replayed admission created a second child")
            }
        }
        crate::daemon::start_controller_job(child_job, &store).unwrap();
        assert_eq!(
            wait_terminal(&store, child_job, 30).status,
            JobStatus::Succeeded
        );
        assert_eq!(
            std::fs::read_to_string(&parent_env).unwrap(),
            child.instance,
            "the child's own step env named the child"
        );

        // Pass 3, admitted by pass 2's step. Its gate is false, so the chain
        // ends here.
        let grandchild = child_request(3, &child.instance);
        let grandchild_job = admit(&store, &grandchild);
        crate::daemon::start_controller_job(grandchild_job, &store).unwrap();
        assert_eq!(
            wait_terminal(&store, grandchild_job, 30).status,
            JobStatus::Succeeded
        );

        // The chain is visible from both ends.
        let parent_view = workflow_status(&store, &parent_id).unwrap();
        assert_eq!(parent_view["parent"], Value::Null);
        assert_eq!(
            parent_view["children"],
            json!([child.instance]),
            "the parent lists exactly its child"
        );
        let child_view = workflow_status(&store, &child.instance).unwrap();
        assert_eq!(child_view["parent"], json!(parent_id));
        assert_eq!(child_view["children"], json!([grandchild.instance]));
        let grandchild_view = workflow_status(&store, &grandchild.instance).unwrap();
        assert_eq!(grandchild_view["parent"], json!(child.instance));
        assert_eq!(grandchild_view["children"], json!([]));

        // `--wait` follows the chain from its head to the last instance.
        let mut watched = parent_view;
        while let Some(next) = chain_successor(&watched) {
            watched = workflow_status(&store, &next).unwrap();
        }
        assert_eq!(watched["instance"], json!(grandchild.instance));
        assert_eq!(watched["status"], "succeeded");
    });
}

#[test]
fn next_pass_validation_failure_records_terminal_reason() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-next-pass-validation-test".into());
        let definition = json!({
            "schema": "homeboy/workflow/v1", "id": "invalid-next-pass",
            "next_pass": {"max_iterations": 2},
            "steps": [{"id": "work", "exec": sh(
                "printf '%s' '{\"schema\":\"homeboy/workflow/v1\",\"id\":\"invalid-next-pass\",\"steps\":[]}' > loop.json"
            )}]
        });
        let source = home.path().join("loop.json");
        std::fs::write(&source, serde_json::to_string(&definition).unwrap()).unwrap();
        let mut original = request(definition, home.path());
        original.definition_source = Some(source.display().to_string());
        let job = admit(&store, &original);
        crate::daemon::start_controller_job(job, &store).unwrap();
        assert_eq!(wait_terminal(&store, job, 30).status, JobStatus::Failed);

        let view = workflow_status(&store, &original.instance).unwrap();
        assert_eq!(view["status"], "failed");
        let invalid = WorkflowDefinition::parse(&std::fs::read_to_string(source).unwrap())
            .unwrap()
            .validate(&|_| true)
            .unwrap_err();
        let reason = format!("next_pass not admitted: {invalid}");
        assert_eq!(view["reason"], reason);
        assert_eq!(view["children"], json!([]));
        let checkpoint = store.controller_job_state(job).unwrap().checkpoint.unwrap();
        assert_eq!(checkpoint["status"], "failed");
        assert_eq!(checkpoint["reason"], reason);
    });
}

/// Editing a file-admitted chain's definition takes effect on the next pass;
/// an edit the chain's admission does not cover ends it with the command that
/// admits it.
#[test]
fn next_pass_adopts_an_edited_definition_its_admission_covers() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-next-pass-edit-test".into());
        let chain = |program: &str| {
            json!({
                "schema": "homeboy/workflow/v1", "id": format!("edited-{program}"),
                "inputs": {"note": {"default": "edited"}},
                "next_pass": {"max_iterations": 2},
                "steps": [{"id": "work", "exec": {"program": program, "args": ["-c", "true"]}}]
            })
        };
        for (program, adopted) in [("sh", true), ("bash", false)] {
            let source = home.path().join(format!("{program}.json"));
            let edited = home.path().join(format!("{program}-edited.json"));
            std::fs::write(&edited, serde_json::to_string(&chain(program)).unwrap()).unwrap();
            let original = json!({
                "schema": "homeboy/workflow/v1", "id": format!("edited-{program}"),
                "next_pass": {"max_iterations": 2},
                "steps": [{"id": "work", "exec": sh(&format!(
                    "cp {} {}", edited.display(), source.display()
                ))}]
            });
            std::fs::write(&source, serde_json::to_string(&original).unwrap()).unwrap();
            let mut first = request(original, home.path());
            first.definition_source = Some(source.display().to_string());
            let job = admit(&store, &first);
            crate::daemon::start_controller_job(job, &store).unwrap();
            let status = wait_terminal(&store, job, 30).status;
            let view = workflow_status(&store, &first.instance).unwrap();
            let children = child_instances(&store, &first.instance);
            if adopted {
                assert_eq!(status, JobStatus::Succeeded, "{view:#}");
                assert_eq!(children.len(), 1, "{view:#}");
                let (_, child) = instance_job(&store, &children[0]).unwrap();
                let child = WorkflowJobRequest::parse(&child.request).unwrap();
                let expected = WorkflowDefinition::from_value(chain("sh")).unwrap();
                assert_eq!(child.definition_digest, expected.digest());
                assert_eq!(child.inputs["note"], "edited");
                assert_eq!(child.inputs["iteration"], 2);
            } else {
                assert_eq!(status, JobStatus::Failed, "{view:#}");
                let reason = view["reason"].as_str().unwrap();
                assert!(reason.contains("program `bash`"), "{reason}");
                assert!(
                    reason.contains(&format!("--resume-from {}", first.instance)),
                    "{reason}"
                );
                assert!(children.is_empty());
            }
        }
    });
}

#[test]
fn upgrade_runs_the_edited_step_without_rerunning_completed_steps() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-upgrade-test".into());
        let runs = home.path().join("runs.log");
        let release = home.path().join("release");
        let definition = |first: &str, second: &str| {
            json!({
                "schema": "homeboy/workflow/v1", "id": "upgradable",
                "steps": [
                    {"id": first, "exec": sh(&format!(
                        "while [ ! -f {} ]; do sleep 0.05; done; echo one >> {}",
                        release.display(), runs.display()
                    ))},
                    {"id": "two", "needs": [first], "exec": sh(&format!(
                        "echo {second} >> {}", runs.display()
                    ))}
                ]
            })
        };
        let source = home.path().join("upgradable.json");
        let write = |value: Value| std::fs::write(&source, value.to_string()).unwrap();
        write(definition("one", "old"));
        let mut admitted = request(definition("one", "old"), home.path());
        admitted.definition_source = Some(source.display().to_string());
        let job = admit(&store, &admitted);
        crate::daemon::start_controller_job(job, &store).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while workflow_status(&store, &admitted.instance).unwrap()["steps"]["one"]["status"]
            != "running"
        {
            assert!(Instant::now() < deadline, "step `one` never started");
            std::thread::sleep(Duration::from_millis(50));
        }

        // Renaming a step the instance already ran is refused, naming it.
        write(definition("renamed", "new"));
        let refused = workflow_upgrade(&store, &admitted.instance, None).unwrap_err();
        assert_eq!(
            refused.code,
            crate::error::ErrorCode::ValidationInvalidArgument
        );
        assert!(refused.message.contains("`one`"), "{}", refused.message);

        write(definition("one", "new"));
        let upgraded = workflow_upgrade(&store, &admitted.instance, None).unwrap();
        assert_eq!(upgraded["upgraded"], true, "{upgraded}");
        std::fs::write(&release, "").unwrap();
        assert_eq!(wait_terminal(&store, job, 30).status, JobStatus::Succeeded);

        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "one\nnew\n");
        let view = workflow_status(&store, &admitted.instance).unwrap();
        assert_eq!(view["steps"]["one"]["attempt"], 1, "{view:#}");
        assert_eq!(
            view["definition_digest"],
            WorkflowDefinition::from_value(definition("one", "new"))
                .unwrap()
                .digest()
        );
    });
}

#[test]
fn native_next_pass_forwards_inputs_and_stops_a_stable_chain() {
    with_isolated_home(|home| {
        let store = JobStore::open_without_reconciliation(
            home.path().join(crate::paths::OBSERVATION_DB_FILENAME),
        )
        .unwrap()
        .with_daemon_lease("workflow-next-pass-test".into());
        for (id, cap, stable, expected, ended) in [
            (
                "stable",
                8,
                3,
                3,
                "chain ended: step `sample` output `/value` unchanged for 3 passes",
            ),
            ("capped", 2, 8, 2, "chain ended: max_iterations 2 reached"),
        ] {
            let original = request(
                json!({
                    "schema": "homeboy/workflow/v1", "id": id,
                    "inputs": {"carried": {"default": "keep"}, "changed": {"default": "first"}},
                    "next_pass": {"max_iterations": cap,
                        "inputs": {"changed": "{{steps.sample.output/value}}"},
                        "stop_unchanged": {"step": "sample", "output": "/value", "passes": stable}},
                    "steps": [
                        {"id": "work", "foreach": ["a", "b"], "max_parallel": 1,
                         "join": {"min_succeeded": 0}, "exec": sh("exit 1")},
                        {"id": "sample", "needs": ["work"],
                         "exec": sh("printf '{\"value\":42}' > \"$HOMEBOY_STEP_OUTPUT\"")}
                    ]
                }),
                home.path(),
            );
            let mut current = original.clone();
            let job = admit(&store, &current);
            crate::daemon::start_controller_job(job, &store).unwrap();
            for iteration in 1..=expected {
                let job = store.controller_job_for_key(&current.instance).unwrap();
                assert_eq!(
                    wait_terminal(&store, job.id, 30).status,
                    JobStatus::Succeeded
                );
                let checkpoint = store
                    .controller_job_state(job.id)
                    .unwrap()
                    .checkpoint
                    .unwrap();
                assert_eq!(checkpoint["iteration"], iteration);
                let status = workflow_status(&store, &current.instance).unwrap();
                assert_eq!(status["status"], "succeeded");
                assert_eq!(status["steps"]["sample"]["outcome"], "succeeded");
                let work = &status["steps"]["work"];
                assert_eq!(work["outcome"], "succeeded");
                assert_eq!(work["output"]["total"], 2);
                assert_eq!(work["output"]["succeeded"], 0);
                let items = work["items"].as_array().unwrap();
                let output_items = work["output"]["items"].as_array().unwrap();
                assert_eq!(items.len(), 2);
                assert_eq!(output_items.len(), 2);
                for (item, output) in items.iter().zip(output_items) {
                    assert_eq!(item["outcome"], "failed");
                    assert_eq!(output["outcome"], item["outcome"]);
                    assert_eq!(output["error"], item["error"]);
                }
                assert_eq!(current.inputs["carried"], "keep");
                let children = child_instances(&store, &current.instance);
                if iteration == expected {
                    assert!(children.is_empty());
                    assert_eq!(status["reason"], ended);
                } else {
                    assert_eq!(children.len(), 1);
                    let (_, child) = instance_job(&store, &children[0]).unwrap();
                    current = WorkflowJobRequest::parse(&child.request).unwrap();
                    assert_eq!(current.inputs["changed"], 42);
                    assert_eq!(current.inputs["previous"]["outputs"]["sample"]["value"], 42);
                }
            }
        }
    });
}
