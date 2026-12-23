use super::*;

#[test]
fn apply_patch_step_accepts_noop_mutation_return() {
    let plan = base_lab_plan(Some(&portable_lab_command("review lint")));

    let plan = with_lab_apply_patch_step(plan, None);

    let step = plan
        .steps
        .iter()
        .find(|step| step.id == "lab.apply_patch")
        .expect("apply patch step");
    assert_eq!(step.status, PlanStepStatus::Success);
    assert_eq!(step.inputs["apply"]["applied"], serde_json::json!(false));
    assert_eq!(
        step.inputs["apply"]["reason"],
        serde_json::json!("no_patch")
    );
}

#[test]
fn lost_exec_response_reconciles_the_single_accepted_durable_job() {
    crate::test_support::with_isolated_home(|_| {
        let run_id = "cook-8525-attempt-1";
        homeboy_agents::agent_task_lifecycle::record_lab_offload_phase(
            run_id,
            "homeboy-lab",
            "dispatching",
            None,
            None,
            None,
            None,
        )
        .expect("record controller proxy before daemon acceptance");
        let mut status = connected_status("homeboy-lab");
        status
            .session
            .as_mut()
            .expect("connected session")
            .remote_daemon_lease_id = Some("generation-8525".to_string());
        status.active_runner_jobs.push(crate::RunnerJob {
            runner_id: "homeboy-lab".to_string(),
            job_id: "job-8525".to_string(),
            operation: "runner.exec".to_string(),
            status: homeboy_core::api_jobs::JobStatus::Running,
            command: "homeboy agent-task cook".to_string(),
            cwd: Some("/runner/workspace".to_string()),
            source: "runner-daemon".to_string(),
            lifecycle_owner: crate::RunnerLifecycleOwner::Controller,
            lifecycle: None,
            started_at_ms: Some(1),
            updated_at_ms: Some(1),
            elapsed_ms: Some(1),
            heartbeat_age_ms: Some(1),
            claim: Default::default(),
            claim_expires_in_ms: None,
            durable_run_id: Some(run_id.to_string()),
            stale_reason: None,
            artifact_refs: Vec::new(),
        });

        let response_error = Error::internal_unexpected("/exec response connection reset");
        let job = accepted_runner_job_id_with("homeboy-lab", run_id, || Ok(status))
            .expect("reconcile exactly one accepted daemon job");
        assert_eq!(job.id, "job-8525");
        assert_eq!(job.daemon_generation.as_deref(), Some("generation-8525"));
        let outcome = in_flight_daemon_disconnect_outcome(
            base_lab_plan(Some(&portable_lab_command("agent-task cook"))),
            "homeboy-lab",
            &job.id,
            run_id,
            "/runner/workspace",
            &[
                "homeboy".to_string(),
                "agent-task".to_string(),
                "cook".to_string(),
            ],
            "daemon accepted the durable job before the exec response was lost",
            &response_error,
        )
        .expect("accepted job must become an in-flight outcome");

        assert!(matches!(outcome, LabOffloadOutcome::InFlight { .. }));
        let record = homeboy_agents::agent_task_lifecycle::reconcile_status(run_id)
            .expect("controller record");
        assert_eq!(
            record.state(),
            homeboy_lifecycle_contract::RunExecutionState::Running
        );
        assert_eq!(record.runner_job_id(), Some("job-8525"));
        assert!(record.runner_phase().pre_execution_failure.is_none());
    });
}

#[test]
fn lab_remote_dispatch_preflight_requires_configured_homeboy_path() {
    let runner = crate::Runner {
        id: "lab-default".to_string(),
        kind: crate::RunnerKind::Ssh,
        server_id: Some("lab-default".to_string()),
        workspace_root: Some("/srv/homeboy".to_string()),
        settings: homeboy_core::server::RunnerSettings::default(),
        env: Default::default(),
        secret_env: Default::default(),
        resources: Default::default(),
        policy: Default::default(),
    };

    let err = crate::remote_runner_homeboy_path(&runner, "Lab offload preflight")
        .expect_err("missing remote homeboy_path fails before dispatch");

    assert_eq!(err.code.as_str(), "validation.invalid_argument");
    assert!(err.message.contains("refusing to use bare `homeboy`"));
    assert!(err.details["tried"]
        .as_array()
        .expect("tried hints")
        .iter()
        .any(|hint| hint
            .as_str()
            .is_some_and(|hint| hint.contains("explicit remote Homeboy binary path"))));
}

