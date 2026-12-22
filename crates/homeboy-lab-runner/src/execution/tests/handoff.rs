use super::*;
use homeboy_core::api_jobs::JobEventKind;
use homeboy_core::observation::ObservationStore;
use homeboy_runner_contract::RunnerSessionRole;
use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::time::Duration;

#[test]
fn accepted_handoff_persistence_error_carries_an_explicit_remote_boundary() {
    let error = accepted_handoff_persistence_error(
        Error::internal_unexpected("controller write failed"),
        "lab",
        "job-accepted",
    );

    assert_eq!(
        error.details["runner_exec_accepted_handoff"]["runner_id"],
        "lab"
    );
    assert_eq!(
        error.details["runner_exec_accepted_handoff"]["job_id"],
        "job-accepted"
    );
    assert!(error
        .hints
        .iter()
        .any(|hint| hint.message.contains("runner job logs lab job-accepted")));
}

#[test]
fn runner_wait_settings_and_environment_resolve_at_the_controller() {
    let settings = homeboy_core::server::RunnerSettings {
        runner_exec_wait_timeout_secs: Some(2400),
        ..Default::default()
    };
    let _env = EnvVarGuard::unset(RUNNER_EXEC_WAIT_TIMEOUT_ENV);
    let resolved = runner_exec_wait_timeout(&settings, None);
    assert_eq!(resolved.timeout, Duration::from_secs(2400));
    assert_eq!(resolved.source, RunnerExecWaitTimeoutSource::RunnerSetting);

    let _env = EnvVarGuard::set(RUNNER_EXEC_WAIT_TIMEOUT_ENV, "60");
    let resolved = runner_exec_wait_timeout(&settings, None);
    assert_eq!(resolved.timeout, Duration::from_secs(60));
    assert_eq!(resolved.source, RunnerExecWaitTimeoutSource::EnvOverride);
}

#[test]
fn wait_timeout_resolution_prefers_overrides_then_workload_budget_then_default() {
    let budget_ms = 90 * 60 * 1_000;
    let budget_wait = Duration::from_millis(budget_ms)
        + Duration::from_secs(AGENT_TASK_WAIT_STAGING_HARVEST_GRACE_SECS);
    let cases = [
        (
            None,
            None,
            None,
            Duration::from_secs(20 * 60),
            RunnerExecWaitTimeoutSource::TransportDefault,
        ),
        (
            None,
            None,
            Some(budget_ms),
            budget_wait,
            RunnerExecWaitTimeoutSource::WorkloadBudget,
        ),
        (
            None,
            Some(2400),
            Some(budget_ms),
            Duration::from_secs(2400),
            RunnerExecWaitTimeoutSource::RunnerSetting,
        ),
        (
            Some(60),
            Some(2400),
            Some(budget_ms),
            Duration::from_secs(60),
            RunnerExecWaitTimeoutSource::EnvOverride,
        ),
    ];
    for (env, setting, budget, timeout, source) in cases {
        let resolved = resolve_runner_exec_wait_timeout(env, setting, budget);
        assert_eq!(resolved.timeout, timeout, "{env:?} {setting:?} {budget:?}");
        assert_eq!(resolved.source, source, "{env:?} {setting:?} {budget:?}");
    }
}

#[test]
fn cancellation_defaults_to_agent_task_workloads_after_overrides() {
    let _env = EnvVarGuard::unset(RUNNER_CANCEL_ON_WAIT_TIMEOUT_ENV);
    let settings = homeboy_core::server::RunnerSettings::default();
    assert!(!cancel_on_wait_timeout_enabled(&settings, None));
    assert!(cancel_on_wait_timeout_enabled(
        &settings,
        Some(&agent_task_workload())
    ));

    let settings = homeboy_core::server::RunnerSettings {
        cancel_on_wait_timeout: Some(false),
        ..Default::default()
    };
    assert!(!cancel_on_wait_timeout_enabled(
        &settings,
        Some(&agent_task_workload())
    ));

    let settings = homeboy_core::server::RunnerSettings {
        cancel_on_wait_timeout: Some(true),
        ..Default::default()
    };
    assert!(cancel_on_wait_timeout_enabled(&settings, None));

    let _env = EnvVarGuard::set(RUNNER_CANCEL_ON_WAIT_TIMEOUT_ENV, "true");
    assert!(cancel_on_wait_timeout_enabled(
        &homeboy_core::server::RunnerSettings {
            cancel_on_wait_timeout: Some(false),
            ..Default::default()
        },
        Some(&agent_task_workload()),
    ));
}

#[test]
fn direct_projection_cancel_response_unwraps_daemon_body_and_keeps_cancel_event_data() {
    let mut job = running_job();
    job.status = JobStatus::Cancelled;
    let cancellation_cause = json!({"reason": "controller_timeout", "attempt": 2});
    let response = json!({
        "body": {
            "job": serde_json::to_value(&job).expect("job serializes"),
            "events": [{
                "sequence": 7,
                "job_id": job.id,
                "kind": "status",
                "timestamp_ms": job.updated_at_ms,
                "message": "cancelled",
                "data": {"cause": cancellation_cause}
            }]
        }
    });

    let (parsed, events) = parse_runner_job_cancel_body(response)
        .expect("production cancellation parser unwraps daemon response");

    assert_eq!(parsed.status, JobStatus::Cancelled);
    assert_eq!(
        events[0].data.as_ref().expect("event data")["cause"],
        cancellation_cause
    );
}