fn failed_exec_output(argv: &[&str], exit_code: i32, stderr: &str) -> RunnerExecOutput {
    RunnerExecOutput {
        variant: "exec",
        command: "runner.exec",
        runner_id: "lab-default".to_string(),
        dry_run: false,
        mode: RunnerTransport::Daemon,
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
        remote_cwd: "/srv/homeboy/_lab_workspaces/sample-plugin-code".to_string(),
        exit_code,
        stdout: String::new(),
        stderr: stderr.to_string(),
        source_snapshot: None,
        job: None,
        runner_job: None,
        job_id: Some("job-123".to_string()),
        job_events: None,
        mirror_run_id: Some("runner-exec-lab-default-job-123".to_string()),
        patch: None,
        mutation_artifacts: None,
        artifacts: Vec::new(),
        promoted_outputs: Vec::new(),
        structured_summaries: Vec::new(),
        metrics: None,
        capture: None,
        execution_record: None,
        runner_result: None,
        handoff: None,
        diagnostics: None,
    }
}

#[test]
fn lab_offload_failure_summary_projects_runner_structured_error() {
    let mut contract_field = failed_exec_output(&["homeboy", "test"], 2, "");
    contract_field.stdout = r#"{"success":false,"error":{"code":"validation.invalid_argument","message":"Missing required field: cwd","details":{"field":"cwd"}}}"#.to_string();
    let mut stderr = String::new();
    append_runner_failure_context_summary(&mut stderr, &contract_field);
    for expected in [
        "command `homeboy test`",
        "runner job `job-123`",
        "persisted run `runner-exec-lab-default-job-123`",
        "contract field: `cwd`",
        "Missing required field: cwd",
    ] {
        assert!(stderr.contains(expected), "missing {expected}: {stderr}");
    }

    let rig_not_found = failed_exec_output(
        &["homeboy", "rig", "up", "missing"],
        1,
        r#"{"success":false,"error":{"code":"rig.not_found","message":"Rig not found","details":{"rig":"missing"}}}"#,
    );
    let mut stderr = String::new();
    append_runner_failure_context_summary(&mut stderr, &rig_not_found);
    for expected in [
        "structured error: `rig.not_found`",
        "reason: Rig not found",
        "details: {\"rig\":\"missing\"}",
        "homeboy runner exec lab-default -- homeboy rig list",
    ] {
        assert!(stderr.contains(expected), "missing {expected}: {stderr}");
    }
    assert!(!stderr.contains("contract field"));
}

#[test]
fn lab_offload_failure_summary_renders_copyable_redacted_shell_command() {
    let output = failed_exec_output(
        &[
            "homeboy",
            "agent-task",
            "run",
            "#8949",
            "path with spaces",
            "O'Brien",
            "$HOME/work",
            "--provider-auth-token",
            "secret-value",
        ],
        2,
        "runner failed",
    );
    let mut stderr = String::new();
    append_runner_failure_context_summary(&mut stderr, &output);

    assert!(stderr.contains("'#8949' 'path with spaces' 'O'\\''Brien' '$HOME/work'"));
    assert!(stderr.contains("--provider-auth-token '[REDACTED]'"));
    assert!(!stderr.contains("secret-value"));
}

#[test]
fn lab_offload_failure_summary_never_reports_the_unknown_contract_field_sentinel() {
    let cases = [
        (
            "file does not exist: /srv/static-site-importer/static-site-importer.php",
            None,
        ),
        (
            "unknown field `failure_context`, expected `schema` or `status`",
            Some("contract field: `failure_context`"),
        ),
    ];
    for (problem, contract_field) in cases {
        let error = serde_json::json!({
            "success": false,
            "error": {
                "code": "validation.invalid_argument",
                "message": format!("Invalid argument 'unknown contract field': {problem}"),
                "details": { "field": "unknown contract field", "problem": problem }
            }
        });
        let output = failed_exec_output(&["homeboy", "test"], 2, &error.to_string());
        let mut stderr = String::new();
        append_runner_failure_context_summary(&mut stderr, &output);

        assert!(stderr.contains(problem), "{stderr}");
        assert!(!stderr.contains("unknown contract field"), "{stderr}");
        match contract_field {
            Some(field) => assert!(stderr.contains(field), "{stderr}"),
            None => assert!(!stderr.contains("contract field"), "{stderr}"),
        }
    }
}