fn agent_task_workload() -> homeboy_core::lab_contract::LabRunnerWorkload {
    let plan = homeboy_core::plan::HomeboyPlan::builder_for_description(
        homeboy_core::plan::PlanKind::LabOffload,
        "wait expiry test",
    )
    .build();
    let command = crate::LabOffloadCommand {
        required_extensions: Vec::new(),
        required_capabilities: Vec::new(),
        workload: None,
        ..homeboy_core::lab_routing::lab_offload_command_from_contract(
            homeboy_core::lab_contract::LabCommandContract::portable(
                "agent-task cook",
                None,
                false,
                &[],
            ),
            Vec::new(),
        )
    };
    let mut workload =
        crate::workload::build_lab_runner_workload(crate::workload::LabRunnerWorkloadBuildInput {
            plan: &plan,
            command: &command,
            capture_patch: false,
            mutation_flag: None,
            allow_dirty_lab_workspace: false,
            runner_id: "lab",
            runner_mode: "daemon",
            assignment_source: "test",
            status: "offloaded",
            remote_workspace: Some("/srv/homeboy/project"),
            fallback_reason: None,
            workspace_mapping_ref: None,
            proof_id: None,
        });
    workload.agent_task = crate::workload::lab_runner_workload_agent_task_from_command(
        &["homeboy", "agent-task", "cook"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>(),
        Some("agent-task-wait-expiry"),
        None,
    );
    workload
}

#[test]
fn detached_cook_launcher_exit_never_announces_the_cook_outcome() {
    let route = homeboy_core::notification_route::NotificationRoute::new("fixture", "thread-15106")
        .expect("route");
    let mut cook = agent_task_workload();
    cook.notification_route = Some(route.clone());
    assert_eq!(
        cook.agent_task.as_ref().map(|task| task.dispatch_kind),
        Some(homeboy_core::lab_contract::LabRunnerWorkloadAgentTaskDispatchKind::Cook)
    );
    assert!(super::terminal_workload_notification_route(&cook).is_none());

    let mut generic = cook;
    generic.agent_task = None;
    assert_eq!(
        super::terminal_workload_notification_route(&generic),
        Some(&route)
    );
}

#[test]
fn lab_offload_handoff_hints_render_durable_commands() {
    let hints = lab_offload_handoff_hints(
        "homeboy-lab",
        Some("/home/user/Developer/project with spaces"),
        "job-123",
        Some("run-456"),
        DaemonJobHandoffState::InFlight,
        true,
    );
    let joined = hints.join("\n");

    assert!(joined.contains("runner `homeboy-lab`"));
    assert!(joined.contains("daemon job `job-123`"));
    assert!(joined.contains("still in flight"));
    assert!(joined.contains("Persisted run id: `run-456`"));
    assert!(joined.contains("homeboy runs show run-456"));
    assert!(joined.contains("homeboy runs evidence run-456"));
    assert!(joined.contains("homeboy runs artifacts run-456"));
    assert!(joined.contains(
        "homeboy runner exec --cwd '/home/user/Developer/project with spaces' homeboy-lab -- homeboy runs list --status running --limit 20"
    ));
    assert!(joined.contains("homeboy runner job logs homeboy-lab job-123 --follow"));
    assert!(joined.contains("Cancel: `homeboy runner job cancel homeboy-lab job-123`"));
}

#[test]
fn lab_offload_handoff_hints_omit_cancel_when_transport_cannot_cancel() {
    let hints = lab_offload_handoff_hints(
        "homeboy-lab",
        Some("/srv/homeboy/project"),
        "job-123",
        None,
        DaemonJobHandoffState::InFlight,
        false,
    );
    let joined = hints.join("\n");

    assert!(joined.contains("still in flight"));
    assert!(!joined.contains("homeboy runner job cancel homeboy-lab job-123"));
}

#[test]
fn terminal_handoff_hints_reflect_the_terminal_job_state() {
    for (status, run_id, label) in [
        (JobStatus::Succeeded, Some("run-456"), "succeeded"),
        (JobStatus::Failed, Some("run-456"), "failed"),
        (JobStatus::Cancelled, None, "cancelled"),
    ] {
        let hints = lab_offload_handoff_hints(
            "homeboy-lab",
            Some("/srv/homeboy/project"),
            "job-123",
            run_id,
            DaemonJobHandoffState::Terminal(status),
            true,
        );
        let joined = hints.join("\n");

        assert!(joined.contains(&format!("finished with status `{label}`")));
        assert!(joined.contains("Final daemon job events/result"));
        assert!(joined.contains("homeboy runner job logs homeboy-lab job-123"));
        assert!(!joined.contains("still in flight"));
        assert!(!joined.contains("--status running"));
        assert!(!joined.contains("homeboy runner job cancel homeboy-lab job-123"));
        match run_id {
            Some(run_id) => {
                assert!(joined.contains(&format!("homeboy runs show {run_id}")));
                assert!(joined.contains(&format!("homeboy runs evidence {run_id}")));
                assert!(joined.contains(&format!("homeboy runs artifacts {run_id}")));
            }
            None => assert!(joined.contains("Persisted runner-side run id is not known")),
        }
    }
}

#[test]
fn cancelled_terminal_snapshot_overrides_a_preexisting_success_result() {
    let mut job = running_job();
    job.status = JobStatus::Cancelled;
    job.finished_at_ms = Some(job.updated_at_ms);
    let result = json!({
        "exit_code": 0,
        "stdout": "completed before cancellation won",
        "stderr": "",
    });
    let mut events = vec![JobEvent {
        sequence: 1,
        job_id: job.id,
        kind: JobEventKind::Result,
        timestamp_ms: job.updated_at_ms,
        message: Some("worker result".to_string()),
        data: Some(result.clone()),
    }];

    append_cancelled_result_if_absent(&job, &mut events);
    let fields = runner_job_result_fields(&events, job.status, &Default::default(), &[]);
    let runner_result = runner_result(
        Some(&job),
        fields.exit_code,
        &fields.stdout,
        &fields.stderr,
        None,
        None,
    );
    let execution_record = runner_execution_record_for_output(
        &ssh_runner(),
        "daemon",
        fields.exit_code,
        Some(job.id.to_string()),
        None,
        None,
        None,
        &[],
        &[],
        &[],
        None,
    );

    // This shared projection is used by direct-daemon terminal paths. The worker result remains evidence, while cancellation
    // controls the reported command and lifecycle outcomes.
    assert_eq!(events.len(), 1);
    assert_eq!(fields.result, result);
    assert_eq!(fields.exit_code, 1);
    assert_eq!(runner_result.exit_code, 1);
    assert_eq!(runner_result.status, JobStatus::Cancelled);
    assert_eq!(execution_record.status, "failed");
}

#[test]
fn lab_offload_handoff_persists_run_when_job_is_accepted() {
    crate::test_support::with_isolated_home(|_| {
        let runner = ssh_runner();
        let job_id = uuid::Uuid::new_v4();
        let job = Job {
            id: job_id,
            operation: "runner.exec".to_string(),
            status: JobStatus::Running,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_001_000,
            started_at_ms: Some(1_700_000_000_000),
            finished_at_ms: None,
            event_count: 0,
            source_snapshot: None,
            path_materialization_plan: None,
            stale_reason: None,
            daemon_lease_id: None,
            target_runner_id: None,
            target_project_id: None,
            claim_id: None,
            claimed_by_runner_id: None,
            claimed_at_ms: None,
            claim_expires_at_ms: None,
            artifacts: Vec::new(),
            runner_job_projection: None,
        };

        let run_id = persist_lab_offload_handoff_run(
            &runner,
            "/srv/homeboy/project",
            &["homeboy".to_string(), "trace".to_string()],
            &job,
            None,
            false,
        )
        .expect("persist handoff run");

        assert_eq!(run_id, format!("runner-exec-trace-lab-{job_id}"));
        let store = homeboy_core::observation::ObservationStore::open_initialized().expect("store");
        let run = store
            .get_run(&run_id)
            .expect("get run")
            .expect("persisted handoff run");
        assert_eq!(run.status, "running");
        assert_eq!(run.cwd.as_deref(), Some("/srv/homeboy/project"));
        assert_eq!(
            run.metadata_json["lab"]["remote_job"]["id"].as_str(),
            Some(job_id.to_string().as_str())
        );
    });
}

#[test]
fn accepted_job_that_disappears_persists_a_terminal_controller_failure() {
    crate::test_support::with_isolated_home(|_| {
        let runner = ssh_runner();
        let job = running_job();
        let job_id = job.id.to_string();
        let command = vec![
            "homeboy".to_string(),
            "runtime".to_string(),
            "refresh".to_string(),
        ];
        let run_id = persist_lab_offload_handoff_run(
            &runner,
            "/srv/homeboy/project",
            &command,
            &job,
            None,
            false,
        )
        .expect("accepted handoff mirror");

        let err = terminal_runner_poll_failure(
            &runner,
            "/srv/homeboy/project",
            &command,
            &job,
            "daemon",
            None,
            &homeboy_core::source_snapshot::existing_remote(
                "lab",
                "/srv/homeboy/project",
                Some("/srv/homeboy"),
            ),
            &[],
            Some(&run_id),
            None,
            Error::internal_unexpected("daemon returned no active job for the accepted id"),
        );

        assert_eq!(err.code, ErrorCode::RunnerControllerDisconnected);
        assert_eq!(err.retryable, Some(false));
        assert_eq!(err.details["status"], "terminal_failure");
        assert_eq!(err.details["reason"], "runner_job_unobservable");
        assert_eq!(err.details["persisted_run_id"], run_id);

        let store = homeboy_core::observation::ObservationStore::open_initialized().expect("store");
        let run = store
            .get_run(&run_id)
            .expect("read terminal mirror")
            .expect("terminal mirror");
        assert_eq!(run.status, "fail");
        assert_eq!(run.metadata_json["lab"]["remote_job"]["id"], job_id);
        assert_eq!(
            run.metadata_json["lab"]["controller_terminal"]["reason"],
            "runner_job_unobservable"
        );

        let records = store
            .list_runs(homeboy_core::observation::RunListFilter {
                kind: Some("runner_execution".to_string()),
                ..Default::default()
            })
            .expect("runner execution records");
        assert!(records.is_empty(), "diagnostics must reuse the mirror row");
        let run = store.get_run(&run_id).unwrap().unwrap();
        assert_eq!(
            run.metadata_json["runner_execution_record"]["job_id"],
            job_id
        );
        assert_eq!(
            run.metadata_json["runner_execution_record"]["status"],
            "failed"
        );
    });
}

#[test]
fn transient_daemon_transport_drop_keeps_the_durable_job_recoverable() {
    // Losing contact with the runner daemon while polling a durable job
    // is a controller-side transport drop, not a job failure — the remote job
    // is still executing. The poll failure must stay recoverable (retryable,
    // "recoverable_followup_required") so a reconnect can resume observing it,
    // and must NOT persist a terminal mirror or execution record.
    crate::test_support::with_isolated_home(|_| {
        let runner = ssh_runner();
        let job = running_job();
        let job_id = job.id.to_string();
        let command = vec![
            "homeboy".to_string(),
            "runtime".to_string(),
            "refresh".to_string(),
        ];
        let run_id = persist_lab_offload_handoff_run(
            &runner,
            "/srv/homeboy/project",
            &command,
            &job,
            None,
            false,
        )
        .expect("accepted handoff mirror");

        // A transport-layer drop: the daemon endpoint became unreachable while
        // polling. This is the shape `runner_daemon_health_failure` classifies
        // as a recoverable daemon transport failure.
        let transport_drop = crate::daemon_http_get::daemon_transport_error(
            crate::daemon_http_get::DaemonHttpErrorKind::Connect,
            &format!("/jobs/{job_id}"),
            None,
            "runner endpoint unavailable",
            "connection refused",
        );

        let err = terminal_runner_poll_failure(
            &runner,
            "/srv/homeboy/project",
            &command,
            &job,
            "daemon",
            None,
            &homeboy_core::source_snapshot::existing_remote(
                "lab",
                "/srv/homeboy/project",
                Some("/srv/homeboy"),
            ),
            &[],
            Some(&run_id),
            None,
            transport_drop,
        );

        assert_eq!(err.code, ErrorCode::RunnerControllerDisconnected);
        assert_eq!(
            err.retryable,
            Some(true),
            "a transport drop on a durable job must stay retryable"
        );
        assert_eq!(err.details["status"], "recoverable_followup_required");
        assert_ne!(err.details["status"], "terminal_failure");

        // No terminal mirror should have been written — the durable run is not
        // marked failed by a transport drop.
        let store = homeboy_core::observation::ObservationStore::open_initialized().expect("store");
        let run = store
            .get_run(&run_id)
            .expect("read mirror")
            .expect("mirror run exists");
        assert_ne!(
            run.status, "fail",
            "a transient transport drop must not terminalize the durable run"
        );
    });
}

#[test]
fn generation_mismatch_does_not_terminalize_an_admitted_job() {
    crate::test_support::with_isolated_home(|_| {
        let runner = ssh_runner();
        let job = running_job();
        let command = vec!["homeboy".to_string(), "cook".to_string()];
        let run_id = persist_lab_offload_handoff_run(
            &runner,
            "/srv/homeboy/project",
            &command,
            &job,
            None,
            false,
        )
        .unwrap();
        let mut source = Error::validation_invalid_argument(
            "runner",
            "endpoint identity did not match the selected generation",
            Some(runner.id.clone()),
            None,
        );
        source.details["transport_failure"] = json!("identity_mismatch");
        let error = terminal_runner_poll_failure(
            &runner,
            "/srv/homeboy/project",
            &command,
            &job,
            "daemon",
            None,
            &homeboy_core::source_snapshot::existing_remote(
                "lab",
                "/srv/homeboy/project",
                Some("/srv/homeboy"),
            ),
            &[],
            Some(&run_id),
            Some("accepted-build"),
            source,
        );
        assert_eq!(error.retryable, Some(true));
        assert_eq!(error.details["status"], "recoverable_followup_required");
        assert_eq!(
            error.details["source"]["details"]["transport_failure"],
            "identity_mismatch"
        );
        let store = ObservationStore::open_initialized().unwrap();
        let run = store.get_run(&run_id).unwrap().unwrap();
        assert_eq!(run.status, "running");
        assert!(run.metadata_json["lab"]["controller_terminal"].is_null());
    });
}

#[test]
fn daemon_identity_transition_reports_a_restarted_control_plane() {
    let transition = super::super::daemon::daemon_identity_transition(
        Some("homeboy 0.283.1+95ce06c58b95"),
        Some("homeboy 0.283.1+a5b333e9f905"),
    )
    .expect("daemon identities changed");

    assert_eq!(transition["status"], "changed");
    assert_eq!(
        transition["accepted_daemon_build_identity"],
        "homeboy 0.283.1+95ce06c58b95"
    );
    assert_eq!(
        transition["observed_daemon_build_identity"],
        "homeboy 0.283.1+a5b333e9f905"
    );
    assert!(super::super::daemon::daemon_identity_transition(Some("same"), Some("same")).is_none());
}

#[test]
fn daemon_exec_refuses_duplicate_detached_sleep() {
    crate::test_support::with_isolated_home(|_| {
        crate::register_runner_daemon_exec_driver();
        let workspace = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let _ = homeboy_core::daemon::serve_listener(listener);
        });
        let submit = || {
            exec_via_daemon(
                &ssh_runner(),
                &url,
                None,
                workspace.path().display().to_string(),
                None,
                vec!["sleep".into(), "300".into()],
                Default::default(),
                Default::default(),
                false,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
                None,
                false,
                true,
                false,
                false,
                None,
                None,
                false,
                None,
            )
        };
        let (first, _) = submit().expect("detached sleep accepted");
        let id = first.job_id.unwrap();
        let error = submit().expect_err("duplicate must be refused");
        assert!(error.message.contains(&id), "{error:?}");
        assert!(error.message.contains("runner job cancel"), "{error:?}");
        let client = Client::builder().no_proxy().build().unwrap();
        daemon_post_json_text(
            &client,
            &url,
            &format!("/jobs/{id}/cancel"),
            &serde_json::json!({}),
            DaemonPostOptions::default(),
        )
        .unwrap();
        assert_eq!(
            fetch_daemon_job(&client, &url, &id).unwrap().status,
            JobStatus::Cancelled
        );
    });
}

#[test]
fn daemon_exec_reuses_one_run_and_closes_it_at_the_daemon_finish_time() {
    crate::test_support::with_isolated_home(|_| {
        crate::register_runner_daemon_exec_driver();
        let workspace = tempfile::tempdir().expect("workspace");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let daemon_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let _ = homeboy_core::daemon::serve_listener(listener);
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let store = ObservationStore::open_initialized().unwrap();
        // Exercise both the caller-owned hydration ID and an ad hoc exec ID,
        // including failure. Both use the real HTTP submission/poll/mirror path.
        for (index, (run_id, code)) in [
            (Some("attempt-lab-hydration-1"), 0),
            (Some("attempt-lab-hydration-2"), 7),
            (None, 0),
        ]
        .into_iter()
        .enumerate()
        {
            let (output, exit_code) = exec_via_daemon(
                &ssh_runner(),
                &daemon_url,
                None,
                workspace.path().display().to_string(),
                None,
                vec!["sh".to_string(), "-c".to_string(), format!("exit {code}")],
                Default::default(),
                Default::default(),
                false,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
                run_id.map(str::to_string),
                run_id.is_some(),
                false,
                true,
                false,
                None,
                None,
                false,
                None,
            )
            .expect("daemon exec");
            assert_eq!(exit_code, code);
            let job_id = output.job_id.as_deref().unwrap();
            let job = fetch_daemon_job(&client, &daemon_url, job_id).unwrap();
            let runs = store
                .list_runs(homeboy_core::observation::RunListFilter {
                    kind: Some("runner_execution".to_string()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(runs.len(), index + 1, "one row per submitted command");
            let matching = runs
                .iter()
                .filter(|run| {
                    run.metadata_json["runner_job_id"] == job_id
                        || run.metadata_json["runner_execution_record"]["job_id"] == job_id
                })
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), 1);
            let run = matching[0];
            if let Some(id) = run_id {
                assert_eq!(run.id, id);
            }
            assert_eq!(run.status, if code == 0 { "pass" } else { "fail" });
            let finished = chrono::DateTime::parse_from_rfc3339(
                run.finished_at
                    .as_deref()
                    .expect("closed before exec returns"),
            )
            .unwrap();
            assert_eq!(
                finished.timestamp_millis() as u64,
                job.finished_at_ms.unwrap()
            );
            assert!(run.metadata_json.get("homeboy_reconciled").is_none());
        }
    });
}

/// A Cook step's nested hydration exec is owned by the step, not by an
/// attached client: an interrupt the step process survives must not cancel the
/// hydration jobs it submits afterwards (Cook 7c7fed90 lost its attempt this way).
#[test]
fn nested_hydration_exec_survives_an_earlier_process_interrupt() {
    crate::test_support::with_isolated_home(|_| {
        crate::register_runner_daemon_exec_driver();
        let workspace = tempfile::tempdir().expect("workspace");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let daemon_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let _ = homeboy_core::daemon::serve_listener(listener);
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let hydrate = |run_id: &str| {
            exec_via_daemon(
                &ssh_runner(),
                &daemon_url,
                None,
                workspace.path().display().to_string(),
                None,
                vec!["true".to_string()],
                Default::default(),
                Default::default(),
                false,
                None,
                None,
                Vec::new(),
                Vec::new(),
                None,
                Some(run_id.to_string()),
                true,
                false,
                true,
                false,
                None,
                None,
                false,
                None,
            )
        };
        hydrate("interrupt-lab-hydration-0").expect("first hydration");
        let interrupted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        homeboy_core::process::install_shutdown_handler(interrupted.clone(), "test").unwrap();
        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        while !interrupted.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }

        let (output, exit_code) =
            hydrate("interrupt-lab-hydration-1").expect("hydration after the interrupt");

        assert_eq!(exit_code, 0);
        let job =
            fetch_daemon_job(&client, &daemon_url, output.job_id.as_deref().unwrap()).unwrap();
        assert_eq!(job.status, JobStatus::Succeeded, "{:?}", job.stale_reason);
    });
}