#[test]
fn missing_mutation_patch_error_points_to_runner_evidence_and_retry() {
    let argv = ["homeboy", "review", "lint", "sample-plugin-code", "--fix"];
    let exec_output = failed_exec_output(&argv, 0, "");

    let err = missing_mutation_patch_error(&argv.map(str::to_string), Some("--fix"), &exec_output);

    assert!(err.message.contains("returned no source-tree patch"));
    assert_eq!(err.details["job_id"], "job-123");
    let hints = err
        .hints
        .iter()
        .map(|hint| hint.message.as_str())
        .collect::<Vec<_>>();
    for expected in [
        "homeboy runs show runner-exec-lab-default-job-123",
        "homeboy runs artifacts runner-exec-lab-default-job-123",
        "homeboy review lint sample-plugin-code --fix",
    ] {
        assert!(
            hints.iter().any(|hint| hint.contains(expected)),
            "missing {expected}: {hints:?}"
        );
    }
}

#[test]
fn default_runner_missing_capabilities_fails_without_local_fallback_opt_in() {
    let plan = base_lab_plan(Some(&portable_lab_command("trace")));
    let selection = LabRunnerSelection {
        runner_id: "homeboy-lab".to_string(),
        source: LabRunnerSelectionSource::Default,
        mode: RunnerTunnelMode::DirectSsh,
    };
    let status = connected_status("homeboy-lab");

    let observation = OffloadObservation::start();
    let request = LabOffloadRequest::for_test(&[]);
    let result = automatic_capability_fallback_or_error(
        &request,
        plan,
        &selection,
        &status,
        "Runner 'homeboy-lab' is missing required capability parity for `trace`: tools: playwright."
            .to_string(),
        vec!["Install Playwright and browser binaries on the runner.".to_string()],
        &test_placement_decision(
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
            Some("homeboy-lab"),
        ),
        &observation,
    );

    let Err(err) = result else {
        panic!("expected selected default runner to fail fast");
    };
    assert_eq!(err.code.as_str(), "validation.invalid_argument");
    assert!(err.message.contains("missing required capability parity"));
    assert!(err.message.contains("playwright"));
    assert_eq!(err.details["id"], "homeboy-lab");
    let tried = err.details["tried"].as_array().expect("tried");
    assert!(tried.iter().any(|hint| hint
        .as_str()
        .is_some_and(|hint| hint.contains("--placement lab-or-local"))));
}