#[test]
fn zero_wait_direct_daemon_preserves_accepted_running_handoff() {
    crate::test_support::with_isolated_home(|_| {
        crate::register_runner_daemon_exec_driver();
        let _timeout = EnvVarGuard::set(RUNNER_EXEC_WAIT_TIMEOUT_ENV, "0");
        let _cancel = EnvVarGuard::unset(RUNNER_CANCEL_ON_WAIT_TIMEOUT_ENV);
        let workspace = tempfile::tempdir().expect("workspace");
        let started = workspace.path().join("started");
        let release = workspace.path().join("release");
        let _release_on_drop = ReleaseBlockedWorkload(release.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let daemon_url = format!("http://{}", listener.local_addr().expect("address"));
        std::thread::spawn(move || {
            let _ = homeboy_core::daemon::serve_listener(listener);
        });

        let (output, exit_code) = exec_via_daemon(
            &ssh_runner(),
            &daemon_url,
            None,
            workspace.path().display().to_string(),
            None,
            blocked_workload_command(&started, &release),
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            false,
            false,
            true,
            false,
            None,
            None,
            false,
            None,
        )
        .expect("zero-wait direct daemon handoff");

        assert_zero_wait_handoff(&output, exit_code);
        wait_for_path(&started, "direct daemon workload start");
        let job_id = output.job_id.as_deref().expect("accepted job id");
        let client = Client::builder().no_proxy().build().expect("daemon client");
        let job = fetch_daemon_job(&client, &daemon_url, job_id).expect("accepted daemon job");
        assert!(matches!(job.status, JobStatus::Queued | JobStatus::Running));
        let runs = ObservationStore::open_initialized()
            .unwrap()
            .list_runs(homeboy_core::observation::RunListFilter {
                kind: Some("runner_execution".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(runs.len(), 1, "submission opens exactly one run");
        assert_eq!(runs[0].status, "running");
        assert!(runs[0].finished_at.is_none());
        assert_eq!(runs[0].metadata_json["runner_job_id"], job_id);
    });
}

#[test]
fn zero_wait_direct_daemon_cancels_unset_agent_task_workload() {
    crate::test_support::with_isolated_home(|_| {
        crate::register_runner_daemon_exec_driver();
        let _timeout = EnvVarGuard::set(RUNNER_EXEC_WAIT_TIMEOUT_ENV, "0");
        let _cancel = EnvVarGuard::unset(RUNNER_CANCEL_ON_WAIT_TIMEOUT_ENV);
        let _controller = EnvVarGuard::set("HOMEBOY_CONTROLLER_ID", "handoff-cancel-test");
        let workspace = tempfile::tempdir().expect("workspace");
        let started = workspace.path().join("started");
        let release = workspace.path().join("release");
        let _release_on_drop = ReleaseBlockedWorkload(release.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let daemon_url = format!("http://{}", listener.local_addr().expect("address"));
        std::thread::spawn(move || {
            let _ = homeboy_core::daemon::serve_listener(listener);
        });
        persist_direct_daemon_cancel_session(&daemon_url);

        let (output, exit_code) = exec_via_daemon(
            &ssh_runner(),
            &daemon_url,
            None,
            workspace.path().display().to_string(),
            None,
            blocked_workload_command(&started, &release),
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            Some(agent_task_workload()),
            None,
            false,
            false,
            true,
            false,
            None,
            None,
            false,
            None,
        )
        .expect("zero-wait direct daemon cancellation result");

        assert_eq!(
            exit_code, 1,
            "stdout: {}\nstderr: {}",
            output.stdout, output.stderr
        );
        assert!(!output.is_in_flight());
        let job_id = output.job_id.as_deref().expect("accepted job id");
        assert_eq!(
            output.job.as_ref().map(|job| job.status),
            Some(JobStatus::Cancelled)
        );
        assert_eq!(
            output
                .execution_record
                .as_ref()
                .map(|record| record.status.as_str()),
            Some("failed")
        );
        assert!(!output.stderr.contains("still in flight"));

        let client = Client::builder().no_proxy().build().expect("daemon client");
        wait_for_cancelled_daemon_job(&client, &daemon_url, job_id);
    });
}

#[test]
fn request_paths_reuse_live_transport_without_diagnostic_status() {
    crate::test_support::with_isolated_home(|_| {
        use std::io::{Read, Write};
        let _controller = EnvVarGuard::set("HOMEBOY_CONTROLLER_ID", "handoff-cancel-test");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        listener.set_nonblocking(true).unwrap();
        let daemon_url = format!("http://{}", listener.local_addr().unwrap());
        persist_direct_daemon_cancel_session(&daemon_url);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_stop = stop.clone();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !server_stop.load(std::sync::atomic::Ordering::Acquire)
                && std::time::Instant::now() < deadline
            {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut buffer = [0; 8192];
                let count = stream.read(&mut buffer).unwrap_or(0);
                // Transport liveness first probes TCP without sending HTTP.
                if count == 0 {
                    continue;
                }
                let request = String::from_utf8_lossy(&buffer[..count]);
                let route = request.lines().next().unwrap().to_string();
                requests.push(route.clone());
                let (status, body) = if route == "GET /health HTTP/1.1" {
                    (
                        200,
                        serde_json::json!({
                            "pid": std::process::id(),
                            "freshness": {"fresh": true, "restartable": true, "active_jobs": 0}
                        }),
                    )
                } else if route == "GET /jobs/known HTTP/1.1" {
                    (
                        200,
                        serde_json::json!({"success": true, "data": {"known": true}}),
                    )
                } else if route == "POST /jobs/known/cancel HTTP/1.1"
                    || route == "POST /jobs/known/cancel-projection HTTP/1.1"
                {
                    // A recognizable daemon refusal proves cancellation reached
                    // the endpoint rather than failing a diagnostic admission gate.
                    (
                        409,
                        serde_json::json!({"success": false, "error": {
                            "message": "fixture cancellation reached daemon"
                        }}),
                    )
                } else {
                    // Describe, freshness and job-list diagnostics are unavailable.
                    (
                        503,
                        serde_json::json!({"success": false, "error": {
                            "message": "diagnostic status must not be requested"
                        }}),
                    )
                };
                let body = body.to_string();
                let _ = write!(stream,
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len());
            }
            requests
        });

        let result = daemon_api_get("lab", "/jobs/known");
        let cancel = runner_job_cancel("lab", "known", "regression");
        let projection = runner_job_cancel_projection("lab", "known", "run-known");
        stop.store(true, std::sync::atomic::Ordering::Release);
        let requests = server.join().expect("fixture server");

        assert_eq!(result.expect("live session GET")["known"], true);
        assert!(cancel
            .unwrap_err()
            .message
            .contains("fixture cancellation reached daemon"));
        assert!(projection
            .unwrap_err()
            .message
            .contains("fixture cancellation reached daemon"));
        assert!(requests
            .iter()
            .any(|route| route.starts_with("GET /health ")));
        let endpoint_requests: Vec<_> = requests
            .iter()
            .filter(|route| !route.starts_with("GET /health "))
            .map(String::as_str)
            .collect();
        assert_eq!(
            endpoint_requests,
            vec![
                "GET /jobs/known HTTP/1.1",
                "POST /jobs/known/cancel HTTP/1.1",
                "POST /jobs/known/cancel-projection HTTP/1.1",
            ],
            "no diagnostic requests: {requests:?}"
        );
    });
}

fn persist_direct_daemon_cancel_session(daemon_url: &str) {
    let local_port = daemon_url
        .rsplit_once(':')
        .expect("daemon URL port")
        .1
        .parse()
        .expect("daemon port");
    let runner_dir = homeboy_core::paths::homeboy()
        .expect("homeboy directory")
        .join("runners");
    std::fs::create_dir_all(&runner_dir).expect("create runner directory");
    std::fs::write(
        runner_dir.join("lab.json"),
        r#"{"id":"lab","kind":"local","workspace_root":"/srv/homeboy"}"#,
    )
    .expect("persist runner config");
    let session = RunnerSession {
        runner_id: "lab".to_string(),
        mode: RunnerTunnelMode::DirectSsh,
        role: RunnerSessionRole::Controller,
        server_id: Some("srv".to_string()),
        controller_id: Some("handoff-cancel-test".to_string()),
        broker_url: None,
        remote_daemon_address: None,
        local_port: Some(local_port),
        local_url: Some(daemon_url.to_string()),
        tunnel_pid: None,
        tunnel_process_start_identity: None,
        proxy_forward: None,
        remote_daemon_pid: Some(std::process::id()),
        remote_daemon_lease_id: None,
        homeboy_version: "test".to_string(),
        homeboy_build_identity: None,
        machine_id: None,
        connected_at: chrono::Utc::now().to_rfc3339(),
        worker_identity: None,
        worker_pid: None,
        last_seen_at: Some(chrono::Utc::now().to_rfc3339()),
    };
    let path = homeboy_core::paths::runner_controller_session_file("lab", "handoff-cancel-test")
        .expect("session path");
    std::fs::create_dir_all(path.parent().expect("session directory"))
        .expect("create session directory");
    std::fs::write(
        path,
        serde_json::to_vec(&session).expect("serialize session"),
    )
    .expect("persist session");
}

fn wait_for_cancelled_daemon_job(client: &Client, daemon_url: &str, job_id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let job = fetch_daemon_job(client, daemon_url, job_id).expect("accepted daemon job");
        if job.status.is_terminal() {
            assert_eq!(job.status, JobStatus::Cancelled);
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for cancellation of accepted daemon job"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Shell loop every blocked workload spins on: write `started` to `$1`, then
/// wait for the release file `$2`. The loop also ends when the directory
/// holding `$2` disappears, so a workload whose test was killed (the harness
/// then removes the run's temp dir) ends itself instead of spinning forever.
pub(super) const BLOCKED_WORKLOAD_LOOP: &str =
    "printf started > \"$1\"; while [ ! -e \"$2\" ] && [ -d \"${2%/*}\" ]; do sleep 0.01; done";

/// Promotion progress frame a slow workload emits before blocking on
/// `BLOCKED_WORKLOAD_LOOP`.
const PROMOTION_PROGRESS_FRAME: &str = r#"printf 'HOMEBOY_RUNNER_PROGRESS {"schema":"homeboy/runner-progress/v1","phase":"promotion","metadata":{"promotion":{"schema":"homeboy/promotion-progress-frame/v1","message":"promotion progress: applying patch"}}}\n'"#;

fn blocked_workload_command(started: &std::path::Path, release: &std::path::Path) -> Vec<String> {
    vec![
        "sh".to_string(),
        "-c".to_string(),
        BLOCKED_WORKLOAD_LOOP.to_string(),
        "sh".to_string(),
        started.display().to_string(),
        release.display().to_string(),
    ]
}

#[test]
fn blocked_workload_command_ends_itself_once_its_temp_directory_is_gone() {
    let workspace = tempfile::tempdir().expect("workspace");
    let started = workspace.path().join("started");
    let release = workspace.path().join("release");

    let argv = blocked_workload_command(&started, &release);
    let mut child = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .spawn()
        .expect("spawn blocked workload");
    wait_for_path(&started, "blocked workload start");

    // A killed test never runs its release Drop guard and the outer
    // harness removes the run's temp dir, so the release file can never
    // appear. The workload must end itself once that directory is gone.
    workspace.close().expect("remove workspace");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll workload status") {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("blocked workload outlived its removed temp directory");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "workload must exit cleanly once its directory is gone"
    );
}

fn assert_zero_wait_handoff(output: &RunnerExecOutput, exit_code: i32) {
    assert_eq!(exit_code, 0);
    assert!(output.is_in_flight());
    assert!(output.job_id.is_some());
    let run_id = output.mirror_run_id.as_deref().expect("durable run id");
    assert_eq!(
        output
            .execution_record
            .as_ref()
            .map(|record| record.status.as_str()),
        Some("running")
    );
    let envelope: homeboy_core::lab_contract::LabRunnerHandoffEnvelope =
        serde_json::from_str(&output.stdout).expect("typed running handoff");
    assert_eq!(envelope.status, "running");
    assert_eq!(
        envelope.identity.runner_job_id,
        output.job_id.as_deref().expect("accepted job id")
    );
    assert_eq!(envelope.mirror_run_id.as_deref(), Some(run_id));
    let store = ObservationStore::open_initialized().expect("observation store");
    assert_eq!(
        store
            .get_run(run_id)
            .expect("read durable run")
            .expect("durable run")
            .status,
        "running"
    );
}

#[test]
fn routed_slow_child_streams_promotion_progress_and_replays_it_after_completion() {
    crate::test_support::with_isolated_home(|_| {
        // The in-process daemon's /exec endpoint drives runner processes through
        // the RunnerExecDriver hook (production wires this at CLI startup); register
        // the runner-side driver so this end-to-end handoff can run the child.
        crate::register_runner_daemon_exec_driver();
        let run_id = "cook-8332-attempt-1";
        homeboy_agents::agent_task_lifecycle::record_lab_offload_phase(
            run_id,
            "lab",
            "dispatching",
            None,
            None,
            None,
            None,
        )
        .expect("persist controller proxy before daemon acceptance");
        let workspace = tempfile::tempdir().expect("workspace");
        let started = workspace.path().join("started");
        let release = workspace.path().join("release");
        let _release_on_drop = ReleaseBlockedWorkload(release.clone());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let addr = listener.local_addr().expect("listener address");
        std::thread::spawn(move || {
            let _ = homeboy_core::daemon::serve_listener(listener);
        });
        let daemon_url = format!("http://{addr}");
        let (output, exit_code) = exec_via_daemon(
            &ssh_runner(),
            &daemon_url,
            None,
            workspace.path().display().to_string(),
            None,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("{PROMOTION_PROGRESS_FRAME}; {BLOCKED_WORKLOAD_LOOP}"),
                "sh".to_string(),
                started.display().to_string(),
                release.display().to_string(),
            ],
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some(run_id.to_string()),
            false,
            true,
            false,
            false,
            None,
            None,
            false,
            None,
        )
        .expect("detached direct-daemon handoff");

        assert_eq!(exit_code, 0);
        // The child remains blocked on `release` below. The live-job assertion
        // proves detachment without a host-load-dependent wall-clock budget.
        let job_id = output.job_id.expect("durably accepted daemon job");
        let controller_record = homeboy_agents::agent_task_lifecycle::reconcile_status(run_id)
            .expect("controller record remains observable after accepted handoff");
        assert_eq!(controller_record.runner_id(), Some("lab"));
        assert_eq!(controller_record.runner_job_id(), Some(job_id.as_str()));
        assert!(controller_record
            .lab_handoff()
            .is_some_and(|handoff| { handoff.runner_job_id.as_deref() == Some(job_id.as_str()) }));
        wait_for_path(&started, "blocked workload start");
        let client = Client::builder().no_proxy().build().expect("daemon client");
        let job = fetch_daemon_job(&client, &daemon_url, &job_id).expect("running daemon job");
        assert!(
            matches!(job.status, JobStatus::Queued | JobStatus::Running),
            "detached handoff returned only after workload completion"
        );
        let active_jobs: Value = client
            .get(format!("{daemon_url}/jobs"))
            .send()
            .expect("list daemon jobs")
            .json()
            .expect("decode daemon jobs");
        assert!(
            active_jobs["data"]["body"]["active_runner_jobs"]
                .as_array()
                .expect("typed active jobs")
                .iter()
                .any(|summary| { summary["job_id"] == job_id && summary["runner_id"] == "lab" }),
            "accepted daemon child must be visible through the typed runner projection"
        );
        // The child writes the frame to stdout before `started`, but the
        // daemon ingests stdout asynchronously. The workload stays blocked on
        // `release`, so polling still proves the frame arrives before process
        // completion.
        let mut progress = None;
        for _ in 0..1500 {
            let events = fetch_daemon_events(&client, &daemon_url, &job_id)
                .expect("live daemon events while workload is blocked");
            progress = events
                .iter()
                .filter_map(|event| {
                    (event.kind == JobEventKind::Progress)
                        .then(|| event.data.clone())
                        .flatten()
                })
                .find(|data| {
                    data.pointer("/metadata/promotion/schema")
                        .and_then(Value::as_str)
                        == Some("homeboy/promotion-progress-frame/v1")
                });
            if progress.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let progress = progress.expect("promotion progress is forwarded before process completion");
        assert_eq!(progress["phase"], "promotion");
        assert_eq!(
            progress["metadata"]["promotion"]["message"],
            "promotion progress: applying patch"
        );

        std::fs::write(&release, "release").expect("release workload");
        wait_for_terminal_daemon_job(&client, &daemon_url, &job_id);
        let late_events = fetch_daemon_events(&client, &daemon_url, &job_id)
            .expect("late observer reads retained daemon events");
        assert!(late_events.iter().any(|event| {
            event.sequence > 0
                && event
                    .data
                    .as_ref()
                    .and_then(|data| data.pointer("/metadata/promotion/message"))
                    .and_then(Value::as_str)
                    == Some("promotion progress: applying patch")
        }));
        let terminal_jobs: Value = client
            .get(format!("{daemon_url}/jobs"))
            .send()
            .expect("list terminal daemon jobs")
            .json()
            .expect("decode terminal daemon jobs");
        assert_eq!(
            terminal_jobs["data"]["body"]["jobs"]
                .as_array()
                .expect("typed jobs")
                .iter()
                .filter(|job| job["id"] == job_id)
                .count(),
            1,
            "the terminal daemon child must retain one durable typed job projection"
        );
    });
}

#[test]
fn runner_exec_source_claim_diagnostic_distinguishes_missing_and_owned_sources() {
    crate::test_support::with_isolated_home(|_| {
        let store = ObservationStore::open_initialized().expect("store");
        let missing = runner_exec_source_claim_error(&store, "missing-source", "daemon-job")
            .expect("missing source diagnostic");
        assert!(missing
            .message
            .contains("source observation identity is missing"));

        store
            .start_run_with_id(
                homeboy_core::observation::NewRunRecordBuilder::new("runner_execution")
                    .metadata(json!({ "runner_job_id": "daemon-job" }))
                    .build(),
                "owned-source".to_string(),
            )
            .expect("owned source");
        assert!(store
            .claim_running_runner_exec_recovery_source(
                "owned-source",
                "existing-owner",
                "existing-token",
                "daemon-job",
            )
            .expect("claim source"));

        let owned = runner_exec_source_claim_error(&store, "owned-source", "daemon-job")
            .expect("owned source diagnostic");
        assert!(owned
            .message
            .contains("already owned by an active lifecycle"));
    });
}

/// Every reader of the runner binding outside homeboy-agents resolves the
/// record exactly as homeboy-agents serializes it (#20995).
#[test]
fn serialized_run_record_resolves_its_runner_job_and_remote_run() {
    crate::test_support::with_isolated_home(|_| {
        let mut record = homeboy_agents::agent_task_lifecycle::record_lab_offload_phase(
            "typed-source",
            "lab",
            "dispatching",
            None,
            None,
            None,
            None,
        )
        .expect("persist run without an accepted handoff");
        record.set_runner_binding_for_test(Some("lab"), Some("daemon-job"));
        // The remote run id has no public setter, so round-trip it through the
        // record type: a renamed field would be dropped here.
        let mut serialized = serde_json::to_value(&record).expect("serialize record");
        serialized["remote_run_id"] = json!("remote-run");
        let record: homeboy_agents::agent_task_lifecycle::AgentTaskRunRecord =
            serde_json::from_value(serialized).expect("typed record");
        assert_eq!(record.runner_job_id(), Some("daemon-job"));
        assert_eq!(record.remote_run_id(), Some("remote-run"));

        let store = ObservationStore::open_initialized().expect("store");
        let source = "typed-source-row";
        store
            .start_run_with_id(
                homeboy_core::observation::NewRunRecordBuilder::new("agent-task")
                    .metadata(json!({ "agent_task_run": record }))
                    .build(),
                source.to_string(),
            )
            .expect("running source row");

        for query in ["daemon-job", "remote-run"] {
            let report = homeboy_core::observation::runs_service::find_runs(&store, query, 5)
                .expect("find runs");
            assert!(
                report.runs.iter().any(|run| run.id == source),
                "query {query}"
            );
        }

        assert!(store
            .claim_running_runner_exec_recovery_source(source, "owner", "token", "daemon-job")
            .expect("claim bound source"));
        let owned =
            runner_exec_source_claim_error(&store, source, "daemon-job").expect("owned diagnostic");
        assert!(owned
            .message
            .contains("already owned by an active lifecycle"));
        let unbound =
            runner_exec_source_claim_error(&store, source, "other-job").expect("job diagnostic");
        assert!(unbound
            .message
            .contains("not bound to the accepted daemon job"));
    });
}

#[test]
fn foreground_portable_cook_and_retry_bind_the_daemon_job_before_terminal_projection() {
    for run_id in [
        "cook-preacceptance-attempt-1",
        "retry-preacceptance-attempt-1",
    ] {
        foreground_portable_run_binds_the_daemon_job_before_terminal_projection(run_id);
    }
}

fn foreground_portable_run_binds_the_daemon_job_before_terminal_projection(run_id: &str) {
    crate::test_support::with_isolated_home(|_| {
        crate::register_runner_daemon_exec_driver();
        // Both controller entrypoints execute the same portable `run-plan`
        // child without --detach-after-handoff. Its daemon acceptance must
        // nevertheless bind the typed controller handoff before terminal
        // projection validates the runner snapshot.
        homeboy_agents::agent_task_lifecycle::record_lab_offload_phase(
            run_id,
            "lab",
            "dispatching",
            None,
            None,
            None,
            None,
        )
        .expect("persist portable controller proxy");
        let workspace = tempfile::tempdir().expect("workspace");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let daemon_url = format!("http://{}", listener.local_addr().expect("address"));
        std::thread::spawn(move || {
            let _ = homeboy_core::daemon::serve_listener(listener);
        });

        let (output, exit_code) = exec_via_daemon(
            &ssh_runner(),
            &daemon_url,
            None,
            workspace.path().display().to_string(),
            None,
            vec!["sh".to_string(), "-c".to_string(), "true".to_string()],
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some(run_id.to_string()),
            false,
            true,
            false,
            false,
            None,
            None,
            false,
            None,
        )
        .expect("foreground portable handoff");

        assert_eq!(exit_code, 0);
        let record = homeboy_agents::agent_task_lifecycle::reconcile_status(run_id)
            .expect("terminal projection keeps controller record readable");
        assert_eq!(record.runner_id(), Some("lab"));
        assert_eq!(record.runner_job_id(), output.job_id.as_deref());
        assert!(record.lab_handoff().is_some());
    });
}

/// Releases the shared blocked workload loop when the test ends, even on
/// failure. The workload also ends itself when the file's directory is gone
/// (see `BLOCKED_WORKLOAD_LOOP`), so a killed test cannot leave it orphaned.
pub(super) struct ReleaseBlockedWorkload(pub(super) std::path::PathBuf);

impl Drop for ReleaseBlockedWorkload {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "release");
    }
}

/// Wait for a workload marker file. Returns as soon as it exists; the 30s
/// bound only absorbs a loaded test host.
pub(super) fn wait_for_path(path: &std::path::Path, description: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn wait_for_terminal_daemon_job(client: &Client, daemon_url: &str, job_id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let job = fetch_daemon_job(client, daemon_url, job_id).expect("daemon job");
        if matches!(
            job.status,
            JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled
        ) {
            assert_eq!(job.status, JobStatus::Succeeded);
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for daemon job completion"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn detached_handoff_output_includes_runner_job_and_agent_task_followups() {
    crate::test_support::with_isolated_home(|_| {
        let runner = ssh_runner();
        let job = running_job();
        let job_id = job.id.to_string();

        let (output, _) = detached_handoff_output(
            &runner,
            RunnerTransport::Daemon,
            "/srv/homeboy/project".to_string(),
            vec![
                "homeboy".to_string(),
                "agent-task".to_string(),
                "cook".to_string(),
            ],
            homeboy_core::source_snapshot::existing_remote(
                "lab",
                "/srv/homeboy/project",
                Some("/srv/homeboy"),
            ),
            job,
            None,
            Vec::new(),
            Some("agent-task-run-6454".to_string()),
            Some("mirrored-run-6454".to_string()),
        );
        let (output, exit_code) = RunnerExecCompletion::InFlight(output).into_output();

        assert_eq!(exit_code, 0);
        assert!(output.is_in_flight());
        assert_eq!(output.job_id.as_deref(), Some(job_id.as_str()));
        assert_eq!(output.mirror_run_id.as_deref(), Some("mirrored-run-6454"));
        assert_eq!(
            output
                .execution_record
                .as_ref()
                .map(|record| record.status.as_str()),
            Some("running")
        );
        assert!(output
            .execution_record
            .as_ref()
            .expect("execution record")
            .artifact_refs
            .iter()
            .any(|artifact| artifact.id == "run_location_index"));
        assert!(output
            .runner_result
            .as_ref()
            .expect("runner result")
            .artifact_refs
            .iter()
            .any(|artifact| artifact.artifact_id == "run_location_index"));
        let json: Value = serde_json::from_str(&output.stdout).expect("handoff JSON");
        let envelope: homeboy_core::lab_contract::LabRunnerHandoffEnvelope =
            serde_json::from_value(json.clone()).expect("typed handoff envelope");
        assert_eq!(
            envelope.schema,
            homeboy_core::lab_contract::LAB_RUNNER_HANDOFF_ENVELOPE_SCHEMA
        );
        assert_eq!(envelope.status, "running");
        assert_eq!(envelope.execution_location, "runner:lab");
        assert_eq!(envelope.identity.runner_id, "lab");
        assert_eq!(envelope.identity.runner_job_id, job_id);
        assert_eq!(
            envelope.identity.persisted_run_id.as_deref(),
            Some("agent-task-run-6454")
        );
        assert_eq!(
            envelope.identity.run_id.as_deref(),
            Some("agent-task-run-6454")
        );
        assert_eq!(
            envelope.identity.handoff_id.as_deref(),
            Some(format!("runner:lab:job:{job_id}").as_str())
        );
        assert_eq!(envelope.runner_id, "lab");
        assert_eq!(envelope.job_id, job_id);
        assert_eq!(envelope.remote_cwd, "/srv/homeboy/project");
        assert_eq!(
            envelope.artifact_manifest.schema,
            "homeboy/runner-artifact-manifest-ref/v1"
        );
        assert_eq!(
            envelope.artifact_manifest.manifest_schema,
            homeboy_core::lab_contract::RUNNER_ARTIFACT_MANIFEST_SCHEMA
        );
        assert_eq!(
            envelope.artifact_manifest.path,
            "/srv/homeboy/project-homeboy-artifacts/homeboy-artifact-manifest.json"
        );
        assert_eq!(
            envelope.run_location_index.schema,
            homeboy_core::lab_contract::RUN_LOCATION_INDEX_SCHEMA
        );
        assert_eq!(envelope.run_location_index.run_id, "agent-task-run-6454");
        assert_eq!(envelope.run_location_index.runner_id, "lab");
        assert_eq!(envelope.run_location_index.remote_job_id, job_id);
        assert_eq!(
            envelope.run_location_index.remote_cwd,
            "/srv/homeboy/project"
        );
        assert_eq!(
            envelope.run_location_index.artifact_manifest_ref.path,
            "/srv/homeboy/project-homeboy-artifacts/homeboy-artifact-manifest.json"
        );
        assert_eq!(
            envelope.run_location_index.follow_commands.job_logs,
            format!("homeboy runner job logs lab {job_id} --follow")
        );
        assert_eq!(envelope.evidence.status, "accepted");
        assert_eq!(envelope.evidence.runner_id, "lab");
        assert_eq!(envelope.evidence.runner_job_id, job_id);
        assert_eq!(
            envelope.evidence.run_id.as_deref(),
            Some("agent-task-run-6454")
        );
        assert_eq!(envelope.evidence.remote_cwd, "/srv/homeboy/project");
        assert_eq!(envelope.evidence.artifact_refs.len(), 2);
        assert_eq!(envelope.evidence.artifact_refs[0].id, "artifact_manifest");
        assert_eq!(
            envelope.evidence.artifact_refs[0].path.as_deref(),
            Some("/srv/homeboy/project-homeboy-artifacts/homeboy-artifact-manifest.json")
        );
        assert_eq!(envelope.evidence.artifact_refs[1].id, "run_location_index");
        assert_eq!(
            envelope.evidence.artifact_refs[1].path.as_deref(),
            Some("/srv/homeboy/project-homeboy-artifacts/homeboy-run-location-index.json")
        );
        assert!(envelope
            .evidence
            .next_commands
            .iter()
            .any(|command| command.label == "run_artifacts"
                && command.command == ["homeboy", "runs", "artifacts", "agent-task-run-6454"]));
        assert_eq!(
            envelope.durable_run_id.as_deref(),
            Some("agent-task-run-6454")
        );
        assert_eq!(
            envelope.persisted_run_id.as_deref(),
            Some("agent-task-run-6454")
        );
        assert_eq!(envelope.mirror_run_id.as_deref(), Some("mirrored-run-6454"));
        assert_eq!(json["status"], "running");
        assert_eq!(json["identity"]["runner_id"], "lab");
        assert_eq!(json["identity"]["runner_job_id"], job_id);
        assert_eq!(json["identity"]["persisted_run_id"], "agent-task-run-6454");
        assert_eq!(json["identity"]["run_id"], "agent-task-run-6454");
        assert_eq!(
            json["identity"]["handoff_id"],
            format!("runner:lab:job:{job_id}")
        );
        assert_eq!(
            json["artifact_manifest"]["path"],
            "/srv/homeboy/project-homeboy-artifacts/homeboy-artifact-manifest.json"
        );
        assert_eq!(json["run_location_index"]["run_id"], "agent-task-run-6454");
        assert_eq!(json["run_location_index"]["remote_job_id"], job_id);
        assert_eq!(
            json["run_location_index"]["remote_cwd"],
            "/srv/homeboy/project"
        );
        assert_eq!(
            json["run_location_index"]["follow_commands"]["artifacts"],
            "homeboy runs artifacts agent-task-run-6454"
        );
        assert_eq!(json["evidence"]["runner_id"], "lab");
        assert_eq!(json["evidence"]["runner_job_id"], job_id);
        assert_eq!(json["evidence"]["run_id"], "agent-task-run-6454");
        assert_eq!(
            json["evidence"]["artifact_refs"][0]["path"],
            "/srv/homeboy/project-homeboy-artifacts/homeboy-artifact-manifest.json"
        );
        assert_eq!(
            json["evidence"]["artifact_refs"][1]["path"],
            "/srv/homeboy/project-homeboy-artifacts/homeboy-run-location-index.json"
        );
        assert_eq!(
            json["evidence"]["next_commands"][0]["command"],
            serde_json::json!(["homeboy", "runner", "job", "logs", "lab", job_id, "--follow"])
        );
        assert_eq!(json["job_id"], job_id);
        assert_eq!(json["durable_run_id"], "agent-task-run-6454");
        assert_eq!(
            json["follow_commands"]["status"],
            "homeboy agent-task status agent-task-run-6454"
        );
        assert_eq!(
            json["follow_commands"]["logs"],
            "homeboy runs logs agent-task-run-6454"
        );
        assert_eq!(
            json["follow_commands"]["job_logs"],
            format!("homeboy runner job logs lab {job_id} --follow")
        );
    });
}

#[test]
fn lab_runner_handoff_envelope_omits_agent_task_followups_without_run_id() {
    let envelope = homeboy_core::lab_contract::LabRunnerHandoffEnvelope::detached_lab_offload(
        "lab",
        "job-123",
        "/srv/homeboy/project".to_string(),
        None,
        None,
        None,
        "2026-06-30T15:58:00Z".to_string(),
    );
    let json = serde_json::to_value(&envelope).expect("serialize handoff envelope");

    assert_eq!(
        json["schema"],
        homeboy_core::lab_contract::LAB_RUNNER_HANDOFF_ENVELOPE_SCHEMA
    );
    assert_eq!(json["status"], "running");
    assert_eq!(json["execution_location"], "runner:lab");
    assert_eq!(json["identity"]["runner_id"], "lab");
    assert_eq!(json["identity"]["runner_job_id"], "job-123");
    assert_eq!(json["identity"]["handoff_id"], "runner:lab:job:job-123");
    assert_eq!(
        json["artifact_manifest"]["path"],
        "/srv/homeboy/project-homeboy-artifacts/homeboy-artifact-manifest.json"
    );
    assert_eq!(
        json["run_location_index"]["run_id"],
        "runner:lab:job:job-123"
    );
    assert_eq!(json["run_location_index"]["remote_job_id"], "job-123");
    assert_eq!(
        json["run_location_index"]["remote_cwd"],
        "/srv/homeboy/project"
    );
    assert_eq!(
        json["run_location_index"]["liveness_heartbeat_timestamp"],
        "2026-06-30T15:58:00Z"
    );
    assert_eq!(json["evidence"]["runner_id"], "lab");
    assert_eq!(json["evidence"]["runner_job_id"], "job-123");
    assert_eq!(json["evidence"]["remote_cwd"], "/srv/homeboy/project");
    assert_eq!(
        json["evidence"]["artifact_refs"][0]["id"],
        "artifact_manifest"
    );
    assert_eq!(
        json["evidence"]["artifact_refs"][1]["id"],
        "run_location_index"
    );
    assert_eq!(
        json["evidence"]["next_commands"][1]["command"],
        serde_json::json!(["homeboy", "runner", "job", "cancel", "lab", "job-123"])
    );
    assert!(json["evidence"].get("run_id").is_none());
    assert!(json["identity"].get("persisted_run_id").is_none());
    assert!(json["identity"].get("run_id").is_none());
    assert_eq!(json["durable_run_id"], Value::Null);
    assert_eq!(json["persisted_run_id"], Value::Null);
    assert_eq!(json["mirror_run_id"], Value::Null);
    assert_eq!(
        json["follow_commands"]["job_logs"],
        "homeboy runner job logs lab job-123 --follow"
    );
    assert_eq!(
        json["follow_commands"]["job_cancel"],
        "homeboy runner job cancel lab job-123"
    );
    assert!(json["follow_commands"].get("status").is_none());
    assert!(json["follow_commands"].get("logs").is_none());
    assert!(json["follow_commands"].get("artifacts").is_none());
}

#[test]
fn daemon_exec_failure_without_error_field_is_actionable() {
    crate::test_support::with_isolated_home(|_| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let addr = listener.local_addr().expect("addr");
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0; 4096];
            let bytes = std::io::Read::read(&mut stream, &mut buffer).expect("read request");
            request_tx
                .send(String::from_utf8_lossy(&buffer[..bytes]).to_string())
                .expect("send request");
            let body = serde_json::json!({
                "success": false,
                "data": {
                    "error": "validation.invalid_argument",
                    "message": "Invalid argument 'cwd': runner exec requires an absolute cwd"
                }
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            std::io::Write::write_all(&mut stream, response.as_bytes()).expect("write response");
        });

        let err = exec_via_daemon(
            &ssh_runner(),
            &format!("http://{addr}"),
            None,
            "/srv/homeboy/project".to_string(),
            None,
            vec!["homeboy".to_string(), "--version".to_string()],
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            false,
            false,
            true,
            true,
            None,
            None,
            false,
            None,
        )
        .expect_err("daemon exec failure");

        assert!(err.message.contains("daemon exec request failed"));
        assert!(err.message.contains("validation.invalid_argument"));
        assert!(err.message.contains("runner exec requires an absolute cwd"));
        assert!(!err.message.contains(": null"));
        let request = request_rx.recv().expect("request capture");
        assert!(request.starts_with("POST /exec HTTP/1.1"));
        assert!(request.to_ascii_lowercase().contains("connection: close"));
    });
}

#[test]
fn daemon_exec_capacity_refusal_preserves_resource_exit_contract() {
    let error = daemon_exec_request_failed_error(
        "lab",
        409,
        &DaemonEnvelope {
            success: false,
            data: None,
            error: Some(serde_json::json!({
                "error": ErrorCode::RunnerCapacityBusy.as_str(),
                "message": "busy", "details": {"admission_reason": "pressure", "pressure": {"memory": 9000}}
            })),
        },
    );
    assert_eq!(error.code, ErrorCode::RunnerCapacityBusy);
    assert_eq!(error.details["admission_reason"], "pressure");
    assert_eq!(error.details["blocker"]["memory"], 9000);
}

#[test]
fn daemon_exec_request_failed_error_surfaces_io_error_cause_from_details() {
    // `internal.io_error` always carries the literal message "IO error"; the
    // real OS error and failing operation live only in `details` (the daemon's
    // `error_response` body). The controller must not reduce it to "IO error".
    let envelope = DaemonEnvelope {
        success: false,
        data: None,
        error: Some(serde_json::json!({
            "error": "internal.io_error",
            "message": "IO error",
            "details": {
                "error": "No such file or directory (os error 2)",
                "context": "read /home/lab/.config/homeboy/secrets/pi-openai-access"
            },
            "hints": []
        })),
    };
    let err = daemon_exec_request_failed_error("lab", 500, &envelope);
    assert!(
        err.message.contains("internal.io_error: IO error"),
        "{}",
        err.message
    );
    assert!(
        err.message
            .contains("No such file or directory (os error 2)"),
        "{}",
        err.message
    );
    assert!(
        err.message
            .contains("read /home/lab/.config/homeboy/secrets/pi-openai-access"),
        "{}",
        err.message
    );
}

#[test]
fn daemon_exec_request_failed_error_bounds_and_ignores_non_text_details() {
    let long = "x".repeat(5_000);
    let bounded = daemon_exec_request_failed_error(
        "lab",
        500,
        &DaemonEnvelope {
            success: false,
            data: None,
            error: Some(serde_json::json!({
                "error": "internal.io_error",
                "message": "IO error",
                "details": { "error": long }
            })),
        },
    );
    assert!(
        bounded.message.chars().count() < 1_000,
        "detail must be bounded"
    );
    assert!(bounded.message.ends_with("…)"), "{}", bounded.message);

    let structured = daemon_exec_request_failed_error(
        "lab",
        400,
        &DaemonEnvelope {
            success: false,
            data: None,
            error: Some(serde_json::json!({
                "error": "validation.invalid_argument",
                "message": "bad cwd",
                "details": { "field": "cwd", "id": 7 }
            })),
        },
    );
    assert_eq!(
        structured.message,
        "daemon exec request failed: validation.invalid_argument: bad cwd"
    );
}

#[test]
fn terminal_lab_result_transport_error_preserves_recovery_ids() {
    let runner = ssh_runner();
    let job_id =
        uuid::Uuid::parse_str("94cd841d-47f8-41c5-be42-88510314c513").expect("issue job id");
    let job = Job {
        id: job_id,
        operation: "runner.exec".to_string(),
        status: JobStatus::Succeeded,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_001_000,
        started_at_ms: Some(1_700_000_000_000),
        finished_at_ms: Some(1_700_000_001_000),
        event_count: 1,
        source_snapshot: None,
        path_materialization_plan: None,
        stale_reason: None,
        daemon_lease_id: None,
        target_runner_id: None,
        target_project_id: None,
        claim_id: None,
        claimed_by_runner_id: None,
        claimed_at_ms: None,
        claim_expires_at_ms: None,
        artifacts: Vec::new(),
        runner_job_projection: None,
    };
    let source = Error::internal_json(
        "error decoding response body",
        Some("parse daemon response".to_string()),
    );

    let err = lab_terminal_result_transport_error(
        &runner,
        "/srv/homeboy/a8c-intelligence",
        &[
            "homeboy".to_string(),
            "refactor".to_string(),
            "--from".to_string(),
            "lint".to_string(),
            "--write".to_string(),
            "a8c-intelligence".to_string(),
        ],
        &job,
        source,
    );

    let run_id = format!("runner-exec-refactor-lab-{job_id}");
    assert_eq!(err.code, ErrorCode::RunnerLabTransportFailure);
    assert!(err.message.contains("Lab transport/reporting failure"));
    assert!(err.message.contains("not a remote command failure"));
    assert_eq!(err.details["runner_id"], "lab");
    assert_eq!(err.details["job_id"], job_id.to_string());
    assert_eq!(err.details["persisted_run_id"], run_id);
    assert_eq!(err.details["source"]["context"], "parse daemon response");
    let hints = err
        .hints
        .iter()
        .map(|hint| hint.message.as_str())
        .collect::<Vec<_>>();
    assert!(hints
        .iter()
        .any(|hint| hint.contains(&format!("homeboy runs show {run_id}"))));
    assert!(hints
        .iter()
        .any(|hint| hint.contains(&format!("homeboy runs evidence {run_id}"))));
    assert!(hints
        .iter()
        .any(|hint| hint.contains(&format!("homeboy runs artifacts {run_id}"))));
    assert!(hints
        .iter()
        .any(|hint| hint.contains(&format!("homeboy runner job logs lab {job_id}"))));
    // The remote job succeeded; this is a transport/reporting failure, so the
    // guidance steers toward recovering persisted evidence rather than forcing
    // a local rerun (no `--placement local` remediation).
    assert!(err
        .message
        .contains("Lab transport/reporting failure, not a remote command failure"));
    assert!(hints
        .iter()
        .any(|hint| hint.contains("instead of forcing local execution")));
}

#[test]
fn daemon_polling_error_for_known_job_is_recoverable_runner_disconnect() {
    let job_id = "8ae584d4-3395-4b76-8e83-14f2e8c4c1eb";
    let source = crate::daemon_http_get::daemon_transport_error(
        crate::daemon_http_get::DaemonHttpErrorKind::Connect,
        &format!("/jobs/{job_id}"),
        None,
        "runner endpoint unavailable",
        "connection refused",
    );

    let err = daemon_job_context_error("lab", job_id, None, source);

    assert_eq!(err.code, ErrorCode::RunnerControllerDisconnected);
    assert_eq!(err.retryable, Some(true));
    assert!(err
        .message
        .contains("Lost contact with runner `lab` daemon"));
    assert!(!err.message.contains("internal.unexpected"));
    assert_eq!(err.details["status"], "recoverable_followup_required");
    assert_eq!(err.details["runner_id"], "lab");
    assert_eq!(err.details["job_id"], job_id);
    assert_eq!(err.details["source"]["code"], "internal.unexpected");
    assert_eq!(
        err.details["recovery"]["job_logs"],
        format!("homeboy runner job logs lab {job_id} --follow")
    );
    assert_eq!(
        err.details["recovery"]["job_cancel"],
        format!("homeboy runner job cancel lab {job_id}")
    );
    assert_eq!(
        err.details["recovery"]["runner_runs_list"],
        "homeboy runner exec lab -- homeboy runs list --status running --limit 20"
    );
    let hints = err
        .hints
        .iter()
        .map(|hint| hint.message.as_str())
        .collect::<Vec<_>>();
    assert!(hints
        .iter()
        .any(|hint| hint.contains(&format!("homeboy runner job logs lab {job_id} --follow"))));
    assert!(hints
        .iter()
        .any(|hint| hint.contains(&format!("homeboy runner job cancel lab {job_id}"))));
}

#[test]
fn daemon_polling_rejects_a_response_for_a_different_job() {
    let requested_job_id = uuid::Uuid::new_v4();
    let returned_job_id = uuid::Uuid::new_v4();
    let job = Job {
        id: returned_job_id,
        operation: "runner.exec".to_string(),
        status: JobStatus::Running,
        created_at_ms: 0,
        updated_at_ms: 0,
        started_at_ms: None,
        finished_at_ms: None,
        event_count: 0,
        source_snapshot: None,
        path_materialization_plan: None,
        stale_reason: None,
        daemon_lease_id: None,
        target_runner_id: None,
        target_project_id: None,
        claim_id: None,
        claimed_by_runner_id: None,
        claimed_at_ms: None,
        claim_expires_at_ms: None,
        artifacts: Vec::new(),
        runner_job_projection: None,
    };

    let err =
        super::super::daemon::validate_daemon_job_identity(&requested_job_id.to_string(), &job)
            .expect_err("mismatched daemon response must not replace the tracked job");

    assert_eq!(
        err.details["requested_job_id"],
        requested_job_id.to_string()
    );
    assert_eq!(err.details["returned_job_id"], returned_job_id.to_string());
}

#[test]
fn older_build_live_job_completion_is_accepted_after_controller_upgrade() {
    use homeboy_lab_contract::*;
    let runtime = |build: &str| LabRuntimeIdentity {
        build_identity: build.into(),
        lab_contract_version: Some(LAB_CONTRACT_VERSION),
        source_revision: build.into(),
        clean: true,
    };
    let admission = negotiate_lab_capability_handshake(&LabCapabilityHandshake {
        controller: runtime("homeboy new+controller"),
        runner_command: runtime("homeboy new+command"),
        daemon: runtime("homeboy old+admitting-daemon"),
        required_capabilities: required_lab_handoff_capabilities(),
        runner_command_capabilities: required_lab_handoff_capabilities(),
        daemon_capabilities: required_lab_handoff_capabilities(),
        ancestry: LabRuntimeAncestry::Unknown,
    });
    assert!(admission.compatible, "{admission:?}");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let mut job = running_job();
    job.status = JobStatus::Succeeded;
    let server = serve_one_job_poll(listener, job.clone());
    let client = Client::builder().no_proxy().build().unwrap();
    let (completed, observed_endpoint) = fetch_daemon_job_resilient_with_endpoint_reload(
        &client,
        &endpoint,
        &job.id.to_string(),
        || panic!("an admitted job must stay on its original daemon"),
    )
    .expect("accept older daemon completion");
    assert_eq!(completed.status, JobStatus::Succeeded);
    assert_eq!(completed.id, job.id);
    assert_eq!(observed_endpoint, endpoint);
    server.join().unwrap();
}

#[test]
fn daemon_polling_reloads_a_refreshed_session_endpoint() {
    let unavailable = std::net::TcpListener::bind("127.0.0.1:0").expect("unavailable listener");
    let stale_endpoint = format!("http://{}", unavailable.local_addr().expect("address"));
    drop(unavailable);

    let job = running_job();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("refreshed listener");
    let refreshed_endpoint = format!("http://{}", listener.local_addr().expect("address"));
    let job_id = job.id.to_string();
    let server_job = job.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("poll request");
        let mut request = [0; 4096];
        let read = std::io::Read::read(&mut stream, &mut request).expect("read request");
        assert!(std::str::from_utf8(&request[..read])
            .expect("request text")
            .starts_with(&format!("GET /jobs/{} HTTP/1.1", server_job.id)));
        let body = serde_json::json!({
            "success": true,
            "data": { "body": { "job": server_job } },
        })
        .to_string();
        std::io::Write::write_all(
            &mut stream,
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            )
            .as_bytes(),
        )
        .expect("write response");
    });
    let client = Client::builder().no_proxy().build().expect("client");
    let reloads = std::sync::atomic::AtomicUsize::new(0);

    let (fetched, endpoint) =
        fetch_daemon_job_resilient_with_endpoint_reload(&client, &stale_endpoint, &job_id, || {
            reloads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(refreshed_endpoint.clone()))
        })
        .expect("poll through refreshed endpoint");

    assert_eq!(fetched.id, job.id);
    assert_eq!(endpoint, refreshed_endpoint);
    assert_eq!(reloads.load(std::sync::atomic::Ordering::SeqCst), 1);
    server.join().expect("server");
}

fn serve_one_job_poll(listener: std::net::TcpListener, job: Job) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("poll request");
        let mut request = [0; 4096];
        let _ = std::io::Read::read(&mut stream, &mut request).expect("read request");
        let body = serde_json::json!({
            "success": true,
            "data": { "body": { "job": job } },
        })
        .to_string();
        std::io::Write::write_all(
            &mut stream,
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            )
            .as_bytes(),
        )
        .expect("write response");
    })
}

fn closed_endpoint() -> String {
    let unavailable = std::net::TcpListener::bind("127.0.0.1:0").expect("unavailable listener");
    let endpoint = format!("http://{}", unavailable.local_addr().expect("address"));
    drop(unavailable);
    endpoint
}

#[test]
fn daemon_polling_keeps_its_grace_window_when_a_reattach_cannot_reach_the_daemon_yet() {
    let stale_endpoint = closed_endpoint();
    let job = running_job();
    let job_id = job.id.to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("refreshed listener");
    let refreshed_endpoint = format!("http://{}", listener.local_addr().expect("address"));
    let server = serve_one_job_poll(listener, job.clone());
    let client = Client::builder().no_proxy().build().expect("client");
    let reloads = std::sync::atomic::AtomicUsize::new(0);

    let (fetched, endpoint) =
        fetch_daemon_job_resilient_with_endpoint_reload(&client, &stale_endpoint, &job_id, || {
            if reloads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                // The Lab daemon is briefly unreachable while the tunnel is
                // re-established: the first reattach fails at transport level.
                return Err(crate::daemon_http_get::daemon_transport_error(
                    crate::daemon_http_get::DaemonHttpErrorKind::Connect,
                    "/health",
                    None,
                    "reattach runner `lab` job-owning daemon",
                    "remote daemon health endpoint failed after 4 bounded requests",
                ));
            }
            Ok(Some(refreshed_endpoint.clone()))
        })
        .expect("a transient reattach failure must not end the poll grace window");

    assert_eq!(fetched.id, job.id);
    assert_eq!(endpoint, refreshed_endpoint);
    assert_eq!(reloads.load(std::sync::atomic::Ordering::SeqCst), 2);
    server.join().expect("server");
}