#[test]
fn capability_fallback_with_opt_in_runs_locally_and_persists_the_outcome() {
    crate::test_support::with_isolated_home(|_| {
        let decision = homeboy_lab_contract::ExecutionPlacementDecision::new(
            "test",
            "1",
            homeboy_lab_contract::ExecutionPlacementIdentity {
                repository: "test".to_string(),
                workspace: "test".to_string(),
                task: "test".to_string(),
                candidate: None,
                base: None,
            },
            homeboy_lab_contract::Placement::Auto,
            homeboy_lab_contract::ExecutionPlacementRequirement::Either,
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
            Some(homeboy_lab_contract::ExecutionPlacementRunnerSelection {
                runner_id: "homeboy-lab".to_string(),
                source: homeboy_lab_contract::RunnerSelectionSource::Policy,
            }),
            homeboy_lab_contract::ExecutionPlacementFallback {
                local_allowed: true,
                reason: None,
            },
            homeboy_lab_contract::ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        );
        let durable_plan = homeboy_agents::agent_task_scheduler::AgentTaskPlan::new(
            "capability-fallback",
            Vec::new(),
        );
        homeboy_agents::agent_task_lifecycle::submit_plan(&durable_plan, Some("fallback-run"))
            .expect("persist durable run");
        let mut request = LabOffloadRequest::for_test(&[]);
        request.placement_decision = decision.clone();
        request.placement_outcome_target = Some(
            homeboy_core::lab_routing::ExecutionPlacementOutcomeTarget::AgentTaskLifecycle {
                run_id: "fallback-run",
            },
        );

        let outcome = automatic_capability_fallback_or_error(
            &request,
            base_lab_plan(Some(&portable_lab_command("trace"))),
            &LabRunnerSelection {
                runner_id: "homeboy-lab".to_string(),
                source: LabRunnerSelectionSource::Default,
                mode: RunnerTunnelMode::DirectSsh,
            },
            &connected_status("homeboy-lab"),
            "runner capability preflight failed".to_string(),
            Vec::new(),
            &decision,
            &OffloadObservation::start(),
        )
        .expect("explicit fallback opt-in allows a local run");

        let LabOffloadOutcome::RunLocal {
            refusal,
            messages,
            metadata,
            ..
        } = outcome
        else {
            panic!("expected local fallback");
        };
        assert!(!refusal.transient);
        assert_eq!(refusal.reason, "runner capability preflight failed");
        assert!(messages[0].contains("running locally"));
        assert_eq!(metadata.expect("metadata")["status"], "fallback");
        let record = homeboy_agents::agent_task_lifecycle::reconcile_status("fallback-run")
            .expect("durable fallback run");
        assert_eq!(
            record
                .execution_placement_outcome()
                .map(|outcome| outcome.effective),
            Some(homeboy_lab_contract::EffectiveExecutionPlacement::Local)
        );
        assert_eq!(
            record
                .execution_placement_outcome()
                .map(|outcome| &outcome.decision_id),
            Some(&decision.decision_id)
        );
    });
}

#[test]
fn local_outcome_without_an_agent_task_target_does_not_read_an_observation_id_as_a_lifecycle_record(
) {
    let mut request = LabOffloadRequest::for_test(&[]);
    request.placement_decision = homeboy_lab_contract::ExecutionPlacementDecision::new(
        "test",
        "1",
        homeboy_lab_contract::ExecutionPlacementIdentity {
            repository: "test".to_string(),
            workspace: "test".to_string(),
            task: "trace".to_string(),
            candidate: None,
            base: None,
        },
        homeboy_lab_contract::Placement::Auto,
        homeboy_lab_contract::ExecutionPlacementRequirement::Either,
        homeboy_lab_contract::EffectiveExecutionPlacement::Local,
        None,
        homeboy_lab_contract::ExecutionPlacementFallback {
            local_allowed: false,
            reason: None,
        },
        homeboy_lab_contract::ExecutionPlacementOverrideAuthorization {
            authorized: false,
            authority: None,
        },
    );

    record_local_outcome(&request).expect("observation-only route skips lifecycle persistence");
}