#[test]
fn daemon_polling_keeps_its_grace_window_when_a_reattach_waits_out_a_contended_runner_state_lock() {
    let stale_endpoint = closed_endpoint();
    let job = running_job();
    let job_id = job.id.to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("refreshed listener");
    let refreshed_endpoint = format!("http://{}", listener.local_addr().expect("address"));
    let server = serve_one_job_poll(listener, job.clone());
    let client = Client::builder().no_proxy().build().expect("client");
    let reloads = std::sync::atomic::AtomicUsize::new(0);

    let (fetched, endpoint) =
        fetch_daemon_job_resilient_with_endpoint_reload(&client, &stale_endpoint, &job_id, || {
            if reloads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                // Concurrent Cooks hold the runner state lock; the reattach
                // times out waiting for it (retryable).
                let mut error = Error::internal_io(
                    "timed out after 30000ms waiting for runner state lock",
                    Some("lock runner state".to_string()),
                );
                error.details = serde_json::json!({ "kind": "runner_state_lock_timeout" });
                error.retryable = Some(true);
                return Err(error);
            }
            Ok(Some(refreshed_endpoint.clone()))
        })
        .expect("a contended controller lock must not end the poll grace window");

    assert_eq!(fetched.id, job.id);
    assert_eq!(endpoint, refreshed_endpoint);
    assert_eq!(reloads.load(std::sync::atomic::Ordering::SeqCst), 2);
    server.join().expect("server");
}