#[test]
fn timed_fallback_preserves_agent_task_target_for_the_verified_local_outcome() {
    crate::test_support::with_isolated_home(|_| {
        crate::register_runner_lab_offload_provider();
        let decision = homeboy_lab_contract::ExecutionPlacementDecision::new(
            "test",
            "1",
            homeboy_lab_contract::ExecutionPlacementIdentity {
                repository: "test".to_string(),
                workspace: "test".to_string(),
                task: "timed-fallback".to_string(),
                candidate: None,
                base: None,
            },
            homeboy_lab_contract::Placement::Auto,
            homeboy_lab_contract::ExecutionPlacementRequirement::Either,
            homeboy_lab_contract::EffectiveExecutionPlacement::Local,
            None,
            homeboy_lab_contract::ExecutionPlacementFallback {
                local_allowed: false,
                reason: None,
            },
            homeboy_lab_contract::ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        );
        let durable_plan =
            homeboy_agents::agent_task_scheduler::AgentTaskPlan::new("timed-fallback", Vec::new());
        homeboy_agents::agent_task_lifecycle::submit_plan(&durable_plan, Some("timed-fallback"))
            .expect("persist durable run");
        let args = vec!["homeboy".to_string(), "status".to_string()];

        let outcome = homeboy_core::lab_routing::dispatch_lab_offload(
            homeboy_core::lab_routing::LabRoutingRequest {
                placement_decision: decision.clone(),
                command: None,
                normalized_args: &args,
                explicit_runner: None,
                placement: homeboy_lab_contract::Placement::Auto,
                allow_local_fallback: false,
                allow_dirty_lab_workspace: false,
                skip_deps_hydration: false,
                delete_workspace_on_failure: false,
                capture_patch: false,
                mutation_flag: None,
                timeout: Some(std::time::Duration::from_secs(1)),
                placement_outcome_target: Some(
                    homeboy_core::lab_routing::ExecutionPlacementOutcomeTarget::AgentTaskLifecycle {
                        run_id: "timed-fallback",
                    },
                ),
                detach_after_handoff: false,
                output_file_requested: false,
                read_only_polling: false,
                local_output_file: None,
                durable_agent_task_plan: None,
                durable_run_id: None,
                source_path: None,
                expected_source_snapshot_identity: None,
                verified_cook_baseline: None,
                require_controller_git_bundle: false,
                job_overrides: homeboy_core::lab_offload::LabJobOverrides::default(),
            },
            None,
        )
        .expect("timed local outcome");

        assert!(matches!(
            outcome,
            homeboy_core::lab_routing::LabRouteOutcome::RunLocal(_)
        ));
        let record = homeboy_agents::agent_task_lifecycle::reconcile_status("timed-fallback")
            .expect("durable fallback run");
        assert_eq!(
            record
                .execution_placement_outcome()
                .map(|outcome| &outcome.decision_id),
            Some(&decision.decision_id)
        );
        assert_eq!(
            record
                .execution_placement_outcome()
                .map(|outcome| outcome.effective),
            Some(homeboy_lab_contract::EffectiveExecutionPlacement::Local)
        );
    });
}

#[test]
fn plan_records_skipped_auto_offload() {
    let outcome = execute_lab_offload(LabOffloadRequest {
        placement_decision: test_placement_decision(
            homeboy_lab_contract::EffectiveExecutionPlacement::Local,
            None,
        ),
        command: Some(portable_lab_command("test")),
        normalized_args: &["homeboy".to_string(), "test".to_string()],
        placement: homeboy_lab_contract::Placement::Local,
        ..LabOffloadRequest::for_test(&["homeboy".to_string(), "test".to_string()])
    })
    .expect("outcome");

    let LabOffloadOutcome::RunLocal { plan, metadata, .. } = outcome else {
        panic!("local placement should run locally");
    };
    assert_eq!(plan.kind, PlanKind::LabOffload);
    assert_eq!(plan.steps[0].id, "lab.select_runner");
    assert_eq!(plan.steps[0].status, PlanStepStatus::Skipped);
    assert_eq!(metadata.expect("metadata")["status"], "skipped");
}

fn lab_request_for<'a>(args: &'a [String], explicit_runner: bool) -> LabOffloadRequest<'a> {
    LabOffloadRequest {
        placement_decision: test_placement_decision(
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
            Some("homeboy-lab"),
        ),
        explicit_runner: explicit_runner.then_some("homeboy-lab"),
        placement: if explicit_runner {
            homeboy_lab_contract::Placement::Auto
        } else {
            homeboy_lab_contract::Placement::Lab
        },
        ..LabOffloadRequest::for_test(args)
    }
}

#[test]
fn lab_routing_refuses_commands_without_a_lab_contract() {
    for (argv, explicit_runner) in [
        (["homeboy", "project", "status"].as_slice(), false),
        (["homeboy", "unsupported-command"].as_slice(), true),
    ] {
        let args: Vec<_> = argv.iter().map(ToString::to_string).collect();
        let Err(err) = execute_lab_offload(lab_request_for(&args, explicit_runner)) else {
            panic!("{argv:?} must not run locally under Lab routing");
        };
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(
            err.message.contains(
                "--runner is only supported for commands with portable Lab offload support"
            ),
            "{argv:?}: {}",
            err.message
        );
        assert!(!err.details["tried"]
            .as_array()
            .expect("tried hints")
            .is_empty());
    }
}

#[test]
fn lab_placement_refuses_local_only_rig_install_with_actionable_boundary() {
    let reason = homeboy_core::lab_contract::RIG_SOURCE_MANAGEMENT_LAB_UNSUPPORTED_REASON;
    let outcome = execute_lab_offload(LabOffloadRequest {
        placement_decision: test_placement_decision(
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
            Some("homeboy-lab"),
        ),
        command: Some(local_only_lab_command(reason)),
        normalized_args: &[
            "homeboy".to_string(),
            "rig".to_string(),
            "install".to_string(),
            "./rig-package".to_string(),
        ],
        placement: homeboy_lab_contract::Placement::Lab,
        ..LabOffloadRequest::for_test(&[
            "homeboy".to_string(),
            "rig".to_string(),
            "install".to_string(),
            "./rig-package".to_string(),
        ])
    });

    let Err(err) = outcome else {
        panic!("rig install with Lab placement should fail before local execution");
    };
    assert_eq!(err.code.as_str(), "validation.invalid_argument");
    assert!(err.message.contains("rig install"));
    assert!(err.message.contains("not Lab-portable yet"));
    assert!(err
        .message
        .contains("homeboy rig check <rig-id> --runner <runner-id>"));
}

#[test]
fn build_lab_routing_error_gives_managed_runner_replacement() {
    let args = ["homeboy", "build", "homeboy"].map(str::to_string);
    for explicit_runner in [true, false] {
        let Err(err) = execute_lab_offload(lab_request_for(&args, explicit_runner)) else {
            panic!("build under Lab routing should fail before local execution");
        };
        assert!(err
            .message
            .contains("homeboy build is not Lab-portable yet"));
        let tried = err.details["tried"].as_array().expect("tried hints");
        for expected in [
            "homeboy runner workspace sync homeboy-lab --path <local-worktree> --mode snapshot",
            "homeboy runner exec --cwd <runner_path> homeboy-lab -- homeboy build <component>",
        ] {
            assert!(
                tried
                    .iter()
                    .any(|hint| hint.as_str().is_some_and(|hint| hint.contains(expected))),
                "missing {expected}: {tried:?}"
            );
        }
    }
}

#[test]
fn lab_stream_truncation_requires_an_out_of_band_structured_result() {
    let output = truncated_runner_exec_output();
    let err = ensure_lab_offload_streams_not_truncated(&output, false)
        .expect_err("truncated streams without structured output must be rejected");
    assert_eq!(err.code, ErrorCode::InternalUnexpected);
    assert_eq!(err.details["reason"], "output_too_large");
    assert_eq!(err.details["job_id"], "job-123");
    assert_eq!(err.details["capture"]["stdout"]["truncated"], true);

    // An output file preserves the complete result out-of-band.
    ensure_lab_offload_streams_not_truncated(&output, true)
        .expect("structured output file permits truncated streams");

    let mut fuzz_artifact = truncated_runner_exec_output();
    fuzz_artifact
        .artifacts
        .push(homeboy_core::api_jobs::JobArtifactMetadata {
            id: "024b0a9c-d639-4662-a727-a3a6a2970701".to_string(),
            name: Some("workload_result".to_string()),
            path: Some("/tmp/fuzz-results.json".to_string()),
            url: None,
            mime: Some("application/json".to_string()),
            size_bytes: Some(1234),
            sha256: None,
            metadata: None,
        });

    let runner_result = |name: &str| crate::RunnerResult {
        exit_code: 0,
        status: homeboy_core::api_jobs::JobStatus::Succeeded,
        stdout_bytes: Some(5 * 1024 * 1024),
        stderr_bytes: Some(0),
        mirror_run_id: Some("fuzz-run-123".to_string()),
        mutation_artifacts: None,
        artifact_refs: vec![crate::RunnerArtifactRef {
            artifact_id: "artifact-123".to_string(),
            name: Some(name.to_string()),
            path: Some("/tmp/artifact.json".to_string()),
            url: None,
            mime: Some("application/json".to_string()),
            size_bytes: Some(2048),
            sha256: None,
            transport: None,
        }],
    };
    let mut fuzz_ref = truncated_runner_exec_output();
    fuzz_ref.runner_result = Some(runner_result("workload_result"));

    for (label, output) in [
        ("fuzz artifact", fuzz_artifact),
        ("fuzz runner ref", fuzz_ref),
    ] {
        ensure_lab_offload_streams_not_truncated(&output, false)
            .unwrap_or_else(|err| panic!("{label} must permit truncated streams: {err:?}"));
    }

    // Any structured runner result counts as available structured output.
    let mut structured = truncated_runner_exec_output();
    structured.runner_result = Some(runner_result("report"));
    assert!(lab_offload_structured_result_available(&structured, None));
}