#[test]
fn daemon_polling_retries_a_request_the_daemon_dropped_without_responding() {
    // A pooled connection the daemon closes mid-request fails `send()` with no
    // response. That is a lost transport, not an authoritative answer, so the
    // poll retries it inside its grace window instead of ending the Cook.
    let job = running_job();
    let job_id = job.id.to_string();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let endpoint = format!("http://{}", listener.local_addr().expect("address"));
    let server = std::thread::spawn(move || {
        let (mut dropped, _) = listener.accept().expect("dropped request");
        let mut request = [0; 4096];
        let _ = std::io::Read::read(&mut dropped, &mut request).expect("read request");
        drop(dropped);
        serve_one_job_poll(listener, job)
            .join()
            .expect("served poll");
    });
    let client = Client::builder().no_proxy().build().expect("client");

    let (fetched, _) =
        fetch_daemon_job_resilient_with_endpoint_reload(&client, &endpoint, &job_id, || Ok(None))
            .expect("a dropped request must not end the poll grace window");

    assert_eq!(fetched.id.to_string(), job_id);
    server.join().expect("server");
}

#[test]
fn daemon_polling_returns_an_authoritative_reattach_refusal_immediately() {
    let stale_endpoint = closed_endpoint();
    let job_id = running_job().id.to_string();
    let client = Client::builder().no_proxy().build().expect("client");
    let reloads = std::sync::atomic::AtomicUsize::new(0);

    let err =
        fetch_daemon_job_resilient_with_endpoint_reload(&client, &stale_endpoint, &job_id, || {
            reloads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(Error::validation_invalid_argument(
                "runner",
                "refreshed runner `lab` daemon identity `b` does not match the accepted daemon `a`",
                Some("lab".to_string()),
                None,
            ))
        })
        .expect_err("an identity refusal is authoritative");

    assert_eq!(err.code, ErrorCode::ValidationInvalidArgument);
    assert_eq!(reloads.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn authoritative_daemon_job_error_does_not_reopen_a_tunnel() {
    let error = Error::new(
        ErrorCode::InternalUnexpected,
        "daemon request failed: job not found",
        serde_json::json!({
            "http_status": 404,
            "path": "/jobs/job-42",
        }),
    );

    assert!(
        !super::super::daemon::daemon_poll_transport_was_lost(&error),
        "an authoritative daemon response must not trigger generation recovery"
    );
}

#[test]
fn daemon_exec_stale_response_error_is_actionable() {
    let err = daemon_exec_stale_response_error("lab", 200, "expected value at line 1 column 1");
    assert!(err.message.contains("unreadable exec response"));
    assert!(err
        .hints
        .iter()
        .any(|hint| hint.message.contains("homeboy runner connect lab")));
}

#[test]
fn daemon_exec_empty_envelope_over_http_is_actionable_not_null() {
    crate::test_support::with_isolated_home(|_| {
        // A stale daemon that answers `{"success": false}` with no error/data.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0; 4096];
            let _ = std::io::Read::read(&mut stream, &mut buffer).expect("read request");
            let body = serde_json::json!({ "success": false }).to_string();
            let response = format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            std::io::Write::write_all(&mut stream, response.as_bytes()).expect("write response");
        });

        let err = exec_via_daemon(
            &ssh_runner(),
            &format!("http://{addr}"),
            None,
            "/srv/homeboy/project".to_string(),
            None,
            vec!["homeboy".to_string(), "--version".to_string()],
            Default::default(),
            Default::default(),
            false,
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            false,
            false,
            true,
            true,
            None,
            None,
            false,
            None,
        )
        .expect_err("daemon exec failure");

        assert!(!err.message.contains(": null"));
        assert!(err.message.contains("no result") || err.message.contains("stale"));
        assert!(err
            .hints
            .iter()
            .any(|hint| hint.message.contains("homeboy runner connect")));
    });
}

fn running_job() -> Job {
    Job {
        id: uuid::Uuid::new_v4(),
        operation: "runner.exec".to_string(),
        status: JobStatus::Running,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_001_000,
        started_at_ms: Some(1_700_000_000_000),
        finished_at_ms: None,
        event_count: 0,
        source_snapshot: None,
        path_materialization_plan: None,
        stale_reason: None,
        daemon_lease_id: None,
        target_runner_id: None,
        target_project_id: None,
        claim_id: None,
        claimed_by_runner_id: None,
        claimed_at_ms: None,
        claim_expires_at_ms: None,
        artifacts: Vec::new(),
        runner_job_projection: None,
    }
}

#[test]
fn observation_reattaches_when_the_tunnel_dropped_before_it_started() {
    let transient = || {
        let mut error = Error::internal_io("tunnel reconnecting", None);
        error.retryable = Some(true);
        error
    };
    let refused = || Error::validation_invalid_argument("runner", "identity mismatch", None, None);
    // (connected endpoint, reattach results in order, expected endpoint or error code)
    let cases: Vec<(
        Option<&str>,
        Vec<Result<Option<String>>>,
        std::result::Result<&str, ErrorCode>,
    )> = vec![
        (Some("http://connected"), vec![], Ok("http://connected")),
        (
            None,
            vec![Err(transient()), Ok(Some("http://reattached".to_string()))],
            Ok("http://reattached"),
        ),
        (
            None,
            vec![Err(refused())],
            Err(ErrorCode::ValidationInvalidArgument),
        ),
        (None, vec![Ok(None)], Err(ErrorCode::InternalUnexpected)),
    ];
    for (connected, reloads, expected) in cases {
        let reloads = std::sync::Mutex::new(reloads.into_iter());
        let result = initial_observation_endpoint(
            "lab",
            "job",
            &|| false,
            || Ok(connected.map(str::to_string)),
            || {
                reloads
                    .lock()
                    .unwrap()
                    .next()
                    .expect("unexpected extra reattach")
            },
        );
        match expected {
            Ok(endpoint) => assert_eq!(result.expect("endpoint"), endpoint),
            Err(code) => assert_eq!(result.expect_err("refusal").code, code),
        }
    }
}