#[test]
fn lab_structured_output_never_dirties_the_synced_checkout() {
    // #6219: structured output lives in a Homeboy-owned sibling directory,
    // never inside the synced git checkout.
    let checkout = "/srv/runner/workspaces/homeboy-core";
    for input in [checkout, "/srv/runner/workspaces/homeboy-core/"] {
        assert_eq!(
            homeboy_lab_contract::lab_workspace_artifact_dir(input),
            "/srv/runner/workspaces/homeboy-core-homeboy-artifacts"
        );
    }
    let output_file = remote_lab_output_file(checkout);
    assert!(
        output_file.starts_with(&format!("{checkout}-homeboy-artifacts/")),
        "{output_file}"
    );
    assert!(output_file.ends_with(".json"));

    // Runner-resident output stays inside the runner workspace root.
    let resident = remote_runner_resident_lab_output_file("/srv/runner/workspaces");
    assert!(
        resident.starts_with("/srv/runner/workspaces/.homeboy-artifacts/"),
        "{resident}"
    );
    assert!(resident.ends_with(".json"));
}

#[test]
fn lab_cannot_proceed_error_names_runner_workspace_ref_dependency_and_fix_command() {
    // A bare dependency-resolution failure as it surfaces today, before
    // orchestration context is woven in.
    let bare = Error::validation_invalid_argument(
        "dependency",
        "Could not resolve dependency checkout",
        Some("sample-dependency".to_string()),
        None,
    );

    let mut context = LabOrchestrationContext::for_runner_workspace(
        "homeboy-lab",
        "/Users/dev/Developer/sample-project",
    )
    .with_ref_base(Some("origin/main".to_string()));
    context.dependency = Some("sample-dependency".to_string());

    let enriched = enrich_lab_cannot_proceed_error(bare, &context);
    // Re-enriching the same error must not duplicate context or fix hints.
    let hint_count = enriched.hints.len();
    let enriched = enrich_lab_cannot_proceed_error(enriched, &context);
    assert_eq!(enriched.hints.len(), hint_count);

    // Structured context for machine consumers.
    let ctx = &enriched.details["lab_orchestration_context"];
    assert_eq!(ctx["runner_id"], "homeboy-lab");
    assert_eq!(ctx["workspace_path"], "/Users/dev/Developer/sample-project");
    assert_eq!(ctx["ref_base"], "origin/main");
    assert_eq!(ctx["dependency"], "sample-dependency");

    // Operator-facing hints name each known fact plus a Homeboy fix command.
    let hints = enriched
        .hints
        .iter()
        .map(|hint| hint.message.as_str())
        .collect::<Vec<_>>();
    assert!(
        hints.iter().any(|hint| hint.contains("homeboy-lab")),
        "missing selected runner: {hints:?}"
    );
    assert!(
        hints
            .iter()
            .any(|hint| hint.contains("/Users/dev/Developer/sample-project")),
        "missing workspace path: {hints:?}"
    );
    assert!(
        hints.iter().any(|hint| hint.contains("origin/main")),
        "missing ref/base: {hints:?}"
    );
    assert!(
        hints.iter().any(|hint| hint.contains("sample-dependency")),
        "missing dependency: {hints:?}"
    );
    assert!(
        hints
            .iter()
            .any(|hint| hint.contains("homeboy runner status homeboy-lab")
                && hint.contains("homeboy component deps install")),
        "missing concrete Homeboy fix command: {hints:?}"
    );
}
