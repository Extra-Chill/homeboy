#![cfg(test)]

use super::*;
use homeboy::agents::agent_task::WorkspaceEvidence;

#[test]
fn runner_readiness_query_dispatches_once_to_selected_runner_without_global_flags() {
    let args = [
        "homeboy",
        "--runner",
        "runner-a",
        "--runner-env",
        "TOKEN=secret-value",
        "--output",
        "/tmp/result.json",
        "agent-task",
        "providers",
        "--backend",
        "pi",
        "--model",
        "model-a",
        "--validate-readiness",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    assert!(is_provider_readiness_query(&args));
    assert_eq!(
        runner_provider_query_command(&args),
        [
            "homeboy",
            "agent-task",
            "providers",
            "--backend",
            "pi",
            "--model",
            "model-a",
            "--validate-readiness"
        ]
    );
    let forwarded = runner_provider_query_command(&args).join(" ");
    assert!(!forwarded.contains("TOKEN"));
    assert!(!forwarded.contains("secret-value"));
}

#[test]
fn only_durable_agent_task_handoffs_target_a_lifecycle_record() {
    assert!(placement_outcome_target(None, None).is_none());
    assert_eq!(
        placement_outcome_target(Some("durable-run"), None),
        Some(ExecutionPlacementOutcomeTarget::AgentTaskLifecycle {
            run_id: "durable-run"
        })
    );
}

#[test]
fn detached_planless_handoff_persists_explicit_bench_label_idempotently() {
    let label = "ssi-fixture-37-20260727-runtime-fixed";
    for args in [
        vec![
            "homeboy", "workload", "run", "--kind", "bench", "--run-id", label,
        ],
        vec![
            "homeboy",
            "workload",
            "run",
            "--kind",
            "bench",
            "--run-id=ssi-fixture-37-20260727-runtime-fixed",
        ],
    ] {
        crate::test_support::with_isolated_home(|_| {
            let args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
            let source = tempfile::tempdir().expect("source workspace");
            let decision = fixture_preflight_decision(
                &Cli::parse_from(["homeboy", "project", "status"]),
                Some("homeboy-lab"),
                "bench",
                Some(source.path()),
            )
            .expect("placement decision");
            let command = lab_offload_command(
                &Cli::parse_from(["homeboy", "workload", "run", "--kind", "bench"]).command,
            )
            .expect("bench contract")
            .expect("portable bench");
            let handoff = materialize_generic_detached_lab_handoff(
                &args,
                source.path(),
                &command,
                decision.clone(),
            )
            .expect("persist detached bench handoff");
            let replayed = materialize_generic_detached_lab_handoff(
                &args,
                source.path(),
                &command,
                decision.clone(),
            )
            .expect("replayed handoff");

            assert_eq!(handoff.run_id, label);
            assert_eq!(replayed.run_id, handoff.run_id);
            assert_eq!(replayed.plan.plan_id, handoff.plan.plan_id);
            let record = agent_task_lifecycle::reconcile_status(&handoff.run_id)
                .expect("interrupted caller leaves a discoverable run");
            assert!(!record.state().is_terminal());
            assert_eq!(record.plan_id, handoff.plan.plan_id);
            assert_eq!(record.execution_placement_decision(), Some(&decision));
        });
    }
}

#[test]
fn failed_detached_bench_retry_replays_the_persisted_workspace_and_inputs() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source workspace");
        git_init(source.path());
        let original = [
            "homeboy",
            "--placement",
            "lab",
            "workload",
            "run",
            "--kind",
            "bench",
            "blocks-engine",
            "--run-id",
            "bench-pre-provider-failure",
            "--rig",
            "ssi-fixtures",
            "--extension",
            "blocks-engine=refs/pull/748/head",
            "--setting-json",
            "fixture={\"id\":37}",
        ];
        let cli = Cli::parse_from(original);
        let args = original
            .iter()
            .map(|arg| (*arg).to_string())
            .collect::<Vec<_>>();
        let command = lab_offload_command(&cli.command)
            .expect("bench contract")
            .expect("portable bench");
        let decision =
            fixture_preflight_decision(&cli, Some("homeboy-lab"), "bench", Some(source.path()))
                .expect("placement decision");
        let handoff =
            materialize_generic_detached_lab_handoff(&args, source.path(), &command, decision)
                .expect("persist detached bench handoff");
        let persisted = agent_task_lifecycle::load_controller_plan(&handoff.run_id)
            .expect("durable replay plan");
        let replay = &persisted.metadata["generic_lab_command_replay"];
        let expected_args = portable_route_args(&args);

        assert_eq!(replay["normalized_args"], serde_json::json!(expected_args));
        assert_eq!(replay["lab_command"], serde_json::json!(command));
        assert_eq!(
            replay["inputs"]["options"]["rig"],
            serde_json::json!(["ssi-fixtures"])
        );
        assert_eq!(
            replay["inputs"]["options"]["extension"],
            serde_json::json!(["blocks-engine=refs/pull/748/head"])
        );
        assert_eq!(
            replay["inputs"]["options"]["setting-json"],
            serde_json::json!(["fixture={\"id\":37}"])
        );
        assert_eq!(
            replay["materialization"]["canonical_root"],
            serde_json::json!(source.path().canonicalize().expect("canonical source"))
        );
        assert!(replay["materialization"]["content_identity"]
            .as_str()
            .is_some_and(|identity| !identity.is_empty()));

        agent_task_lifecycle::record_pre_execution_failure(
            &handoff.run_id,
            &persisted,
            "lab_daemon_admission",
            &Error::internal_unexpected("daemon unavailable"),
        )
        .expect("persist pre-provider failure");
        let retry_args = [
            "homeboy",
            "--placement",
            "lab",
            "agent-task",
            "retry",
            "bench-pre-provider-failure",
            "--run",
            "--new-run-id",
            "bench-pre-provider-failure-retry1",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let retry_cli = Cli::parse_from(&retry_args);
        let first = reserved_retry_transport_fixture(&retry_cli, &retry_args)
            .expect("materialize retry")
            .expect("retry handoff");
        let second = reserved_retry_transport_fixture(&retry_cli, &retry_args)
            .expect("idempotently rematerialize retry")
            .expect("retry handoff");

        assert!(first.replays_generic_command);
        assert_eq!(first.run_id, "bench-pre-provider-failure-retry1");
        assert_eq!(first.args, expected_args);
        assert_eq!(second.args, first.args);
        assert_eq!(second.run_id, first.run_id);
        assert_eq!(
            first.primary_workspace,
            source.path().canonicalize().expect("canonical workspace")
        );
        assert_eq!(
            first.plan.metadata["generic_lab_command_replay"],
            persisted.metadata["generic_lab_command_replay"]
        );
    });
}

#[test]
fn generic_lab_replay_retry_defers_workspace_identity_to_runner_staging() {
    for missing in [false, true] {
        crate::test_support::with_isolated_home(|_| {
            let source = tempfile::tempdir().expect("source workspace");
            git_init(source.path());
            let args = vec![
                "homeboy".to_string(),
                "--placement".to_string(),
                "lab".to_string(),
                "workload".to_string(),
                "run".to_string(),
                "--kind".to_string(),
                "bench".to_string(),
                "blocks-engine".to_string(),
                "--run-id".to_string(),
                "generic-replay".to_string(),
            ];
            let cli = Cli::parse_from(&args);
            let command = lab_offload_command(&cli.command)
                .expect("bench contract")
                .expect("portable bench");
            let decision =
                placement_decision(&cli, Some("homeboy-lab"), "bench", Some(source.path()))
                    .expect("placement decision");
            let handoff =
                materialize_generic_detached_lab_handoff(&args, source.path(), &command, decision)
                    .expect("persist detached bench handoff");
            agent_task_lifecycle::record_pre_execution_failure(
                &handoff.run_id,
                &handoff.plan,
                "lab_daemon_admission",
                &Error::internal_unexpected("daemon unavailable"),
            )
            .expect("persist pre-provider failure");
            if missing {
                std::fs::remove_dir_all(source.path()).expect("remove workspace");
            } else {
                std::fs::write(source.path().join("changed.txt"), "changed\n")
                    .expect("change workspace");
            }
            let retry_args = vec![
                "homeboy".to_string(),
                "agent-task".to_string(),
                "retry".to_string(),
                handoff.run_id.clone(),
                "--run".to_string(),
                "--new-run-id".to_string(),
                "generic-replay-retry".to_string(),
            ];
            let handoff =
                reserved_retry_transport_fixture(&Cli::parse_from(&retry_args), &retry_args)
                    .expect("controller preflight validates only replay contract shape")
                    .expect("retry handoff");
            assert!(handoff.replays_generic_command);
            assert!(
                agent_task_lifecycle::run_record_exists("generic-replay-retry")
                    .expect("check retry reservation"),
                "runner-aware staging owns workspace availability and identity (missing={missing})"
            );
        });
    }
}

#[test]
fn generic_lab_replay_legacy_identity_fails_closed_before_execution() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("source workspace");
        git_init(source.path());
        let cli = Cli::parse_from([
            "homeboy",
            "workload",
            "run",
            "--kind",
            "bench",
            "blocks-engine",
        ]);
        let command = lab_offload_command(&cli.command)
            .expect("bench contract")
            .expect("portable bench");
        let decision = placement_decision(&cli, Some("homeboy-lab"), "bench", Some(source.path()))
            .expect("placement decision");
        let handoff = materialize_generic_detached_lab_handoff(
            &[
                "homeboy".to_string(),
                "workload".to_string(),
                "run".to_string(),
                "--kind".to_string(),
                "bench".to_string(),
                "blocks-engine".to_string(),
            ],
            source.path(),
            &command,
            decision,
        )
        .expect("persist replay plan");
        let mut legacy = handoff.plan;
        legacy.metadata["generic_lab_command_replay"]["materialization"]["content_identity"] =
            serde_json::json!("snapshot:legacy");

        let error = validate_generic_lab_command_replay_workspace(&legacy)
            .expect_err("legacy identity must not reach replay execution");
        assert!(error.message.contains("legacy Lab replay identity"));
    });
}

#[test]
fn cook_preview_bypasses_every_placement_route_without_durable_state() {
    crate::test_support::with_isolated_home(|home| {
        for placement in [
            vec!["--placement", "local"],
            vec!["--placement", "auto"],
            vec!["--placement", "lab"],
            vec!["--runner", "homeboy-lab"],
        ] {
            let mut args = vec!["homeboy"];
            args.extend(placement.iter().copied());
            args.extend([
                "agent-task",
                "cook",
                "--preview",
                "--prompt",
                "inspect the task",
                "--to-worktree",
                "fixture@preview",
                "--verify",
                "true",
            ]);
            let normalized = args
                .iter()
                .map(|arg| (*arg).to_string())
                .collect::<Vec<_>>();
            let cli = Cli::parse_from(&normalized);
            let before = std::fs::read_dir(home).expect("read isolated home").count();

            assert_eq!(
                route_after_parse_with_provenance(&cli, &normalized, None, None, None)
                    .expect("preview bypasses placement"),
                None,
                "{placement:?}"
            );
            assert_eq!(
                std::fs::read_dir(home).expect("read isolated home").count(),
                before,
                "{placement:?} preview created durable routing state"
            );
        }
    });
}
use clap::Parser;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

#[test]
fn review_test_inlines_external_database_service_profile_before_lab_handoff() {
    let profile = tempdir().expect("profile directory");
    let settings = profile.path().join("phpunit-db-service.json");
    fs::write(
        &settings,
        r#"{"database_service":{"host":"127.0.0.1","port":3306,"user":"root"}}"#,
    )
    .expect("write settings profile");
    let cli = Cli::parse_from([
        "homeboy",
        "review",
        "test",
        "fixture",
        "--settings-json-file",
        settings.to_str().expect("utf8 settings path"),
        "--setting-json",
        "database_service={\"host\":\"db.lab\"}",
    ]);
    let args = vec![
        "homeboy".to_string(),
        "review".to_string(),
        "test".to_string(),
        "fixture".to_string(),
        "--settings-json-file".to_string(),
        settings.to_string_lossy().to_string(),
        "--setting-json".to_string(),
        "database_service={\"host\":\"db.lab\"}".to_string(),
    ];

    let routed = inline_portable_settings_profiles(&cli, &args).expect("portable settings args");

    assert!(!routed.iter().any(|arg| arg == "--settings-json-file"));
    let profile_setting = routed
        .windows(2)
        .find(|pair| pair[0] == "--setting-json" && pair[1].starts_with("database_service="))
        .expect("profile converted to a typed setting");
    assert!(profile_setting[1].contains("127.0.0.1"));
    assert!(
        routed
            .iter()
            .position(|arg| arg == &profile_setting[1])
            .expect("profile setting index")
            < routed
                .iter()
                .rposition(|arg| arg == "database_service={\"host\":\"db.lab\"}")
                .expect("explicit setting index")
    );
}

#[test]
fn credential_profile_is_rejected_without_persisting_plaintext() {
    let profile = tempdir().expect("profile directory");
    let settings = profile.path().join("credentials.json");
    fs::write(
        &settings,
        r#"{"database_service":{"host":"db.lab","password":"fixture-password"}}"#,
    )
    .expect("write settings profile");
    let cli = Cli::parse_from([
        "homeboy",
        "review",
        "test",
        "fixture",
        "--settings-json-file",
        settings.to_str().expect("utf8 settings path"),
    ]);
    let args = vec![
        "homeboy".to_string(),
        "review".to_string(),
        "test".to_string(),
        "fixture".to_string(),
        "--settings-json-file".to_string(),
        settings.to_string_lossy().to_string(),
    ];

    let error =
        inline_portable_settings_profiles(&cli, &args).expect_err("credential profile refused");

    assert!(error.message.contains("database_service.password"));
    assert!(error.message.contains("cannot be inlined"));
    assert!(error.message.contains("--runner-secret-env"));
    assert!(!error.to_string().contains("fixture-password"));
}

#[test]
fn portable_route_args_omit_controller_placement() {
    let portable = portable_route_args(&[
        "homeboy".to_string(),
        "--placement".to_string(),
        "lab-or-local".to_string(),
        "review".to_string(),
        "test".to_string(),
        "fixture".to_string(),
    ]);

    assert_eq!(
        portable,
        vec!["homeboy", "review", "test", "fixture"],
        "the replay supplies its selected runner"
    );
}

#[test]
fn lab_cook_dispatcher_recipe_round_trips_exact_transport() {
    let dispatcher = LabCookAttemptDispatcher {
        runner_id: "homeboy-lab".to_string(),
        placement_decision: fixture_preflight_decision(
            &Cli::parse_from(["homeboy", "project", "status"]),
            Some("homeboy-lab"),
            "test-cook-dispatch",
            None,
        )
        .expect("test placement decision"),
        allow_local_fallback: true,
        allow_dirty_lab_workspace: false,
        skip_deps_hydration: true,
        detach_after_handoff: true,
        source_path: Some(PathBuf::from("/controller/source")),
        job_overrides: runners::LabJobOverrides {
            env: [("MODE".to_string(), "test".to_string())].into(),
            secret_env_names: vec!["TOKEN".to_string()],
            workspace_root: Some("/runner/workspaces".to_string()),
        },
        progress_reporter: crate::commands::agent_task::CookProgressReporter::new(false),
    };
    let recipe = crate::agents::agent_task_service::AgentTaskCookAttemptDispatcher::durable_recipe(
        &dispatcher,
    )
    .unwrap();

    let reconstructed = reconstruct_cook_attempt_dispatcher(&recipe)
        .unwrap()
        .expect("Lab dispatcher reconstructed");

    assert_eq!(reconstructed.durable_recipe().unwrap(), recipe);

    let mut legacy_recipe = recipe;
    legacy_recipe
        .as_object_mut()
        .expect("dispatcher recipe")
        .remove("detach_after_handoff");
    let legacy = reconstruct_cook_attempt_dispatcher(&legacy_recipe)
        .unwrap()
        .expect("legacy Lab dispatcher reconstructed");
    assert_eq!(
        legacy.durable_recipe().unwrap()["detach_after_handoff"],
        false
    );
}

#[test]
fn unchanged_attempt_inputs_preserve_the_canonical_decision() {
    let cli = Cli::parse_from(["homeboy", "--runner", "homeboy-lab", "project", "status"]);
    let first = tempdir().expect("first child workspace");
    let initial =
        fixture_preflight_decision(&cli, Some("homeboy-lab"), "child-a", Some(first.path()))
            .expect("initial child decision");

    let preserved =
        finalize_replacement_attempt(&initial, "homeboy-lab", "child-a", Some(first.path()));

    assert_eq!(initial.decision_id, preserved.decision_id);
    assert_eq!(
        preserved.identity.workspace,
        first.path().display().to_string()
    );
    assert_eq!(preserved.identity.task, "child-a");
    assert_eq!(
        preserved
            .runner
            .as_ref()
            .map(|runner| runner.runner_id.as_str()),
        Some("homeboy-lab")
    );
}

#[test]
fn durable_placement_identity_survives_workspace_exception_retry_continuation_and_fanout() {
    crate::test_support::with_isolated_home(|_| {
        let workspace_parent = tempdir().expect("workspace parent");
        let replacement_parent = tempdir().expect("replacement workspace parent");
        let workspace = workspace_parent.path().join("candidate");
        let replacement_workspace = replacement_parent.path().join("candidate");
        std::fs::create_dir(&workspace).expect("workspace");
        std::fs::create_dir(&replacement_workspace).expect("replacement workspace");
        let cli = Cli::parse_from(["homeboy", "--runner", "homeboy-lab", "project", "status"]);
        let initial = fixture_preflight_decision(
            &cli,
            Some("homeboy-lab"),
            "provider-task",
            Some(&workspace),
        )
        .expect("initial placement decision");
        let template = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "placement-e2e",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "provider-task",
                "executor": { "backend": "fixture" },
                "instructions": "exercise durable placement"
            }))
            .expect("task")],
        );

        // These paths re-enter staging with the same declared workspace. They
        // must retain one decision and attach outcomes to that exact identity.
        for run_id in [
            "workspace-exception",
            "workspace-retry",
            "workspace-continuation",
            "fanout-child-a",
            "fanout-child-b",
        ] {
            let mut plan = template.clone();
            let decision = resolve_cook_attempt_placement_decision(
                &mut plan,
                run_id,
                &initial,
                "homeboy-lab",
                "provider-task",
                Some(&workspace),
            )
            .expect("preserve placement decision");
            assert_eq!(decision.decision_id, initial.decision_id, "{run_id}");
            assert!(plan.execution_placement_invalidation.is_none());
            agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("persist attempt");
            homeboy_agents::agent_task_lifecycle::record_execution_placement_outcome(
                run_id,
                &decision,
                decision
                    .outcome(
                        homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
                        Some("homeboy-lab".to_string()),
                    )
                    .expect("authorized Lab outcome"),
            )
            .expect("persist verified outcome");
            let record = agent_task_lifecycle::reconcile_status(run_id).expect("durable attempt");
            assert_eq!(
                record
                    .execution_placement_decision()
                    .map(|decision| decision.decision_id.as_str()),
                Some(initial.decision_id.as_str())
            );
            assert_eq!(
                record
                    .execution_placement_outcome()
                    .map(|outcome| &outcome.decision_id),
                Some(&initial.decision_id)
            );
        }

        // A replacement workspace is the declared transition where the old
        // identity becomes stale. Its outcome must bind to the replacement.
        let mut replacement_plan = template;
        let replacement = resolve_cook_attempt_placement_decision(
            &mut replacement_plan,
            "workspace-replacement",
            &fixture_preflight_decision(
                &cli,
                Some("homeboy-lab"),
                "provider-task",
                Some(&workspace),
            )
            .expect("initial decision"),
            "homeboy-lab",
            "provider-task",
            Some(&replacement_workspace),
        )
        .expect("replace stale decision");
        let invalidation = replacement_plan
            .execution_placement_invalidation
            .clone()
            .expect("replaced decision evidence");
        assert_ne!(replacement.decision_id, invalidation.prior_decision_id);
        assert_eq!(invalidation.reasons, ["workspace_changed"]);
        agent_task_lifecycle::submit_plan(&replacement_plan, Some("workspace-replacement"))
            .expect("persist replacement");
        let replacement_record = agent_task_lifecycle::reconcile_status("workspace-replacement")
            .expect("replacement record");
        assert_eq!(
            replacement_record.execution_placement_invalidation(),
            Some(&invalidation)
        );
        homeboy_agents::agent_task_lifecycle::record_execution_placement_outcome(
            "workspace-replacement",
            &replacement,
            replacement
                .outcome(
                    homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
                    Some("homeboy-lab".to_string()),
                )
                .expect("replacement Lab outcome"),
        )
        .expect("persist replacement outcome");
        let replacement_record = agent_task_lifecycle::reconcile_status("workspace-replacement")
            .expect("replacement record");
        assert_eq!(
            replacement_record
                .execution_placement_outcome()
                .map(|outcome| &outcome.decision_id),
            Some(&replacement.decision_id)
        );
    });
}

#[test]
fn command_placement_matrix_separates_preferred_lab_from_required_lab() {
    let source = tempdir().expect("source workspace");
    let cases = [
        (
            vec!["homeboy", "--placement", "local", "review", "lint"],
            None,
            homeboy::cli_surface::Placement::Local,
            homeboy_lab_contract::ExecutionPlacementRequirement::Either,
            true,
        ),
        (
            vec!["homeboy", "review", "lint"],
            Some("policy-lab"),
            homeboy::cli_surface::Placement::Auto,
            homeboy_lab_contract::ExecutionPlacementRequirement::Either,
            true,
        ),
        (
            vec!["homeboy", "--placement", "lab-or-local", "review", "lint"],
            Some("policy-lab"),
            homeboy::cli_surface::Placement::LabOrLocal,
            homeboy_lab_contract::ExecutionPlacementRequirement::Either,
            true,
        ),
        (
            vec!["homeboy", "--runner", "pinned-lab", "review", "lint"],
            Some("pinned-lab"),
            homeboy::cli_surface::Placement::Auto,
            homeboy_lab_contract::ExecutionPlacementRequirement::Lab,
            false,
        ),
        (
            vec!["homeboy", "--placement", "lab", "review", "lint"],
            Some("policy-lab"),
            homeboy::cli_surface::Placement::Lab,
            homeboy_lab_contract::ExecutionPlacementRequirement::Lab,
            false,
        ),
    ];

    for (args, runner, placement, required, local_fallback) in cases {
        let cli = Cli::parse_from(&args);
        let decision = fixture_preflight_decision(&cli, runner, "matrix", Some(source.path()))
            .expect("placement decision");

        assert_eq!(cli.placement, placement);
        assert_eq!(decision.required, required);
        assert_eq!(
            decision.verifies_outcome(homeboy_lab_contract::EffectiveExecutionPlacement::Local),
            local_fallback,
            "{args:?} local fallback authorization"
        );
        assert_eq!(
            decision.runner.as_ref().map(|runner| runner.source),
            runner.map(|_| {
                if cli.runner.is_some() {
                    homeboy_lab_contract::RunnerSelectionSource::Explicit
                } else {
                    homeboy_lab_contract::RunnerSelectionSource::Policy
                }
            })
        );
    }
}

#[test]
fn lab_cook_child_invocation_consumes_controller_runner_placement() {
    let args = lab_cook_attempt_args("{\"tasks\":[]}".to_string(), "cook-attempt-1");

    assert_eq!(
        args,
        vec![
            "homeboy",
            "--placement",
            "local",
            "agent-task",
            "run-plan",
            "--plan",
            "{\"tasks\":[]}",
            "--record-run-id",
            "cook-attempt-1",
        ]
    );
    assert!(!args.iter().any(|arg| arg == "--runner"));
    assert!(!args.iter().any(|arg| arg.starts_with("--runner=")));
}

#[test]
fn cook_dispatch_stages_runner_identity_without_starting_handoff_lease() {
    crate::test_support::with_isolated_home(|_| {
        let materialized_workspace = tempfile::tempdir().expect("materialized workspace");
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "cook-preacceptance-order",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "task",
                "executor": { "backend": "fixture" },
                "instructions": "exercise controller handoff staging",
                "workspace": { "root": materialized_workspace.path() }
            }))
            .expect("task")],
        );
        let dispatcher = LabCookAttemptDispatcher {
            runner_id: "missing-homeboy-lab".to_string(),
            placement_decision: fixture_preflight_decision(
                &Cli::parse_from(["homeboy", "project", "status"]),
                Some("missing-homeboy-lab"),
                "task",
                None,
            )
            .expect("test placement decision"),
            allow_local_fallback: false,
            allow_dirty_lab_workspace: false,
            skip_deps_hydration: false,
            detach_after_handoff: false,
            source_path: None,
            job_overrides: runners::LabJobOverrides::default(),
            progress_reporter: crate::commands::agent_task::CookProgressReporter::new(false),
        };

        let error =
            crate::agents::agent_task_service::AgentTaskCookAttemptDispatcher::dispatch_attempt(
                &dispatcher,
                plan.clone(),
                "cook-preacceptance-order",
                None,
            )
            .expect_err("missing Lab target rejects after controller staging");

        assert!(!error.message.is_empty());
        assert_eq!(error.retryable, Some(true));
        let record = agent_task_lifecycle::reconcile_status("cook-preacceptance-order")
            .expect("controller record remains inspectable after preacceptance failure");
        assert!(record.lab_handoff().is_none());
        assert_eq!(
            record.runner_id().unwrap_or_default(),
            "missing-homeboy-lab"
        );
        assert_eq!(
            record.runner_execution_status().unwrap_or_default(),
            "planned"
        );
        assert_eq!(
            record.runner_phase().failure()["phase"],
            "lab_handoff_preacceptance"
        );
        assert_eq!(record.runner_phase().failure()["retryable"], true);
        assert_eq!(
            record.runner_phase().failure()["failure_classification"],
            "transient"
        );
        assert_eq!(
            record.runner_phase().failure()["provider_executions_consumed"],
            0
        );
        assert!(
            record
                .execution_placement_invalidation()
                .expect("placement invalidation")
                .reasons
                .iter()
                .any(|reason| reason == "workspace_changed"),
            "materializing the planned destination replaces the pre-admission placement identity"
        );
        let placement_decision = record
            .execution_placement_decision()
            .cloned()
            .expect("materialized placement decision");
        assert_eq!(placement_decision.identity.task, "task");
        assert_eq!(
            placement_decision.identity.workspace,
            materialized_workspace.path().display().to_string(),
            "the dispatch plan's post-admission workspace is the ordinary Lab staging source"
        );

        let serialized_plan = serde_json::to_string(&plan).expect("serialize materialized plan");
        let provider_args = lab_cook_attempt_args(serialized_plan, "cook-preacceptance-order");
        let provider_cli = Cli::try_parse_from(&provider_args).expect("parse provider attempt");
        let staged_source = PathBuf::from(&placement_decision.identity.workspace);
        let staging_request = homeboy_lab_runner::LabOffloadRequest {
            placement_decision,
            command: Some(
                lab_offload_command(&provider_cli.command)
                    .expect("resolve provider Lab command")
                    .expect("portable provider Lab command"),
            ),
            normalized_args: &provider_args,
            explicit_runner: Some("missing-homeboy-lab"),
            placement: homeboy::cli_surface::Placement::Lab,
            allow_local_fallback: false,
            allow_dirty_lab_workspace: false,
            skip_deps_hydration: false,
            delete_workspace_on_failure: false,
            capture_patch: false,
            mutation_flag: None,
            placement_outcome_target: None,
            detach_after_handoff: false,
            output_file_requested: false,
            read_only_polling: false,
            local_output_file: None,
            durable_agent_task_plan: Some(&plan),
            durable_run_id: None,
            source_path: Some(&staged_source),
            expected_source_snapshot_identity: None,
            verified_cook_baseline: None,
            require_controller_git_bundle: false,
            job_overrides: runners::LabJobOverrides::default(),
        };
        let recipe = homeboy_lab_runner::LabStagingRecipe::from_request(
            "cook-preacceptance-order",
            "missing-homeboy-lab",
            &staging_request,
        )
        .expect("Lab staging recipe accepts the materialized source path");
        assert_eq!(recipe.source_path, Some(staged_source));
    });
}

#[test]
fn review_lint_ratchet_is_controller_local() {
    for args in [
        vec!["homeboy", "review", "lint", "--ratchet"],
        vec!["homeboy", "review", "--ratchet", "lint"],
        vec!["homeboy", "review", "--ratchet"],
    ] {
        let mut cli = Cli::parse_from(&args);
        let Commands::Review(review) = &mut cli.command else {
            unreachable!("expected review command");
        };
        review.project_effective_child_args().unwrap();
        let command = lab_offload_command(&cli.command).unwrap().unwrap();
        assert!(!command.is_portable(), "{args:?}");
    }
}

#[test]
fn review_quality_subcommands_resolve_specific_lab_labels_and_portability() {
    for (args, expected_label, portable_with_parity) in [
        (vec!["homeboy", "review", "lint"], "review lint", true),
        (
            vec!["homeboy", "review", "lint", "data-machine"],
            "review lint",
            true,
        ),
        (
            vec![
                "homeboy",
                "review",
                "lint",
                "--changed-since",
                "origin/main",
            ],
            "review lint",
            true,
        ),
        // Mutation flags stay portable so the runner can capture a patch.
        (
            vec!["homeboy", "review", "lint", "--fix"],
            "review lint",
            true,
        ),
        (
            vec![
                "homeboy",
                "--runner",
                "homeboy-lab",
                "review",
                "test",
                "--changed-since",
                "origin/main",
            ],
            "review test",
            false,
        ),
        (
            vec!["homeboy", "review", "test", "data-machine"],
            "review test",
            false,
        ),
        (
            vec!["homeboy", "review", "build", "data-machine"],
            "review build",
            false,
        ),
        (
            vec![
                "homeboy",
                "review",
                "ci",
                "run",
                "data-machine",
                "--job",
                "lint",
            ],
            "review ci",
            false,
        ),
    ] {
        let cli = Cli::parse_from(&args);
        assert_eq!(
            cli.command.lab_contract().unwrap().hot_label,
            expected_label,
            "{args:?}"
        );
        if portable_with_parity {
            let command = lab_offload_command(&cli.command).unwrap().unwrap();
            assert!(command.is_portable(), "{args:?}");
            assert!(command.routing_policy.requires_extension_parity, "{args:?}");
        }
    }
    let cli = Cli::parse_from([
        "homeboy",
        "--runner",
        "homeboy-lab",
        "review",
        "test",
        "--changed-since",
        "origin/main",
    ]);
    assert!(lab_offload_command(&cli.command)
        .unwrap()
        .unwrap()
        .is_portable());
}

#[test]
fn nested_review_quality_subcommand_resolves_effective_component() {
    let cli = Cli::parse_from(["homeboy", "review", "lint", "data-machine"]);
    let Commands::Review(args) = cli.command else {
        panic!("expected review command");
    };

    assert_eq!(
        args.effective_component_args().component.as_deref(),
        Some("data-machine")
    );
}

#[test]
fn rig_up_dry_run_with_runner_emits_runner_exec_plan() {
    crate::test_support::with_isolated_home(|home| {
        let _env = EnvGuard::remove(homeboy::core::observation::LAB_OFFLOAD_METADATA_ENV);
        runners::create(
            r#"{"id":"homeboy-lab","kind":"local","homeboy_path":"/runner/bin/homeboy-patched"}"#,
            false,
        )
        .expect("runner");
        write_command_only_rig(home.path(), "script-matrix");
        let output = home.path().join("plan.json");
        let normalized = vec![
            "homeboy".to_string(),
            "--runner".to_string(),
            "homeboy-lab".to_string(),
            "rig".to_string(),
            "up".to_string(),
            "script-matrix".to_string(),
            "--dry-run".to_string(),
        ];
        let cli = Cli::parse_from(&normalized);

        let outcome = route_after_parse_with_provenance(
            &cli,
            &normalized,
            Some(&output.to_string_lossy()),
            None,
            None,
        )
        .expect("route rig up plan");

        assert_eq!(outcome, Some(0));
        let plan: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(output).expect("read output plan"))
                .expect("parse output plan");
        assert_eq!(plan["variant"], "up_plan");
        assert_eq!(plan["payload"]["runner_id"], "homeboy-lab");
        assert_eq!(
            plan["payload"]["selected_homeboy_binary"],
            "/runner/bin/homeboy-patched"
        );
        assert_eq!(
            plan["payload"]["commands"][0],
            "/runner/bin/homeboy-patched runner exec homeboy-lab --cwd tools --env MATRIX=portable -- sh -c ./scripts/run-matrix.sh"
        );
    });
}

#[test]
fn lab_job_overrides_parse_env_json_and_workspace_root() {
    let cli = Cli::parse_from([
        "homeboy",
        "--runner-env",
        "STUDIO_NATIVE_TRACE_SAMPLE_RUNTIME_PLUGIN_PATH=/tmp/sample-runtime",
        "--runner-secret-env",
        "API_TOKEN",
        "--lab-env-json",
        r#"{"EXTRA_PATH":"/tmp/extra","EMPTY":null}"#,
        "--runner-workspace-root",
        "/srv/job-workspace",
        "review",
    ]);

    let overrides = lab_job_overrides(&cli).expect("overrides");

    assert_eq!(
        overrides.env["STUDIO_NATIVE_TRACE_SAMPLE_RUNTIME_PLUGIN_PATH"],
        "/tmp/sample-runtime"
    );
    assert_eq!(overrides.env["EXTRA_PATH"], "/tmp/extra");
    assert_eq!(overrides.env["EMPTY"], "");
    assert_eq!(
        overrides.workspace_root.as_deref(),
        Some("/srv/job-workspace")
    );
    assert!(overrides
        .secret_env_names
        .contains(&"API_TOKEN".to_string()));
}

#[test]
fn lab_job_overrides_reject_plaintext_secrets_and_invalid_env_shapes() {
    for (flag, value, guidance) in [
        (
            "--runner-env",
            "API_TOKEN=secret-token",
            Some("--runner-secret-env API_TOKEN"),
        ),
        ("--runner-env", "NO_EQUALS", None),
        ("--lab-env-json", "[]", None),
    ] {
        let cli = Cli::parse_from(["homeboy", flag, value, "review"]);

        let error = lab_job_overrides(&cli).expect_err("invalid override is refused");

        assert_eq!(error.code.as_str(), "validation.invalid_argument");
        if let Some(guidance) = guidance {
            assert_eq!(error.details["field"], "runner-env");
            assert!(error.message.contains(guidance));
        }
    }
}

#[test]
fn manifest_resolved_db_service_env_carries_secret_identity_only_and_yields_to_pinned_env() {
    crate::test_support::with_isolated_home(|home| {
        let component = tempdir().expect("component directory");
        fs::write(
            component.path().join("homeboy.json"),
            r#"{"id":"portable-db-consumer","extensions":{"portable-db-service":{}}}"#,
        )
        .expect("component manifest");
        let extension_dir = home
            .path()
            .join(".config/homeboy/extensions/portable-db-service");
        fs::create_dir_all(&extension_dir).expect("extension directory");
        fs::write(
            extension_dir.join("portable-db-service.json"),
            include_str!(
                "../../../../../../../tests/fixtures/extension_manifests/portable-db-service.json"
            ),
        )
        .expect("portable DB service manifest");
        let _env = EnvGuard::set_many(&[
            ("DB_SERVICE_HOST", Some("db.fixture")),
            ("DB_SERVICE_PORT", Some("3306")),
            ("DB_SERVICE_PASSWORD", Some("fixture-password")),
        ]);
        let path = component.path().to_str().expect("component path");
        let cli = Cli::parse_from([
            "homeboy",
            "review",
            "test",
            "--path",
            path,
            "--runner-secret-env",
            "DB_SERVICE_PASSWORD",
        ]);

        let overrides = lab_job_overrides(&cli).expect("manifest-resolved overrides");
        assert_eq!(overrides.env["DB_SERVICE_HOST"], "db.fixture");
        assert_eq!(overrides.env["DB_SERVICE_PORT"], "3306");
        assert!(!overrides.env.contains_key("DB_SERVICE_PASSWORD"));
        let args = runner_wait_step_args(
            &[
                "homeboy".to_string(),
                "review".to_string(),
                "test".to_string(),
            ],
            "compatible-runner",
            &overrides,
        );
        let argv = args.join(" ");
        assert!(argv.contains("--runner-env DB_SERVICE_HOST=db.fixture"));
        assert!(argv.contains("--runner-secret-env DB_SERVICE_PASSWORD"));
        assert!(!argv.contains("fixture-password"));

        // A pinned runner env (as replayed) wins over the later ambient value.
        let replay = Cli::parse_from([
            "homeboy",
            "--runner-env",
            "DB_SERVICE_HOST=A",
            "review",
            "test",
            "--path",
            path,
        ]);
        let overrides = lab_job_overrides(&replay).expect("replay overrides");
        assert_eq!(overrides.env["DB_SERVICE_HOST"], "A");
        assert_eq!(overrides.env["DB_SERVICE_PORT"], "3306");
        assert_eq!(overrides.secret_env_names, ["DB_SERVICE_PASSWORD"]);
    });
}

#[test]
fn changed_since_review_keeps_git_scope_for_lab_runner() {
    for argv in [
        vec![
            "homeboy",
            "review",
            "lint",
            "--changed-since",
            "origin/main",
        ],
        vec![
            "homeboy",
            "--runner",
            "homeboy-lab",
            "review",
            "test",
            "--changed-since=origin/main",
            "--skip-lint",
        ],
    ] {
        let normalized = argv.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let cli = Cli::parse_from(&normalized);

        assert!(
            inject_lab_changed_files(&cli.command, &normalized)
                .unwrap()
                .is_none(),
            "{argv:?}"
        );
    }
}

/// Each signal alone marks a process that already runs on its Lab runner, so
/// routing it again would recurse or demand a second controller session.
#[test]
fn commands_already_on_their_runner_are_not_routed_again() {
    use homeboy::core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV;
    use homeboy::core::observation::LAB_OFFLOAD_METADATA_ENV;
    use homeboy::runner::{RUNNER_HOSTED_EXEC_ENV, RUNNER_ID_ENV, RUNNER_PLACEMENT_RESOLVED_ENV};

    let offloaded = [(LAB_OFFLOAD_METADATA_ENV, r#"{"status":"offloaded"}"#)];
    let hosted = [
        (RUNNER_HOSTED_EXEC_ENV, "1"),
        (RUNNER_PLACEMENT_RESOLVED_ENV, "1"),
        (RUNNER_ID_ENV, "homeboy-lab"),
    ];
    let resident = [(LAB_EXECUTION_RUNNER_ID_ENV, "homeboy-lab")];
    let cases: [(&str, &[(&'static str, &str)], &[&str]); 5] = [
        (
            "offloaded subprocess",
            &offloaded,
            &[
                "--runner",
                "homeboy-lab",
                "workload",
                "run",
                "--kind",
                "trace",
                "gutenberg",
            ],
        ),
        (
            "runner-hosted workload",
            &hosted,
            &[
                "--placement",
                "local",
                "workload",
                "run",
                "--kind",
                "bench",
                "--extension",
                "wordpress",
            ],
        ),
        ("runner-hosted review", &hosted, &["review", "lint"]),
        (
            "runner-resident run-plan",
            &resident,
            &[
                "--placement",
                "local",
                "agent-task",
                "run-plan",
                "--plan",
                r#"{"plan_id":"handoff","tasks":[]}"#,
            ],
        ),
        (
            "nested cook pinned to its own runner",
            &resident,
            &[
                "--runner",
                "homeboy-lab",
                "agent-task",
                "cook",
                "--to-worktree",
                "homeboy@nested-runner-context",
                "--prompt",
                "run a nested workload",
            ],
        ),
    ];
    for (case, signals, args) in cases {
        crate::test_support::with_isolated_home(|_| {
            let env = [
                LAB_OFFLOAD_METADATA_ENV,
                RUNNER_HOSTED_EXEC_ENV,
                RUNNER_PLACEMENT_RESOLVED_ENV,
                RUNNER_ID_ENV,
                LAB_EXECUTION_RUNNER_ID_ENV,
            ]
            .map(|name| {
                let value = signals.iter().find(|(signal, _)| *signal == name);
                (name, value.map(|(_, value)| *value))
            });
            let _env = EnvGuard::set_many(&env);
            let normalized = std::iter::once("homeboy")
                .chain(args.iter().copied())
                .map(str::to_string)
                .collect::<Vec<_>>();
            let cli = Cli::parse_from(&normalized);

            let outcome = route_after_parse_with_provenance(&cli, &normalized, None, None, None)
                .unwrap_or_else(|error| panic!("{case}: {error:?}"));

            assert_eq!(outcome, None, "{case}");
        });
    }
}

#[test]
fn ambient_resolved_marker_cannot_bypass_explicit_lab_placement() {
    // Isolated-home lock before the route env lock; see
    let err = crate::test_support::with_isolated_home(|_| {
        let _env = EnvGuard::set_many(&[
            (homeboy::core::observation::LAB_OFFLOAD_METADATA_ENV, None),
            (homeboy::runner::RUNNER_HOSTED_EXEC_ENV, None),
            (homeboy::runner::RUNNER_ID_ENV, None),
            (homeboy::runner::RUNNER_PLACEMENT_RESOLVED_ENV, Some("1")),
        ]);
        let normalized = vec![
            "homeboy".to_string(),
            "--placement".to_string(),
            "lab".to_string(),
            "review".to_string(),
            "lint".to_string(),
        ];
        let cli = Cli::parse_from(&normalized);
        homeboy::core::parsed_command_preflight::reset_captured_result_for_test();
        homeboy::core::parsed_command_preflight::capture_result(
            homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult::new(
                normalized.clone(),
                resource_policy::parsed_command_preflight_input(&cli, &normalized),
                None,
                None,
                homeboy::core::parsed_command_preflight::DeferredWorkloadDecision::NotApplicable,
                homeboy::core::parsed_command_preflight::FallbackDirective::RequiredLabUnavailable,
                crate::cli_runtime::placement_directive(&cli, None, false),
                None,
            ),
        );

        route_after_parse_with_provenance(&cli, &normalized, None, None, None)
            .expect_err("ambient marker must not bypass required Lab placement")
    });

    assert_ne!(err.code.as_str(), "internal.unexpected");
}

#[test]
fn polling_refuses_a_typed_route_but_not_an_inherited_one() {
    use homeboy::core::notification_route::{
        with_current, with_current_resolution, NotificationRoute, NotificationRouteResolution,
    };

    crate::test_support::with_isolated_home(|_| {
        let _env = EnvGuard::set_many(&[
            (homeboy::core::observation::LAB_OFFLOAD_METADATA_ENV, None),
            (homeboy::runner::RUNNER_HOSTED_EXEC_ENV, Some("1")),
        ]);
        let poll = |extra: &[&str]| {
            let normalized = ["homeboy"]
                .iter()
                .chain(extra)
                .chain(&["agent-task", "status", "agent-task-123"])
                .map(|arg| arg.to_string())
                .collect::<Vec<_>>();
            let cli = Cli::parse_from(&normalized);
            let route = NotificationRoute::new("session", "example-thread").unwrap();
            let mut resolution = NotificationRouteResolution::new("explicit");
            resolution.transport = Some("session".to_string());
            with_current_resolution(Some(resolution), || {
                with_current(Some(route), || {
                    route_after_parse_with_provenance(&cli, &normalized, None, None, None)
                })
            })
            .is_err_and(|error| error.message.contains("Polling commands"))
        };

        assert!(!poll(&[]), "a route inherited from the job is not refused");
        assert!(poll(&[
            "--notification-transport",
            "session",
            "--notification-route",
            "example-thread",
        ]));
    });
}

#[test]
fn explicit_local_cook_skips_the_second_interception_pass() {
    let local = Cli::parse_from([
        "homeboy",
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--prompt",
        "run locally",
    ]);
    assert!(!needs_provider_resolved_cook_interception(&local, None));

    let automatic = Cli::parse_from([
        "homeboy",
        "--placement",
        "auto",
        "agent-task",
        "cook",
        "--prompt",
        "resolve provider placement",
    ]);
    assert!(needs_provider_resolved_cook_interception(&automatic, None));
    assert!(needs_provider_resolved_cook_interception(
        &automatic,
        Some("ready-runner")
    ));
}

#[test]
fn agent_task_doctor_runner_option_routes_locally() {
    let _env = EnvGuard::remove(homeboy::core::observation::LAB_OFFLOAD_METADATA_ENV);
    let normalized = vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "doctor".to_string(),
        "--runner".to_string(),
        "homeboy-lab".to_string(),
        "--repair".to_string(),
    ];
    let cli = Cli::parse_from(&normalized);

    assert_eq!(cli.runner.as_deref(), Some("homeboy-lab"));

    let outcome = route_after_parse_with_provenance(&cli, &normalized, None, None, None)
        .expect("agent-task doctor owns --runner and should not be Lab-routed");

    assert_eq!(outcome, None);
    assert!(std::env::var(homeboy::core::observation::LAB_OFFLOAD_METADATA_ENV).is_err());
}

#[test]
fn lab_dispatch_timeouts_read_env_overrides() {
    let _env = EnvGuard::set(
        lab_routing::LAB_PROVIDER_DISCOVERY_DISPATCH_TIMEOUT_ENV,
        "11",
    );

    assert_eq!(
        lab_routing::lab_provider_discovery_dispatch_timeout(),
        std::time::Duration::from_secs(11)
    );
}

#[test]
fn lab_route_dispatch_timeout_bounds_reads_but_not_detached_handoffs() {
    // An explicit `--runner` provider read still has to answer inside a
    // caller's patience rather than waiting out the generic workload budget
    // (#9763); detached handoffs are not bounded.
    let _env = EnvGuard::remove(lab_routing::LAB_PROVIDER_DISCOVERY_DISPATCH_TIMEOUT_ENV);
    let providers = Some(lab_routing::lab_provider_discovery_dispatch_timeout());
    for (argv, expected) in [
        (vec!["homeboy", "review", "lint"], None),
        (
            vec![
                "homeboy",
                "--runner",
                "homeboy-lab",
                "agent-task",
                "providers",
            ],
            providers,
        ),
        (vec!["homeboy", "agent-task", "providers"], providers),
        (
            vec![
                "homeboy",
                "agent-task",
                "cook",
                "--repo",
                "homeboy",
                "--goal",
                "Fix the detached handoff",
                "--to-worktree",
                "homeboy@fix-7971",
                "--run-id",
                "cook-7971",
                "--runner",
                "homeboy-lab",
            ],
            None,
        ),
        (
            vec![
                "homeboy",
                "agent-task",
                "fanout",
                "cook-batch",
                "--repo",
                "homeboy",
                "--verify",
                "cargo test --lib",
                "--run-plan",
                "https://github.com/Extra-Chill/homeboy/issues/7167",
            ],
            None,
        ),
        (
            vec![
                "homeboy",
                "agent-task",
                "retry",
                "failed-run",
                "--run",
                "--runner",
                "homeboy-lab",
            ],
            None,
        ),
    ] {
        let cli = Cli::parse_from(&argv);
        assert_eq!(
            lab_route_dispatch_timeout(&cli.command),
            expected,
            "{argv:?}"
        );
    }
}

#[test]
fn cook_lab_source_uses_the_recorded_execution_worktree_not_controller_context() {
    crate::test_support::with_isolated_home(|_| {
        let baseline = tempfile::tempdir().expect("derived baseline");
        let ordinary_workspace = tempfile::tempdir().expect("materialized workspace");
        let controller = tempfile::tempdir().expect("controller workspace");
        let capability = crate::agents::agent_task_service::test_derived_cook_baseline_capability(
            baseline.path().to_path_buf(),
            "baseline-commit".to_string(),
            "baseline-tree".to_string(),
            "task",
            Some(serde_json::json!({"workspace_snapshot_identity": "snapshot:parent"})),
        );
        let execution_workspace = tempfile::tempdir().expect("managed execution workspace");
        let mut plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "cook-derived-baseline",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "task",
                "executor": { "backend": "fixture" },
                "instructions": "continue from derived baseline",
                "workspace": { "root": ordinary_workspace.path() }
            }))
            .expect("materialized ordinary workspace")],
        );
        WorkspaceEvidence::Continuation.set(
            &mut plan.tasks[0].metadata,
            serde_json::json!({
                "candidate_source_root": execution_workspace.path(),
            }),
        );
        let dispatcher = LabCookAttemptDispatcher {
            runner_id: "missing-homeboy-lab".to_string(),
            placement_decision: fixture_preflight_decision(
                &Cli::parse_from(["homeboy", "project", "status"]),
                Some("missing-homeboy-lab"),
                "task",
                Some(controller.path()),
            )
            .expect("test placement decision"),
            allow_local_fallback: false,
            allow_dirty_lab_workspace: false,
            skip_deps_hydration: false,
            detach_after_handoff: false,
            source_path: Some(controller.path().to_path_buf()),
            job_overrides: runners::LabJobOverrides::default(),
            progress_reporter: crate::commands::agent_task::CookProgressReporter::new(false),
        };

        crate::agents::agent_task_service::AgentTaskCookAttemptDispatcher::dispatch_attempt(
            &dispatcher,
            plan,
            "cook-derived-baseline",
            Some(&capability),
        )
        .expect_err("missing Lab target rejects after source selection");
        let record = agent_task_lifecycle::reconcile_status("cook-derived-baseline")
            .expect("durable attempt");

        assert_eq!(
            record
                .execution_placement_decision()
                .map(|decision| decision.identity.workspace.clone()),
            Some(execution_workspace.path().display().to_string()),
            "the resolved Cook execution worktree takes priority over baseline and controller context"
        );
    });
}

#[test]
fn lab_cook_attempt_attaches_baseline_to_bound_task_not_source_task() {
    let mut plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
        "cook-dirty-baseline",
        vec![serde_json::from_value(serde_json::json!({
            "task_id": "task",
            "executor": { "backend": "fixture" },
            "instructions": "continue",
            "workspace": { "root": "/runner/workspace" }
        }))
        .expect("task")],
    );
    let baseline = serde_json::json!({
        "source_run_id": "cook-dirty-baseline",
        "source_task_id": "prior-task",
        "bound_task_id": "task",
        "baseline_commit": "9876543210987654321098765432109876543210",
        "parent_snapshot_identity": null,
        "baseline_admission": null,
        "baseline_tree": "0123456789012345678901234567890123456789",
        "preexisting_candidate": true,
    });

    super::attach_verified_cook_baseline(
        &mut plan,
        &serde_json::from_value(baseline.clone()).expect("baseline evidence"),
    );
    let serialized = serde_json::to_string(&plan).expect("serialize run plan");
    let run_plan: serde_json::Value = serde_json::from_str(&serialized).expect("parse run plan");

    assert_eq!(run_plan["tasks"][0]["cook_baseline"]["verified"], baseline);
}

/// A recovered gate-feedback retry must hand the Lab its task-bound derived
/// baseline evidence; without it the runner cannot admit the synced checkout.
#[test]
fn recovered_retry_carries_its_task_bound_cook_baseline_to_lab() {
    let plan = |bound: &str| {
        homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "retry",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "cook-gate-fix-2",
                "executor": { "backend": "fixture" },
                "instructions": "continue",
                "workspace": { "root": "/runner/workspace" },
                "cook_baseline": { "verified": {
                    "source_run_id": "source", "source_task_id": "cook",
                    "bound_task_id": bound, "baseline_commit": "commit",
                    "baseline_tree": "tree", "preexisting_candidate": false,
                }},
            }))
            .expect("task")],
        )
    };
    let bound = plan("cook-gate-fix-2");
    assert_eq!(
        super::retry_verified_cook_baseline(&bound),
        bound.tasks[0].verified_cook_baseline()
    );
    assert_eq!(
        super::retry_verified_cook_baseline(&plan("other-task")),
        None
    );
}

#[test]
fn lab_run_retry_leaves_a_cook_child_for_controller_lifecycle() {
    crate::test_support::with_isolated_home(|_| {
        let workspace = tempfile::tempdir().expect("workspace");
        git_init(workspace.path());
        let run_id = "cook-lab-retry-attempt-1";
        let cook_id = "cook-lab-retry";
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            run_id,
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "cook-lab-retry-task",
                "executor": { "backend": "fixture" },
                "instructions": "Repair the Lab Cook compiler",
                "workspace": { "root": workspace.path() }
            }))
            .expect("task")],
        );
        let options = crate::agents::agent_task_service::CookRequest {
            identity: crate::agents::agent_task_service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: run_id.to_string(),
                initial_plan: plan.clone(),
            },
            workspace: crate::agents::agent_task_service::CookWorkspace {
                to_worktree: workspace.path().display().to_string(),
                source_worktree_path: Some(workspace.path().to_path_buf()),
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: crate::agents::agent_task_service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: None,
            },
            gates: Default::default(),
            retry_policy: crate::agents::agent_task_service::CookRetryPolicy { max_attempts: 2 },
            finalization: crate::agents::agent_task_service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Lab Cook retry".to_string(),
                commit_message: "Lab Cook retry".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context:
                homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                    .expect("harvest context"),
        };
        crate::agents::agent_task_service::persist_initial_recipe(&options)
            .expect("persist Cook recipe");
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("persist Cook attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(
            &homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store"),
            cook_id,
            1,
            run_id,
        )
        .expect("bind Cook attempt");
        agent_task_lifecycle::record_pre_execution_failure(
            run_id,
            &plan,
            "gate_environment.preserve",
            &Error::validation_invalid_argument("CARGO_HOME", "unavailable", None, None)
                .with_retryable(true),
        )
        .expect("persist retryable Cook failure");
        let args = ["homeboy", "agent-task", "retry", run_id, "--run"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert!(
            reserved_retry_transport_fixture(&Cli::parse_from(&args), &args)
                .expect("inspect Cook retry route")
                .is_none()
        );
        assert!(
            agent_task_lifecycle::cook_index(cook_id)
                .expect("Cook index")
                .attempts
                .iter()
                .all(|attempt| attempt.run_id == run_id),
            "the router must not reserve a standalone retry before Cook resumes it"
        );
    });
}

#[test]
fn recovered_terminal_work_waits_for_an_existing_claim_instead_of_reporting_completion() {
    use crate::agents::agent_task_service::{WorkJobHandler, WorkJobInvocation, WorkJobStep};

    crate::test_support::with_isolated_home(|_| {
        let workspace = tempfile::tempdir().expect("workspace");
        git_init(workspace.path());
        let cook_id = "cook-shared-terminal-claim";
        let run_id = "cook-shared-terminal-claim-attempt-1";
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            run_id,
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "provider",
                "executor": { "backend": "fixture" },
                "instructions": "terminal continuation",
                "workspace": { "root": workspace.path() }
            }))
            .expect("task")],
        );
        let options = crate::agents::agent_task_service::CookRequest {
            identity: crate::agents::agent_task_service::CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: run_id.to_string(),
                initial_plan: plan.clone(),
            },
            workspace: crate::agents::agent_task_service::CookWorkspace {
                to_worktree: workspace.path().display().to_string(),
                source_worktree_path: Some(workspace.path().to_path_buf()),
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: crate::agents::agent_task_service::CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: None,
            },
            gates: Default::default(),
            retry_policy: crate::agents::agent_task_service::CookRetryPolicy { max_attempts: 1 },
            finalization: crate::agents::agent_task_service::CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Terminal claim".to_string(),
                commit_message: "test".to_string(),
                protected_branches: Vec::new(),
            },
            harvest_context:
                homeboy::agents::agent_task_scheduler::HarvestExecutionContext::from_current_process()
                    .expect("harvest context"),
        };
        let store = crate::agents::agent_task_service::CookRecipeStore::from_current_data_root()
            .expect("recipe store");
        store
            .persist_initial_recipe(&options)
            .expect("persist recipe");
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("persist attempt");
        store
            .enqueue_terminal_continuation(cook_id, run_id)
            .expect("enqueue continuation");
        let checkpoint = serde_json::json!({
            "schema": "homeboy/terminal-cook-continuation-request/v1",
            "cook_id": cook_id,
            "run_id": run_id,
            "generation": 0,
        });
        let handler = TerminalCookWorkHandler;
        // Model a foreign driver holding the same OS ownership lock. Repeated
        // supervisor ticks must not create workers for this pending record.
        use crate::agents::agent_task_service::ScheduledContinuationGate;
        use fs4::fs_std::FileExt;
        let lock_path = store
            .data_root()
            .join("agent-task-cooks")
            .join(cook_id)
            .join("driver.lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();
        assert!(lock.try_lock_exclusive().unwrap());
        assert_eq!(
            store.scheduled_continuation_gate(cook_id, run_id),
            ScheduledContinuationGate::HeldByLiveOwner
        );
        for _ in 0..3 {
            let waiting = handler
                .advance(checkpoint.clone(), WorkJobInvocation::Resume)
                .unwrap();
            assert!(
                matches!(waiting, WorkJobStep::Continue { checkpoint: next, wait, .. }
                if next == checkpoint && wait == TERMINAL_COOK_WORKER_POLL)
            );
        }
        drop(lock);
        assert_eq!(
            store.scheduled_continuation_gate(cook_id, run_id),
            ScheduledContinuationGate::Ready
        );
        let spawned = handler
            .advance(checkpoint.clone(), WorkJobInvocation::Resume)
            .unwrap();
        let WorkJobStep::Continue {
            checkpoint: spawned,
            ..
        } = spawned
        else {
            panic!("released driver admits one worker");
        };
        let worker = parse_terminal_cook_job(&spawned).unwrap().worker.unwrap();
        // The test executable is not the CLI; only admission/spawning is under test.
        let _ = homeboy::core::process::terminate_process_tree(
            worker.pid,
            homeboy::core::process::PROCESS_TREE_SIGTERM_GRACE,
        );
        let _ = fs::remove_dir_all(worker.outcome_path.parent().unwrap());
        let claim = store
            .claim_continuation_for(cook_id, run_id)
            .unwrap()
            .unwrap();
        let waiting = handler
            .advance(checkpoint.clone(), WorkJobInvocation::Resume)
            .expect("other owner remains active");
        assert!(
            matches!(waiting, WorkJobStep::Continue { checkpoint: next, .. } if next == checkpoint)
        );

        // A retryable failure backs the continuation off. The scheduled job
        // keeps supervising it (bounded poll) instead of failing and stranding
        // the candidate (#15831).
        claim.retry().expect("retryable failure returns the claim");
        let backed_off = handler
            .advance(checkpoint.clone(), WorkJobInvocation::Resume)
            .expect("backed-off retry stays supervised");
        assert!(matches!(
            backed_off,
            WorkJobStep::Continue { checkpoint: ref next, wait, .. }
                if *next == checkpoint
                    && wait > std::time::Duration::from_millis(250)
                    && wait <= crate::agents::agent_task_service::TERMINAL_COOK_RETRY_POLL_MAX
        ));

        // An explicit operator claim ignores the automatic backoff.
        let claim = store
            .claim_continuation_for(cook_id, run_id)
            .expect("claim lookup")
            .expect("operator claim ignores the automatic backoff");
        claim.complete().expect("first owner completes");
        let replay = handler
            .advance(checkpoint, WorkJobInvocation::Resume)
            .expect("completed claim is observed");
        assert!(
            matches!(replay, WorkJobStep::Complete(result) if result["completed"] == true && result["claimed"] == false)
        );
    });
}

/// Spawn a real short-lived process and record it as the continuation worker,
/// publishing `outcome` to its outcome file when given.
fn recorded_terminal_worker(
    dir: &Path,
    seconds: &str,
    outcome: Option<serde_json::Value>,
) -> (std::process::Child, serde_json::Value) {
    let child = std::process::Command::new("sleep")
        .arg(seconds)
        .spawn()
        .expect("spawn worker stand-in");
    let start_identity = homeboy::core::process::process_start_identity(child.id())
        .expect("identity")
        .expect("identity available");
    fs::create_dir_all(dir).unwrap();
    let outcome_path = dir.join("outcome.json");
    if let Some(outcome) = outcome {
        fs::write(
            &outcome_path,
            serde_json::to_vec(&serde_json::json!({
                "schema": TERMINAL_COOK_WORKER_SCHEMA,
                "outcome": outcome,
            }))
            .unwrap(),
        )
        .unwrap();
    }
    let checkpoint = serde_json::json!({
        "schema": "homeboy/terminal-cook-continuation-request/v1",
        "cook_id": "cook-worker",
        "run_id": "cook-worker-attempt-1",
        "generation": 0,
        "worker": {
            "pid": child.id(),
            "start_identity": start_identity,
            "outcome_path": outcome_path,
        },
    });
    (child, checkpoint)
}

#[test]
fn terminal_continuation_runs_in_a_supervised_worker_process() {
    use crate::agents::agent_task_service::{WorkJobHandler, WorkJobInvocation, WorkJobStep};
    use homeboy::core::daemon::controller_job_driver::ControllerJobExecutionOwner;

    crate::test_support::with_isolated_home(|_| {
        let handler = TerminalCookWorkHandler;
        let dir = tempdir().expect("worker dir");

        // A live worker is the job's execution owner: recovery re-adopts it
        // by kernel identity and the supervisor only observes it.
        let (mut live, checkpoint) = recorded_terminal_worker(dir.path(), "30", None);
        assert!(matches!(
            handler.execution_owner(&checkpoint).expect("owner"),
            ControllerJobExecutionOwner::Processes(ref processes) if processes[0].pid == live.id()
        ));
        let observed = handler
            .advance(checkpoint.clone(), WorkJobInvocation::Resume)
            .expect("live worker is observed");
        assert!(
            matches!(observed, WorkJobStep::Continue { checkpoint: ref next, .. } if *next == checkpoint)
        );
        live.kill().unwrap();
        live.wait().unwrap();

        // An exited worker's published outcome settles the job.
        let (mut done, checkpoint) = recorded_terminal_worker(
            dir.path(),
            "0",
            Some(serde_json::json!({ "outcome": "complete", "result": { "exit_code": 0 } })),
        );
        done.wait().unwrap();
        let settled = handler
            .advance(checkpoint, WorkJobInvocation::Resume)
            .expect("published outcome settles");
        assert!(matches!(settled, WorkJobStep::Complete(ref result) if result["exit_code"] == 0));
        assert!(!dir.path().exists());

        let (mut continuing, checkpoint) = recorded_terminal_worker(
            dir.path(),
            "0",
            Some(serde_json::json!({ "outcome": "continue", "wait_ms": 250 })),
        );
        continuing.wait().unwrap();
        assert!(
            matches!(handler.advance(checkpoint, WorkJobInvocation::Resume).unwrap(),
            WorkJobStep::Continue { wait, .. } if wait == Duration::from_millis(250))
        );
        assert!(!dir.path().exists());

        // A failed outcome re-raises the worker's error class.
        let (mut failed, checkpoint) = recorded_terminal_worker(
            dir.path(),
            "0",
            Some(serde_json::json!({
                "outcome": "failed",
                "code": "validation.invalid_argument",
                "message": "bad continuation",
                "details": {},
            })),
        );
        failed.wait().unwrap();
        fs::write(
            dir.path().join("worker.log"),
            format!("{}\ndiagnostic survives\n", "x".repeat(100_000)),
        )
        .unwrap();
        let Err(error) = handler.advance(checkpoint, WorkJobInvocation::Resume) else {
            panic!("failed outcome fails the job");
        };
        assert_eq!(error.message, "bad continuation");
        let tail = error.details["worker_log_tail"].as_str().unwrap();
        assert!(tail.contains("diagnostic survives"));
        assert!(tail.len() < 100_000);
        assert!(!dir.path().exists());

        // A worker that keeps dying without an outcome is a fault: the job
        // fails instead of respawning without bound.
        let (mut crashed, mut checkpoint) = recorded_terminal_worker(dir.path(), "0", None);
        crashed.wait().unwrap();
        checkpoint["interrupted_workers"] =
            serde_json::json!(TERMINAL_COOK_MAX_INTERRUPTED_WORKERS);
        let Err(error) = handler.advance(checkpoint, WorkJobInvocation::Resume) else {
            panic!("repeated crashes fail the job");
        };
        assert!(error.message.contains("without an outcome"));
        assert!(dir.path().exists());
    });
}

#[test]
fn admitted_terminal_continuation_cannot_carry_worker_custody() {
    use crate::agents::agent_task_service::WorkJobHandler;

    let dir = tempdir().expect("worker dir");
    let (mut child, request) = recorded_terminal_worker(dir.path(), "0", None);
    child.wait().unwrap();
    let prepared = TerminalCookWorkHandler.prepare(request).expect("prepare");
    assert!(prepared.get("worker").is_none());
    assert!(prepared.get("interrupted_workers").is_none());
}

#[test]
fn preacceptance_io_failure_becomes_a_typed_no_job_receipt() {
    let io_error = std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "Authorization: Bearer route-fixture-secret",
    );
    let error = Error::internal_io(
        io_error.to_string(),
        Some("submit selected Lab runner job".to_string()),
    )
    .with_source(io_error);

    let wrapped =
        durable_lab_preacceptance_transport_error("cook-route-attempt-1", "homeboy-lab", error);
    let receipt: homeboy_lab_contract::lab::transport_failure::LabTransportAttemptReceipt =
        serde_json::from_value(wrapped.details["lab_transport_attempt_receipt"].clone())
            .expect("typed transport receipt");

    assert_eq!(wrapped.code.as_str(), "runner.lab_transport_failure");
    assert_eq!(receipt.selected_runner, "homeboy-lab");
    assert_eq!(
        receipt.acceptance,
        LabJobAcceptanceDisposition::NoJobAccepted
    );
    assert_eq!(
        receipt.error.kind,
        homeboy_lab_contract::lab::transport_failure::LabTransportErrorKind::BrokenPipe
    );
    assert!(!serde_json::to_string(&wrapped.details)
        .expect("serialize wrapped details")
        .contains("route-fixture-secret"));
}

#[test]
fn detached_retry_materializes_failed_plan_and_persists_bounded_preacceptance_failure() {
    crate::test_support::with_isolated_home(|_| {
        let workspace = tempfile::tempdir().expect("workspace");
        git_init(workspace.path());
        let source_plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "failed-retry-source",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "retry-task",
                "executor": {
                    "backend": "fixture",
                    "config": { "workspace_root": workspace.path() }
                },
                "instructions": "retry",
                "workspace": { "root": workspace.path() }
            }))
            .expect("task")],
        );
        agent_task_lifecycle::submit_plan(&source_plan, Some("failed-run"))
            .expect("source run submitted");
        let failure = Error::internal_unexpected("provider exited before completion");
        agent_task_lifecycle::record_pre_execution_failure(
            "failed-run",
            &source_plan,
            "provider_execution",
            &failure,
        )
        .expect("source failure persisted");
        let store = homeboy::core::observation::ObservationStore::open_initialized()
            .expect("observation store");
        let mut observed = store
            .get_run("failed-run")
            .expect("read source run")
            .expect("source run exists");
        observed.metadata_json["agent_task_run"]["plan_path"] = serde_json::json!(
            "/home/chubes/.local/share/homeboy/agent-task-runs/failed-run/plan.json"
        );
        store
            .upsert_imported_run_preserving_terminal(&observed)
            .expect("mirror runner transport path");

        let normalized = [
            "homeboy",
            "--cwd",
            "/controller/homeboy",
            "agent-task",
            "retry",
            "failed-run",
            "--run",
            "--new-run-id",
            "failed-run-retry-on-lab",
            "--runner",
            "homeboy-lab",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let cli = Cli::parse_from([
            "homeboy",
            "agent-task",
            "retry",
            "failed-run",
            "--run",
            "--new-run-id",
            "failed-run-retry-on-lab",
            "--runner",
            "homeboy-lab",
        ]);
        let handoff = reserved_retry_transport_fixture(&cli, &normalized)
            .expect("retry handoff materialized")
            .expect("retry handoff");

        assert!(!handoff.args.iter().any(|arg| arg == "--cwd"));
        assert_eq!(
            handoff.primary_workspace,
            workspace
                .path()
                .canonicalize()
                .expect("canonical workspace")
        );
        assert!(!handoff.args.iter().any(|arg| arg == "/controller/homeboy"));
        let agent_task_index = handoff
            .args
            .iter()
            .position(|arg| arg == "agent-task")
            .expect("agent task");
        assert_eq!(handoff.args[agent_task_index + 1], "run-plan");
        assert_eq!(handoff.args[agent_task_index + 2], "--plan");
        assert_eq!(handoff.args[agent_task_index + 4], "--record-run-id");
        assert_eq!(handoff.args[agent_task_index + 5], handoff.run_id);
        assert_eq!(handoff.run_id, "failed-run-retry-on-lab");
        let remote_cli = Cli::try_parse_from(&handoff.args).expect("portable run-plan argv");
        let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command: crate::commands::agent_task::AgentTaskCommand::RunPlan(remote),
        }) = &remote_cli.command
        else {
            panic!("Lab handoff must execute the materialized plan, not discover a retry record");
        };
        assert_eq!(
            remote.record_run_id.as_deref(),
            Some(handoff.run_id.as_str())
        );
        let remote_plan: homeboy::agents::agent_task_schedule::AgentTaskPlan =
            serde_json::from_str(&remote.plan).expect("serialized retry plan");
        assert_eq!(remote_plan, handoff.plan);
        assert_eq!(
            remote_plan.tasks[0].workspace.root.as_deref(),
            Some(workspace.path().to_str().expect("workspace utf8"))
        );
        // The emitted command is accepted by the real CLI parser without
        // inventing a global --cwd. The route carries the selected task
        // checkout separately, and workspace staging maps it to the job cwd.
        assert!(remote_cli.detach_after_handoff());
        let replacement =
            agent_task_lifecycle::reconcile_status(&handoff.run_id).expect("replacement");
        assert_eq!(replacement.retry_of(), Some("failed-run"));
        assert_eq!(
            replacement.retry_lineage().unwrap().retry_root.as_deref(),
            Some("failed-run")
        );
        assert_eq!(
            agent_task_lifecycle::reconcile_status("failed-run")
                .expect("source retry lineage")
                .retry_lineage()
                .unwrap()
                .retries,
            ["failed-run-retry-on-lab"]
        );

        // A manual consumer cannot replace the canonical execution intent or
        // its lineage by resubmitting the same reserved run.
        let error = agent_task_lifecycle::submit_plan(&handoff.plan, Some(&handoff.run_id))
            .expect_err("intent-owned replacement refuses manual resubmission");
        assert!(error.message.contains("execution intent owns this run"));
        let resubmitted = agent_task_lifecycle::reconcile_status(&handoff.run_id)
            .expect("resubmitted replacement");
        assert_eq!(resubmitted.retry_of(), Some("failed-run"));
        assert_eq!(
            resubmitted.retry_lineage().unwrap().retry_root.as_deref(),
            Some("failed-run")
        );
        assert_eq!(
            agent_task_lifecycle::reconcile_status("failed-run")
                .expect("source retry lineage remains idempotent")
                .retry_lineage()
                .unwrap()
                .retries,
            ["failed-run-retry-on-lab"]
        );

        stage_retry_lab_handoff_before_preacceptance(Some(&handoff), Some("homeboy-lab"))
            .expect("stage replacement handoff before Lab preacceptance");
        let replacement = agent_task_lifecycle::reconcile_status(&handoff.run_id)
            .expect("staged replacement remains inspectable");
        // Staging binds the controller proxy to its runner. The typed
        // `lab_handoff` is deliberately not written here: since #10855 restored
        // the Lab submission boundary, a pending handoff is only claimed by the
        // submission request itself, so staging cannot pre-announce one.
        assert_eq!(
            replacement.runner_phase().kind,
            Some(homeboy::agents::agent_task_lifecycle::LabRecordKind::LabOffloadControllerProxy)
        );
        assert_eq!(replacement.runner_id().unwrap_or_default(), "homeboy-lab");
        assert!(
            replacement.lab_handoff().is_none(),
            "staging must not claim a handoff the submission has not made"
        );

        let error = persist_retry_handoff_preacceptance_failure(
            &handoff,
            Some("homeboy-lab"),
            Error::internal_unexpected("runner preflight rejected the handoff"),
        );
        assert!(error
            .hints
            .iter()
            .any(|hint| hint.message.contains("agent-task retry")
                && hint.message.contains(&handoff.run_id)));
        let replacement =
            agent_task_lifecycle::reconcile_status(&handoff.run_id).expect("failed retry");
        assert_eq!(
            replacement.state(),
            homeboy_lifecycle_contract::RunExecutionState::Failed
        );
        assert_eq!(
            replacement.runner_phase().failure()["phase"],
            "detached_lab_handoff_preacceptance"
        );
    });
}

#[test]
fn controller_owned_run_materializes_plan_for_lab_execution() {
    crate::test_support::with_isolated_home(|_| {
        let workspace = tempfile::tempdir().expect("workspace");
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "queued-controller-run",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "task",
                "executor": { "backend": "fixture" },
                "instructions": "run this queued task",
                "workspace": { "root": workspace.path() }
            }))
            .expect("task")],
        );
        agent_task_lifecycle::submit_plan(&plan, Some("controller-queued"))
            .expect("submit controller run");
        let args = [
            "homeboy",
            "agent-task",
            "run",
            "controller-queued",
            "--timeout-ms",
            "1200",
            "--runner",
            "homeboy-lab",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let cli = Cli::parse_from(&args);

        let handoff = materialize_agent_task_run_handoff(&cli, &args)
            .expect("materialize run handoff")
            .expect("controller-owned handoff");
        let routed_contract = lab_offload_command_for_materialized_args(&handoff.args)
            .expect("resolve materialized route contract")
            .expect("materialized run-plan remains Lab portable");
        assert_eq!(
            routed_contract.source_path_mode,
            homeboy::core::lab_contract::LabSourcePathMode::CwdOrPathFlag
        );
        assert_eq!(
            routed_contract.workspace_mode_policy,
            homeboy::core::lab_contract::LabWorkspaceModePolicy::ChangedSinceGitElseSnapshot
        );
        let remote_cli = Cli::try_parse_from(&handoff.args).expect("portable run-plan argv");
        let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command: crate::commands::agent_task::AgentTaskCommand::RunPlan(remote),
        }) = remote_cli.command
        else {
            panic!("controller run must execute its materialized plan on Lab");
        };

        assert_eq!(remote.record_run_id.as_deref(), Some("controller-queued"));
        assert_eq!(remote.timeout_ms, Some(1200));
        assert_eq!(
            serde_json::from_str::<homeboy::agents::agent_task_schedule::AgentTaskPlan>(
                &remote.plan
            )
            .expect("serialized plan"),
            plan
        );
        assert_eq!(
            handoff.primary_workspace,
            workspace.path().canonicalize().unwrap()
        );
    });
}

#[test]
fn queued_cook_admission_starts_its_scheduling_daemon_and_blocks_only_when_it_cannot() {
    use homeboy::agents::agent_task_service::with_scheduling_daemon_start;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static STARTS: AtomicUsize = AtomicUsize::new(0);
    crate::test_support::with_isolated_home(|home| {
        let record = agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            "queued-admission-starts-daemon",
            serde_json::json!({ "request_ref": "sha256:fixture" }),
            "queued",
            "admitted to homeboy-lab; waiting for execution scheduling",
        )
        .expect("record unmaterialized admission");
        let cli = Cli::parse_from(["homeboy", "agent-task", "cook", "--prompt", "queued"]);
        assert!(cli.detach_after_handoff());
        let output = home.path().join("admission.json");
        let report = |start: fn() -> homeboy::core::Result<()>| {
            let exit = with_scheduling_daemon_start(start, || {
                report_unmaterialized_cook_admission(
                    &cli,
                    &record,
                    "connected_ready",
                    Some(output.to_str().unwrap()),
                )
            })
            .expect("report admission");
            assert_eq!(exit, 0);
            serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&output).unwrap())
                .unwrap()
        };

        let started = report(|| {
            STARTS.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(
            STARTS.load(Ordering::SeqCst),
            1,
            "admission starts the daemon"
        );
        assert_eq!(started["status"], "pending_resource_admission");
        assert!(started.get("blocker").is_none(), "{started}");

        let failed = report(|| Err(homeboy::core::Error::internal_unexpected("spawn refused")));
        assert_eq!(failed["blocker"]["next_action"], "homeboy daemon recover");
        assert!(
            failed["blocker"]["error"]
                .as_str()
                .is_some_and(|error| error.contains("spawn refused")),
            "{failed}"
        );
    });
}

#[test]
fn unmaterialized_cook_run_stays_controller_local_before_lab_workspace_selection() {
    crate::test_support::with_isolated_home(|_| {
        let run_id = "controller-unmaterialized-cook";
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            run_id,
            serde_json::json!({ "request_ref": "sha256:fixture" }),
            "blocked_runner_unavailable",
            "runner disconnected",
        )
        .expect("record unmaterialized admission");
        let args = [
            "homeboy",
            "agent-task",
            "run",
            run_id,
            "--runner",
            "homeboy-lab",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let cli = Cli::parse_from(&args);

        assert!(
            controller_owns_agent_task_lifecycle_command(&cli)
                .expect("resolve controller-owned admission"),
            "the router must not select a Lab workspace for an unmaterialized parent"
        );
        let error = materialize_agent_task_run_handoff(&cli, &args)
            .expect_err("a bypassed route still refuses ordinary run before workspace selection");
        assert!(error.message.contains("fenced resume path"));
        assert!(error
            .hints
            .iter()
            .any(|hint| { hint.message == format!("Run `homeboy agent-task recover {run_id}`.") }));
    });
}

/// `controller_owned_run_materializes_plan_for_lab_execution` proves the run
/// handoff takes its checkout from this decision.
#[test]
fn controller_owned_run_requires_exactly_one_plan_workspace() {
    let first = tempfile::tempdir().expect("first workspace");
    let second = tempfile::tempdir().expect("second workspace");
    for (case, workspaces, expected) in [
        ("none", vec![None], "requires exactly one task workspace"),
        (
            "two",
            vec![Some(first.path()), Some(second.path())],
            "multiple task workspaces",
        ),
    ] {
        let tasks = workspaces
            .into_iter()
            .enumerate()
            .map(|(index, root)| {
                let mut task = serde_json::json!({
                    "task_id": format!("task-{index}"),
                    "executor": { "backend": "fixture" },
                    "instructions": "run this queued task"
                });
                if let Some(root) = root {
                    task["workspace"] = serde_json::json!({ "root": root });
                }
                serde_json::from_value(task).expect("task")
            })
            .collect();
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(case, tasks);

        let error = plan_primary_workspace(&plan).expect_err(case);

        assert_eq!(error.details["field"], "workspace", "{case}");
        assert!(
            error.message.contains(expected),
            "{case}: {}",
            error.message
        );
    }
}

#[test]
fn lab_owned_retry_is_not_read_from_the_controller_store() {
    crate::test_support::with_isolated_home(|_| {
        let args = [
            "homeboy",
            "agent-task",
            "retry",
            "lab-owned-failed-run",
            "--run",
            "--runner",
            "homeboy-lab",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let cli = Cli::parse_from(&args);

        assert!(reserved_retry_transport_fixture(&cli, &args)
            .expect("runner-owned retry stays portable")
            .is_none());
    });
}

#[test]
fn explicit_local_cook_does_not_enter_lab_attempt_dispatch() {
    let cli = Cli::parse_from([
        "homeboy",
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@local",
        "--verify",
        "true",
        "--prompt",
        "keep this local",
    ]);

    assert!(run_split_placement_cook(
        &cli,
        None,
        &crate::cli_runtime::placement_directive(&cli, Some("homeboy-lab"), false),
        None,
    )
    .expect("local placement bypasses Lab cook dispatch")
    .is_none());
}

#[test]
fn detached_cook_without_a_lab_runner_does_not_fall_back_to_local_execution() {
    let cli = Cli::parse_from([
        "homeboy",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@remote",
        "--verify",
        "true",
        "--prompt",
        "queue this remotely",
    ]);

    let error = run_split_placement_cook(
        &cli,
        None,
        &crate::cli_runtime::placement_directive(&cli, None, false),
        None,
    )
    .expect_err("detached Cook must require a remote runner");
    assert!(error
        .message
        .contains("controller-local execution was not authorized"));
}

/// The refusal names the controller/daemon build skew and the action that
/// converges it, not only that controller-local execution was not authorized.
#[test]
fn detached_cook_refusal_names_the_version_skew_and_its_fix() {
    let cli = Cli::parse_from([
        "homeboy",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@remote",
        "--verify",
        "true",
        "--prompt",
        "queue this remotely",
    ]);
    let skew = crate::runner::runners::RunnerVersionSkew::compare(
        "homeboy 0.554.18+e1d3bf4e1ed9",
        "homeboy 0.554.18+a382ec300c65",
    )
    .expect("comparable builds");

    let error = super::detached_cook_without_lab_runner(
        &crate::cli_runtime::placement_directive(&cli, None, false),
        &[("homeboy-lab".to_string(), skew)],
    );

    assert!(error
        .message
        .contains("controller-local execution was not authorized"));
    assert!(
        error
            .message
            .contains("skew=build_differs (0.554.18+e1d3bf4e1ed9 != 0.554.18+a382ec300c65)"),
        "{}",
        error.message
    );
    assert!(error
        .message
        .contains("homeboy runner dev-sync homeboy-lab"));
    let tried = serde_json::to_string(&error.details).expect("details");
    assert!(
        tried.contains("homeboy upgrade --version v0.554.18"),
        "{tried}"
    );
}

#[test]
fn lab_cook_retry_refuses_terminal_unmaterialized_admission_without_a_workspace() {
    crate::test_support::with_isolated_home(|_| {
        let admission_args = [
            "homeboy",
            "agent-task",
            "cook",
            "--repo",
            "homeboy",
            "--task-url",
            "https://github.com/Extra-Chill/homeboy/issues/11291",
            "--to-worktree",
            "homeboy@fix-issue-11291-homeboy",
            "--verify",
            "true",
            "--backend",
            "fixture",
            "--prompt",
            "retry this task",
            "--run-id",
            "failed-run",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let staged = stage_cook_admission_inputs(&admission_args, "failed-run", None, None)
            .expect("stage replay intent");
        let intent = staged
            .intent
            .as_ref()
            .expect("staged replay intent")
            .clone();
        let binding = serde_json::json!({
            "schema": "homeboy/unmaterialized-cook-binding/v1",
            "request_ref": "sha256:failed-run-request",
            "source": { "repository": "homeboy" },
            "base": "main",
            "head": "fix/issue-11291-homeboy",
            "worktree_ref": "homeboy@fix-issue-11291-homeboy",
            "provider_runtime_refs": {
                "backend": "fixture",
                "selector": null,
                "model": null,
            },
            "retry": { "provider_rotations": 0 },
            "admission_inputs": intent,
            "input_publication": {
                "state": "staged",
                "staging_root": staged.staging_root,
                "published_root": staged.published_root,
            },
        });
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            "failed-run",
            binding.clone(),
            "blocked_runner_unavailable",
            "Lab rejected the initial attempt",
        )
        .expect("submit unmaterialized admission");
        staged.retain_for_recovery();
        agent_task_lifecycle::recover_unmaterialized_cook_input_publication_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store"),
            "failed-run",
        )
        .expect("publish replay inputs");
        agent_task_lifecycle::fail_detached_cook_handoff_parent_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store"),
            "failed-run",
            "bounded Lab admission retry budget exhausted",
        )
        .expect("terminalize exhausted admission");

        let retry_args = [
            "homeboy",
            "--placement",
            "lab",
            "agent-task",
            "retry",
            "failed-run",
            "--new-run-id",
            "recovered-run",
            "--run",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let retry_cli = Cli::parse_from(&retry_args);
        assert_eq!(
            route_after_parse_with_provenance(&retry_cli, &retry_args, None, None, None)
                .expect("terminal admission retry stays controller-owned"),
            None
        );
        homeboy::agents::agent_task_service::with_scheduling_daemon_start(
            || Ok(()),
            || {
                homeboy::agents::orchestration::execute_action_from_current_environment(
            "failed-run",
            &homeboy_control_plane_contract::ControlPlaneActionRequest {
                schema: homeboy_control_plane_contract::CONTROL_PLANE_ACTION_REQUEST_SCHEMA
                    .to_string(),
                effect_id: homeboy_control_plane_contract::EffectId(
                    "fixture:failed-run:retry:recover-terminal-admission".to_string(),
                ),
                action: homeboy_control_plane_contract::ControlPlaneAction::Retry,
                idempotency_key: "recover-terminal-admission".to_string(),
                actor: "homeboy-cli".to_string(),
                expected_updated_at: None,
                parameters: homeboy_control_plane_contract::ControlPlaneActionPayload {
                    schema: homeboy_control_plane_contract::CONTROL_PLANE_RETRY_PARAMETERS_SCHEMA
                        .to_string(),
                    data: serde_json::json!({
                        "new_run_id": "recovered-run",
                        "force": false,
                    }),
                },
                confirmed: true,
            },
        )
            },
        )
        .expect_err("an unmaterialized admission has no retry execution owner");
        assert!(agent_task_lifecycle::exact_record("recovered-run").is_err());
    });
}

#[test]
fn retry_handoff_refuses_multiple_task_workspaces() {
    crate::test_support::with_isolated_home(|_| {
        let first = tempfile::tempdir().expect("first workspace");
        let second = tempfile::tempdir().expect("second workspace");
        git_init(first.path());
        git_init(second.path());
        let task = |id: &str, root: &Path| {
            serde_json::from_value(serde_json::json!({
                "task_id": id,
                "executor": { "backend": "fixture" },
                "instructions": "retry",
                "workspace": { "root": root }
            }))
            .expect("task")
        };
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "multiple-workspaces",
            vec![task("first", first.path()), task("second", second.path())],
        );
        agent_task_lifecycle::submit_plan(&plan, Some("failed-run")).expect("source plan");
        let source_plan = agent_task_lifecycle::load_plan("failed-run").expect("source plan");
        agent_task_lifecycle::record_pre_execution_failure(
            "failed-run",
            &source_plan,
            "provider_execution",
            &Error::internal_unexpected("failed"),
        )
        .expect("source failure");
        let normalized = ["homeboy", "agent-task", "retry", "failed-run", "--run"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let cli = Cli::parse_from(&normalized);

        let error = match reserved_retry_transport_fixture(&cli, &normalized) {
            Ok(_) => panic!("multiple workspaces must fail closed"),
            Err(error) => error,
        };
        assert!(error.message.contains("multiple task workspaces"));
        assert!(agent_task_lifecycle::reconcile_status("failed-run-retry-1").is_err());
    });
}

#[test]
fn retry_handoff_restores_distinct_cook_candidate_source_after_baseline_cleanup() {
    crate::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().expect("candidate source workspace");
        let managed = tempfile::tempdir().expect("managed task workspace");
        let baseline = source.path().join("temporary-baseline");
        git_init(source.path());
        git_init(managed.path());
        std::fs::create_dir(&baseline).expect("create temporary baseline");
        std::fs::remove_dir(&baseline).expect("clean temporary baseline");

        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "cook-distinct-source",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "retry-task",
                "executor": { "backend": "fixture" },
                "instructions": "retry the dirty candidate",
                "workspace": {
                    "root": baseline,
                    "kind": "homeboy-worktree",
                    "materialization": {
                        "kind": "homeboy-worktree",
                        "id": "managed@cook-distinct-source",
                        "root": managed.path(),
                        "branch": "fix/cook-distinct-source",
                    }
                },
                "metadata": {
                    "cook_continuation_workspace": {
                        "candidate_source_root": source.path(),
                        "task_workspace": {
                            "root": managed.path(),
                            "kind": "homeboy-worktree",
                            "materialization": {
                                "kind": "homeboy-worktree",
                                "id": "managed@cook-distinct-source",
                                "root": managed.path(),
                                "branch": "fix/cook-distinct-source",
                            }
                        }
                    }
                },
                "cook_baseline": {
                    "initial_candidate": {
                        "source_root": source.path(),
                        "commit": "fixture-commit",
                        "tree": "fixture-tree",
                    }
                }
            }))
            .expect("task")],
        );
        agent_task_lifecycle::submit_plan(&plan, Some("failed-run")).expect("source plan");
        agent_task_lifecycle::record_pre_execution_failure(
            "failed-run",
            &plan,
            "controller_admission",
            &Error::internal_unexpected("Lab rejected the initial attempt"),
        )
        .expect("source failure");

        let normalized = ["homeboy", "agent-task", "retry", "failed-run", "--run"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let cli = Cli::parse_from(&normalized);
        let handoff = reserved_retry_transport_fixture(&cli, &normalized)
            .expect("retry handoff materialized")
            .expect("retry handoff");

        assert_eq!(
            handoff.primary_workspace,
            source.path().canonicalize().expect("candidate source root")
        );
        assert_eq!(
            handoff.plan.tasks[0].workspace.root.as_deref(),
            Some(source.path().to_str().expect("source path"))
        );
        assert_eq!(
            WorkspaceEvidence::Continuation
                .get(&handoff.plan.tasks[0].metadata)
                .unwrap_or(&serde_json::Value::Null)["task_workspace"]["root"],
            serde_json::json!(managed.path())
        );
    });
}

#[test]
fn retry_prefers_managed_worktree_over_cleaned_up_ephemeral_baseline() {
    crate::test_support::with_isolated_home(|_| {
        // The authoritative managed worktree the cook was anchored to. It
        // outlives the attempt and stays a real git checkout.
        let managed = tempfile::tempdir().expect("managed worktree");
        git_init(managed.path());
        homeboy::core::worktree::adopt(homeboy::core::worktree::WorktreeAdoptOptions {
            handle: "fixture@cook".to_string(),
            path: managed.path().display().to_string(),
            kind: None,
            provenance: None,
        })
        .expect("adopt managed worktree");

        // The ephemeral initial-baseline directory the original plan recorded
        // as workspace.root, then cleaned up before retry.
        let ephemeral = tempfile::tempdir().expect("ephemeral baseline");
        let ephemeral_root = ephemeral.path().to_path_buf();
        git_init(&ephemeral_root);
        drop(ephemeral); // simulate baseline cleanup: the path no longer exists.
        assert!(!ephemeral_root.exists());

        // The persisted task still carries both the dead ephemeral root and the
        // durable managed worktree handle (its slug).
        let task: homeboy::agents::agent_task::AgentTaskRequest =
            serde_json::from_value(serde_json::json!({
                "task_id": "cook-task",
                "executor": { "backend": "fixture" },
                "instructions": "retry",
                "workspace": { "root": ephemeral_root, "slug": "fixture@cook" }
            }))
            .expect("task");
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "cleaned-up-baseline",
            vec![task],
        );

        let resolved = retry_plan_primary_workspace(&plan)
            .expect("retry resolves the managed worktree despite the cleaned-up baseline");
        let expected = homeboy::core::git::repo_root(managed.path()).expect("managed git root");
        assert_eq!(
            resolved, expected,
            "retry must continue against the managed worktree, never the deleted ephemeral baseline"
        );
    });
}

#[test]
fn retry_reports_recoverable_state_when_the_managed_worktree_is_gone() {
    crate::test_support::with_isolated_home(|_| {
        // A managed worktree was recorded, then its checkout removed from disk
        // while the record still points at it.
        let managed = tempfile::tempdir().expect("managed worktree");
        let managed_path = managed.path().to_path_buf();
        git_init(&managed_path);
        homeboy::core::worktree::adopt(homeboy::core::worktree::WorktreeAdoptOptions {
            handle: "fixture@gone".to_string(),
            path: managed_path.display().to_string(),
            kind: None,
            provenance: None,
        })
        .expect("adopt managed worktree");
        drop(managed);
        assert!(!managed_path.exists());

        let task: homeboy::agents::agent_task::AgentTaskRequest =
            serde_json::from_value(serde_json::json!({
                "task_id": "cook-task",
                "executor": { "backend": "fixture" },
                "instructions": "retry",
                "workspace": { "slug": "fixture@gone" }
            }))
            .expect("task");
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "missing-worktree",
            vec![task],
        );

        let error = retry_plan_primary_workspace(&plan)
            .expect_err("a missing managed worktree must return a precise recoverable state");
        assert!(
            error.message.contains("points at a missing checkout"),
            "unexpected error: {}",
            error.message
        );
    });
}

#[test]
fn retry_handoff_identifies_an_original_plan_without_a_workspace() {
    crate::test_support::with_isolated_home(|_| {
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            "missing-workspace",
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "retry-task",
                "executor": { "backend": "fixture" },
                "instructions": "retry"
            }))
            .expect("task")],
        );
        agent_task_lifecycle::submit_plan(&plan, Some("failed-run")).expect("source plan");
        let source_plan = agent_task_lifecycle::load_plan("failed-run").expect("source plan");
        agent_task_lifecycle::record_pre_execution_failure(
            "failed-run",
            &source_plan,
            "provider_execution",
            &Error::internal_unexpected("failed"),
        )
        .expect("source failure");
        let normalized = ["homeboy", "agent-task", "retry", "failed-run", "--run"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        let cli = Cli::parse_from(&normalized);

        let error = match reserved_retry_transport_fixture(&cli, &normalized) {
            Ok(_) => panic!("missing original workspace must fail before creating a retry"),
            Err(error) => error,
        };

        assert!(error.message.contains("original persisted plan has none"));
        assert!(agent_task_lifecycle::reconcile_status("failed-run-retry-1").is_err());
    });
}

#[test]
fn runner_rig_source_management_remote_preflight_strips_controller_globals() {
    let normalized = vec![
        "homeboy".to_string(),
        "rig".to_string(),
        "install".to_string(),
        "list".to_string(),
        "--runner".to_string(),
        "homeboy-lab".to_string(),
        "--output=./sources.json".to_string(),
        "--placement".to_string(),
        "lab-or-local".to_string(),
        "--placement=lab".to_string(),
        "--wait".to_string(),
    ];

    let command = runner_rig_source_management_command("/usr/local/bin/homeboy", &normalized);
    let preflight = strip_rig_source_management_local_wrapper_flags(&command);

    assert_eq!(
        preflight,
        vec![
            "/usr/local/bin/homeboy".to_string(),
            "rig".to_string(),
            "install".to_string(),
            "list".to_string(),
        ]
    );
}

#[test]
fn runner_rig_source_management_translates_local_subdir_paths() {
    let command = vec![
        "/runner/bin/homeboy".to_string(),
        "rig".to_string(),
        "install".to_string(),
        "/Users/chubes/Developer/homeboy-rigs@run/WordPress/static-site-importer".to_string(),
    ];

    let translated = translate_command_path_prefix(
        &command,
        std::path::Path::new("/Users/chubes/Developer/homeboy-rigs@run"),
        "/home/chubes/Developer/_lab_workspaces/homeboy-rigs-run-abc",
    );

    assert_eq!(
        translated[3],
        "/home/chubes/Developer/_lab_workspaces/homeboy-rigs-run-abc/WordPress/static-site-importer"
    );
}

#[test]
fn rig_install_source_arg_finds_positional_source_only_for_install() {
    let source = "/Users/chubes/Developer/homeboy-rigs@run/WordPress/static-site-importer";
    for (args, expected) in [
        (
            vec![
                "rig",
                "install",
                "--id",
                "static-site-importer",
                "--reinstall",
                source,
                "--all",
            ],
            Some(source),
        ),
        (vec!["rig", "install", "list"], None),
    ] {
        let command = std::iter::once("/runner/bin/homeboy")
            .chain(args)
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert_eq!(rig_install_source_arg(&command).as_deref(), expected);
    }
}

#[test]
fn rig_install_source_sync_root_skips_git_url_and_missing_paths() {
    let git_url = vec![
        "/runner/bin/homeboy".to_string(),
        "rig".to_string(),
        "install".to_string(),
        "https://github.com/Extra-Chill/homeboy-rigs.git".to_string(),
    ];
    assert_eq!(rig_install_source_sync_root(&git_url), None);

    let missing = vec![
        "/runner/bin/homeboy".to_string(),
        "rig".to_string(),
        "install".to_string(),
        "/Users/chubes/Developer/does-not-exist-rig-package-6964".to_string(),
    ];
    assert_eq!(rig_install_source_sync_root(&missing), None);
}

#[test]
fn batch_fanout_exposes_placement_arguments() {
    // Placement travels to each child Cook, so hiding these made a
    // load-bearing flag undiscoverable.
    for path in [["agent-task", "fanout", "cook-batch"]] {
        let command = homeboy::cli_surface::Cli::command_with_scoped_lab_args();
        let leaf = path.iter().fold(&command, |command, segment| {
            command
                .get_subcommands()
                .find(|candidate| candidate.get_name() == *segment)
                .unwrap_or_else(|| panic!("{segment} subcommand exists"))
        });
        for flag in ["placement", "runner"] {
            let arg = leaf
                .get_arguments()
                .find(|arg| arg.get_id() == flag)
                .unwrap_or_else(|| panic!("{} exposes --{flag}", path.join(" ")));
            assert!(
                !arg.is_hide_set(),
                "{} must advertise --{flag}",
                path.join(" ")
            );
        }
    }
}

/// #9373: docs recommend global `--placement lab` for Cook waves, so a cook
/// that CAN be served is never refused, `lab-or-local` keeps falling back, and
/// batch fanout resolves Lab placement through the same contract.
#[test]
fn split_placement_refuses_lab_only_when_no_runner_can_serve_it() {
    let cook = |placement: &'static str| {
        vec![
            "homeboy",
            "--placement",
            placement,
            "agent-task",
            "cook",
            "--to-worktree",
            "fixture@wave",
            "--verify",
            "true",
            "--prompt",
            "route this attempt",
        ]
    };
    let batch = vec![
        "homeboy",
        "--placement",
        "lab",
        "agent-task",
        "fanout",
        "cook-batch",
        "https://github.com/o/r/issues/1",
        "https://github.com/o/r/issues/2",
        "--repo",
        "r",
        "--verify",
        "cargo test",
        "--run-plan",
    ];
    for (argv, runner, refused) in [
        (cook("lab"), Some("homeboy-lab"), false),
        (cook("lab-or-local"), None, false),
        (cook("lab"), None, true),
        (batch.clone(), None, true),
    ] {
        let cli = Cli::parse_from(&argv);
        assert_eq!(
            split_placement_lab_runner_unavailable_error(&cli.command, cli.placement, runner, None)
                .is_some(),
            refused,
            "{argv:?} runner={runner:?}"
        );
    }
    assert_eq!(
        split_placement_coordinator_label(&Cli::parse_from(&batch).command),
        Some("agent-task fanout cook-batch --run-plan")
    );
}

#[test]
fn cook_admission_placement_is_independent_of_wait_policy() {
    use homeboy::core::parsed_command_preflight::{
        DeferredWorkloadDecision, FallbackDirective, ParsedCommandPreflightResult,
        ResourceAdmissionDecision, ResourceAdmissionEvidence, ResourceHeat,
    };

    let preflight = |cli: &Cli, fallback| {
        let normalized = vec!["homeboy".to_string()];
        let mut result = ParsedCommandPreflightResult::new(
            normalized.clone(),
            resource_policy::parsed_command_preflight_input(cli, &normalized),
            None,
            None,
            DeferredWorkloadDecision::NotApplicable,
            fallback,
            crate::cli_runtime::placement_directive(cli, None, false),
            None,
        );
        result.resource_admission = ResourceAdmissionDecision::Rejected {
            label: "cook".to_string(),
            engages_at: ResourceHeat::Warm,
            evidence: ResourceAdmissionEvidence::Observed {
                pressure: ResourceHeat::Warm,
            },
        };
        result
    };
    let queued = Cli::parse_from([
        "homeboy",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@queue",
        "--verify",
        "true",
        "--prompt",
        "queue this on Lab",
    ]);
    assert!(cook_requires_unmaterialized_admission(
        &queued,
        &preflight(&queued, FallbackDirective::None),
    ));
    for wait in [false, true] {
        let mut argv = vec![
            "homeboy",
            "--runner",
            "lab",
            "agent-task",
            "cook",
            "--prompt",
            "durable Lab work",
        ];
        if wait {
            argv.push("--wait");
        }
        let cli = Cli::parse_from(argv);
        assert_eq!(cli.detach_after_handoff(), !wait);
        assert!(cook_requires_unmaterialized_admission(
            &cli,
            &preflight(&cli, FallbackDirective::None)
        ));

        let mut argv = vec![
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "admitted local work",
        ];
        if wait {
            argv.push("--wait");
        }
        let cli = Cli::parse_from(argv);
        let mut admitted = preflight(&cli, FallbackDirective::None);
        admitted.resource_admission = ResourceAdmissionDecision::Admitted;
        assert!(!cook_requires_unmaterialized_admission(&cli, &admitted));
    }

    let local = Cli::parse_from([
        "homeboy",
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@local",
        "--verify",
        "true",
        "--prompt",
        "remain local",
    ]);
    assert!(!cook_requires_unmaterialized_admission(
        &local,
        &preflight(&local, FallbackDirective::None),
    ));

    let fallback = Cli::parse_from([
        "homeboy",
        "--placement",
        "lab-or-local",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@fallback",
        "--verify",
        "true",
        "--prompt",
        "run locally when Lab is unavailable",
    ]);
    assert!(!cook_requires_unmaterialized_admission(
        &fallback,
        &preflight(&fallback, FallbackDirective::None),
    ));

    let automatic = Cli::parse_from([
        "homeboy",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@stale-refresh-timeout",
        "--verify",
        "true",
        "--prompt",
        "wait for a confirmed placement",
    ]);
    assert!(cook_requires_unmaterialized_admission(
        &automatic,
        &preflight(&automatic, FallbackDirective::None),
    ));
    assert!(!cook_requires_unmaterialized_admission(
        &automatic,
        &preflight(&automatic, FallbackDirective::LocalCapacity),
    ));
}

#[test]
fn cook_admission_and_handoff_validate_before_destination_io() {
    crate::test_support::with_isolated_home(|_| {
        for queue_only in [false, true] {
            let mut argv = vec![
                "homeboy",
                "agent-task",
                "cook",
                "--backend",
                "fixture",
                "--prompt",
                "fix",
                "--to-worktree",
                "fixture@missing",
                "--no-finalize",
            ];
            if queue_only {
                argv.push("--queue-only");
            }
            let cli = Cli::parse_from(&argv);
            let admission = resolve_owned_cook_admission(&cli, None)
                .err()
                .expect("invalid request cannot be queued");
            let handoff = run_split_placement_cook_with_runtime(
                &cli,
                None,
                &crate::cli_runtime::placement_directive(&cli, Some("fixture-lab"), false),
                None,
                None,
                None,
            )
            .expect_err("invalid request cannot be handed off");
            for error in [admission, handoff] {
                if queue_only {
                    assert!(error
                        .message
                        .contains("cannot queue its controller-owned lifecycle"));
                } else {
                    let missing = error.details["args"]
                        .as_array()
                        .expect("creation requirements");
                    assert_eq!(missing.len(), 2);
                    assert!(missing[0].as_str().unwrap().starts_with("--repo <repo>"));
                    assert!(missing[1].as_str().unwrap().starts_with("--head <branch>"));
                }
            }
        }
    });
}

/// The Lab route enters `run_cook` directly, so the `--after` wait must hold it
/// there too (#20963). A prerequisite that cannot succeed proves the wait ran.
#[test]
fn a_lab_cook_waits_for_its_after_prerequisites() {
    crate::test_support::with_isolated_home(|_| {
        let cli = Cli::parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--backend",
            "fixture",
            "--prompt",
            "fix",
            "--to-worktree",
            "fixture@missing",
            "--no-finalize",
            "--run-id",
            "agent-task-lab-after",
            "--after",
            "agent-task-missing-upstream",
        ]);
        let error = run_split_placement_cook_with_runtime(
            &cli,
            None,
            &crate::cli_runtime::placement_directive(&cli, Some("fixture-lab"), false),
            None,
            None,
            None,
        )
        .expect_err("an unmet prerequisite stops the Lab Cook");
        assert!(
            error
                .message
                .contains("Cook blocked: prerequisite agent-task-missing-upstream failed"),
            "{}",
            error.message
        );
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        let wait = homeboy::agents::agent_task_prerequisites::read_cook_prerequisites(
            &store,
            "agent-task-lab-after",
        )
        .expect("the Lab Cook records its wait");
        assert_eq!(
            wait.state,
            homeboy::agents::agent_task_prerequisites::PrerequisiteWaitState::Blocked
        );
    });
}

#[test]
fn unmaterialized_cook_admission_maps_runner_readiness_to_honest_states() {
    let readiness = |state: &str, reasons: &[&str]| {
        homeboy::core::parsed_command_preflight::LabReadinessSnapshot {
            state: state.to_string(),
            selected_runner_id: Some("lab-a".to_string()),
            available_runner_ids: Vec::new(),
            reasons: reasons.iter().map(|reason| reason.to_string()).collect(),
            remediation_commands: Vec::new(),
            repair_admitted_runner_ids: Vec::new(),
        }
    };
    let unavailable = "no eligible Lab runner is currently available".to_string();
    assert_eq!(
        unmaterialized_admission_state(Some(&readiness("connected_ready", &[]))),
        (
            "queued",
            "admitted to lab-a; waiting for execution scheduling".to_string()
        ),
        "a ready runner is scheduling, never unavailable"
    );
    assert_eq!(
        unmaterialized_admission_state(Some(&readiness("capacity_blocked", &[]))),
        (
            "queued",
            "lab-a is not admitting yet (capacity_blocked); waiting".to_string()
        )
    );
    // Host pressure with free slots is not "at capacity" (#18377).
    assert_eq!(
        unmaterialized_admission_state(Some(&readiness("capacity_blocked", &["pressure"]))),
        (
            "queued",
            "lab-a is under host resource pressure; waiting for it to clear".to_string()
        )
    );
    assert_eq!(
        cook_runner_readiness_label(Some(&readiness("capacity_blocked", &["pressure"]))),
        "pressure_blocked"
    );
    // Pressure binds over exhausted slots: it keeps refusing after a slot
    // frees (#20378, 18.3c).
    assert_eq!(
        cook_runner_readiness_label(Some(&readiness(
            "capacity_blocked",
            &["capacity_reached", "pressure"]
        ))),
        "pressure_blocked"
    );
    assert_eq!(
        cook_runner_readiness_label(Some(&readiness("connected_ready", &[]))),
        "connected_ready"
    );
    assert_eq!(cook_runner_readiness_label(None), "absent");
    assert_eq!(
        unmaterialized_admission_state(Some(&readiness("stale", &["lab-a admission is stale"]))),
        (
            "blocked_runner_stale",
            "lab-a admission is stale".to_string()
        )
    );
    assert_eq!(
        unmaterialized_admission_state(Some(&readiness("disconnected", &[]))),
        ("blocked_runner_unavailable", unavailable.clone())
    );
    assert_eq!(
        unmaterialized_admission_state(None),
        ("blocked_runner_unavailable", unavailable)
    );
}

/// #20378 (18.3d): the Cook preview admission, the unmaterialized detached
/// admission status, and the verdict owner agree for every readiness state.
/// `connected_ineligible` / `readiness_unobserved` wait, and a missing
/// capability refuses even while the runner is `capacity_blocked`.
#[test]
fn cook_readiness_projections_agree_with_the_admission_verdict() {
    use homeboy::core::admission_verdict::AdmissionVerdict;
    use homeboy::core::parsed_command_preflight::{
        captured_result, isolate_captured_result_for_test, LabReadinessSnapshot,
        READINESS_UNOBSERVED,
    };
    crate::test_support::with_isolated_home(|_| {
        let _scope = isolate_captured_result_for_test();
        let cli = Cli::try_parse_from([
            "homeboy",
            "--placement",
            "lab",
            "agent-task",
            "cook",
            "--preview",
        ])
        .unwrap();
        crate::cli_runtime::capture_admitted_runner_preflight_for_test(&cli, "lab-a");
        let base = captured_result().expect("captured Lab preflight");
        for (state, reasons) in [
            ("connected_ready", &[][..]),
            ("capacity_blocked", &[][..]),
            ("capacity_blocked", &["pressure"][..]),
            ("capacity_blocked", &["capacity_reached", "pressure"][..]),
            (
                "capacity_blocked",
                &["required_capabilities_unavailable"][..],
            ),
            ("connected_ineligible", &["daemon_unverified"][..]),
            (READINESS_UNOBSERVED, &["status_probe_timeout"][..]),
            ("stale", &["lab-a admission is stale"][..]),
            ("disconnected", &["not_connected"][..]),
            ("absent", &[][..]),
        ] {
            let readiness = LabReadinessSnapshot {
                state: state.to_string(),
                selected_runner_id: Some("lab-a".to_string()),
                available_runner_ids: vec!["lab-a".to_string()],
                reasons: reasons.iter().map(|reason| reason.to_string()).collect(),
                remediation_commands: Vec::new(),
                repair_admitted_runner_ids: Vec::new(),
            };
            let mut result = base.clone();
            result.lab_readiness = Some(readiness.clone());
            let verdict = AdmissionVerdict::for_lab_readiness(&readiness);
            let preview = cook_admission_decision(&result);
            let (status, _) = unmaterialized_admission_state(Some(&readiness));
            let agrees = match &verdict {
                AdmissionVerdict::Admit => {
                    preview == CookAdmissionDecision::Admitted && status == "queued"
                }
                AdmissionVerdict::Wait { .. } => {
                    matches!(preview, CookAdmissionDecision::Indeterminate { .. })
                        && status == "queued"
                }
                AdmissionVerdict::Refuse { .. } => {
                    matches!(preview, CookAdmissionDecision::Blocked { .. })
                        && status.starts_with("blocked_runner_")
                }
            };
            assert!(
                agrees,
                "{state} {reasons:?}: verdict {verdict:?}, preview {preview:?}, status {status}"
            );
        }
    });
}

#[test]
fn admission_capability_contract_accepts_runtime_or_capability_and_rejects_missing() {
    let inventory = runners::RunnerCapabilities {
        schema: runners::RUNNER_CAPABILITIES_SCHEMA.to_string(),
        runner_id: "runner-a".to_string(),
        runtime_ids: ["runtime-a".to_string()].into_iter().collect(),
        capabilities: ["capability-a".to_string()].into_iter().collect(),
    };
    assert!(
        crate::cli_runtime::runner_inventory_satisfies_admission_capabilities(
            &inventory,
            &["runtime-a", "capability-a"].into_iter().collect(),
        )
    );
    assert!(
        !crate::cli_runtime::runner_inventory_satisfies_admission_capabilities(
            &inventory,
            &["missing"].into_iter().collect(),
        )
    );
}

#[test]
fn admission_inputs_reconstructs_cook_from_references_without_secret_values() {
    homeboy::core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().expect("inputs");
        let provider = temp.path().join("provider.json");
        std::fs::write(
            &provider,
            r#"{"secret_env":["PROVIDER_TOKEN"],"token_env":"PROVIDER_TOKEN","credential_ref":"configured/provider"}"#,
        )
        .expect("provider config");
        let args = vec![
            "homeboy".to_string(),
            "--placement".to_string(),
            "auto".to_string(),
            "--runner-secret-env".to_string(),
            "API_TOKEN".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            "--run-id".to_string(),
            "replay-intent-cook".to_string(),
            "--to-worktree".to_string(),
            "repo@fix-12443".to_string(),
            "--prompt".to_string(),
            "implement the requested change".to_string(),
            "--private-verify".to_string(),
            "test -n \"$API_TOKEN\"".to_string(),
            "--provider-config".to_string(),
            format!("@{}", provider.display()),
        ];
        let intent =
            build_cook_admission_inputs(&args, "replay-intent-cook", None).expect("replay intent");
        let serialized = serde_json::to_string(&intent).expect("serialize intent");
        assert!(!serialized.contains("PROVIDER_TOKEN"), "{serialized}");
        assert!(
            !serialized.contains("implement the requested change"),
            "{serialized}"
        );
        assert!(!serialized.contains("test -n"), "{serialized}");
        assert!(
            serialized.contains("API_TOKEN"),
            "secret name is a reference"
        );
        assert!(intent
            .argv
            .windows(2)
            .any(|pair| pair[0] == "--placement" && pair[1] == "auto"));
        assert!(intent.argv.iter().any(|arg| arg == "--prompt"));
        assert!(intent.argv.iter().any(|arg| arg == "--private-verify-file"));
        assert_eq!(intent.input_refs.len(), 3);
        assert!(intent
            .input_refs
            .iter()
            .all(|reference| !reference.path.starts_with(temp.path().to_str().unwrap())));
        let replayed_intent = build_cook_admission_inputs(&args, "replay-intent-cook", None)
            .expect("idempotent replay intent");
        assert_eq!(replayed_intent, intent);
        assert!(intent
            .argv
            .windows(2)
            .any(|pair| pair[0] == "--prompt" && pair[1].starts_with("homeboy-admission-ref:")));
        let mut replay = intent.argv.clone();
        replay.extend(["--runner".to_string(), "lab".to_string()]);
        let replay =
            Cli::try_parse_from(replay).expect("intent reconstructs normal Cook CLI inputs");
        assert!(
            replay.detach_after_handoff(),
            "replay retains default handoff"
        );
        assert_eq!(replay.runner.as_deref(), Some("lab"));
        assert!(
            replay.runner.is_some() && !replay.placement.is_explicit_local_override(),
            "replay pins Lab without authorizing local placement"
        );
    });
}

#[test]
fn admission_inputs_preserves_explicit_lab_placement_without_a_runner_pin() {
    homeboy::core::test_support::with_isolated_home(|_| {
        let args = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            "--placement".to_string(),
            "lab".to_string(),
            "--run-id".to_string(),
            "explicit-lab-replay".to_string(),
            "--to-worktree".to_string(),
            "repo@explicit-lab".to_string(),
            "--prompt".to_string(),
            "preserve the explicit placement".to_string(),
        ];
        let intent =
            build_cook_admission_inputs(&args, "explicit-lab-replay", None).expect("replay intent");
        let replay = Cli::try_parse_from(&intent.argv).expect("intent parses as Cook");

        assert_eq!(replay.placement, crate::cli_surface::Placement::Lab);
        assert_eq!(replay.runner, None);
    });
}

#[test]
fn admission_inputs_preserve_redaction_triggering_prompt_files() {
    homeboy::core::test_support::with_isolated_home(|_| {
        let temp = tempfile::tempdir().unwrap();
        for (name, content) in [
            ("auth.md", "Discuss basic authentication with the team."),
            (
                "url.md",
                "Example: https://example.test/?action=rp&key=value&login=user",
            ),
        ] {
            let path = temp.path().join(name);
            std::fs::write(&path, content).unwrap();
            let args = [
                "homeboy",
                "agent-task",
                "cook",
                "--run-id",
                name,
                "--prompt",
                &format!("@{}", path.display()),
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
            let intent = build_cook_admission_inputs(&args, name, None).expect("prompt admitted");
            let reference = intent
                .input_refs
                .iter()
                .find(|item| item.kind == "prompt")
                .unwrap();
            assert_eq!(std::fs::read(&reference.path).unwrap(), content.as_bytes());
        }
    });
}

#[test]
fn admission_inputs_snapshot_all_arbitrary_text() {
    homeboy::core::test_support::with_isolated_home(|_| {
        let content = [
            ("--task", "task body"),
            ("--goal", "goal body"),
            ("--title", "title body"),
            ("--commit-message", "commit body"),
            ("--command-policy-reason", "policy body"),
        ];
        let mut args = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            "--run-id".to_string(),
            "text-replay".to_string(),
        ];
        for (flag, value) in content {
            args.extend([flag.to_string(), value.to_string()]);
        }
        let _agent = homeboy::core::test_support::EnvVarGuard::set("HOMEBOY_AGENT", "Franklin");
        let intent =
            build_cook_admission_inputs(&args, "text-replay", None).expect("text-backed intent");
        let serialized = serde_json::to_string(&intent).unwrap();
        assert!(!serialized.contains("Franklin"));
        let context = intent
            .input_refs
            .iter()
            .find(|input| input.kind == "client-context")
            .unwrap();
        let captured: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&context.path).unwrap()).unwrap();
        assert_eq!(captured["agent"], "Franklin");
        for (_, value) in content {
            assert!(!serialized.contains(value), "leaked {value}: {serialized}");
        }
        assert_eq!(
            intent
                .input_refs
                .iter()
                .filter(|reference| reference.argv_token.is_some())
                .count(),
            content.len()
        );
    });
}

#[test]
fn replay_input_failure_never_commits_a_manifest_and_retry_is_clean() {
    homeboy::core::test_support::with_isolated_home(|_| {
        let cook_id = "missing-replay-input";
        let temp = tempfile::tempdir().unwrap();
        let provider = temp.path().join("provider.json");
        let args = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            "--run-id".to_string(),
            cook_id.to_string(),
            "--prompt".to_string(),
            "durable prompt".to_string(),
            "--provider-config".to_string(),
            format!("@{}", provider.display()),
        ];
        build_cook_admission_inputs(&args, cook_id, None).expect_err("missing input fails intent");
        let root = admission_inputs_storage_root(cook_id).expect("root");
        assert!(!root.exists(), "failed snapshot must not publish inputs");
        let parent = root
            .parent()
            .and_then(std::path::Path::parent)
            .expect("admissions root");
        assert!(
            std::fs::read_dir(parent)
                .expect("read admissions root")
                .all(|entry| !entry
                    .expect("admission entry")
                    .file_name()
                    .to_string_lossy()
                    .contains("-inputs-stage-")),
            "failed snapshot staging bytes must be cleaned"
        );
        let manifests = std::fs::read_dir(root)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains("manifest"))
            .count();
        assert_eq!(manifests, 0);
        std::fs::write(&provider, "{}").unwrap();
        let intent = build_cook_admission_inputs(&args, cook_id, None)
            .expect("retry completes the same immutable input set");
        assert!(std::path::Path::new(&intent.input_manifest.path).is_file());
        assert_eq!(intent.input_refs.len(), 2);
    });
}

#[test]
fn rejected_admission_rebinding_writes_no_snapshot_bytes() {
    homeboy::core::test_support::with_isolated_home(|_| {
        let cook_id = "snapshot-rebinding";
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store"),
            cook_id,
            serde_json::json!({ "request_ref": "sha256:first" }),
            "queued",
            "eligible",
        )
        .expect("first binding");
        let root = admission_inputs_storage_root(cook_id).expect("snapshot root");
        assert!(!root.exists());

        let error = agent_task_lifecycle::precheck_unmaterialized_cook_admission(
            cook_id,
            "sha256:rejected",
            None,
        )
        .expect_err("rebound request rejected before staging");
        assert!(error.message.contains("different unmaterialized admission"));
        assert!(!root.exists(), "rejected request wrote snapshot bytes");
        let parent = root.parent().expect("snapshot parent");
        assert!(
            !parent.exists()
                || std::fs::read_dir(parent)
                    .expect("read snapshot parent")
                    .next()
                    .is_none(),
            "rejected request left bytes in the admission directory"
        );
    });
}

#[test]
fn execution_step_recovers_preparing_inputs_after_crash_before_and_after_publish() {
    for published in [false, true] {
        homeboy::core::test_support::with_isolated_home(|_| {
            let cook_id = "snapshot-publication-retry";
            let args = [
                "homeboy",
                "agent-task",
                "cook",
                "--run-id",
                cook_id,
                "--prompt",
                "retryable snapshot",
            ]
            .map(str::to_string);
            let staged = stage_cook_admission_inputs(&args, cook_id, None, None).expect("staged");
            let binding = serde_json::json!({
                "request_ref": "sha256:stable-request",
                "admission_inputs": staged.intent.as_ref().expect("staged intent"),
                "input_publication": {
                    "state": "staged",
                    "staging_root": staged.staging_root.display().to_string(),
                    "published_root": staged.published_root.display().to_string(),
                },
            });
            let state = if published {
                "blocked_runner_unavailable"
            } else {
                "queued"
            };
            let prepared = agent_task_lifecycle::prepare_unmaterialized_cook_admission(
                cook_id, binding, state, "waiting",
            )
            .expect("accepted binding");
            let admission = &serde_json::to_value(prepared.unmaterialized_admission()).unwrap();
            assert_eq!(admission["state"], "preparing_inputs");
            assert_eq!(prepared.run_id, cook_id);
            let root = admission_inputs_storage_root(cook_id).expect("published root");
            if published {
                staged.publish().expect("publish before simulated crash");
            } else {
                staged.retain_for_recovery();
                assert!(!root.exists(), "simulated crash precedes atomic rename");
            }
            execute_admission_fixture(cook_id);
            let recovered = agent_task_lifecycle::exact_record(cook_id).expect("recovered");
            let admission = &serde_json::to_value(recovered.unmaterialized_admission()).unwrap();
            assert_eq!(admission["state"], state);
            assert_eq!(
                admission["binding"]["input_publication"]["state"],
                "published"
            );
            assert!(root.is_dir());
        });
    }
}

#[test]
fn admission_inputs_rejects_inline_secret_bearing_inputs() {
    homeboy::core::test_support::with_isolated_home(|_| {
        for unsafe_args in [
            vec!["--runner-env", "TOKEN=value"],
            vec!["--gate-env", "TOKEN=value"],
            vec!["--lab-env-json", r#"{"TOKEN":"value"}"#],
            vec!["--provider-config", r#"{"token":"value"}"#],
            vec!["--provider-argv", "token=value"],
            vec!["--provider-evidence", r#"{"password":"value"}"#],
            vec!["--verify", "api_token=secret-value"],
            vec!["--task-url", "https://example.test/task?token=secret"],
        ] {
            let args = [
                vec!["homeboy", "agent-task", "cook", "--run-id", "unsafe-replay"],
                unsafe_args,
            ]
            .concat()
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
            let error = build_cook_admission_inputs(&args, "unsafe-replay", None)
                .expect_err("unsafe inline input rejected");
            assert!(error.message.contains("(rule:"), "{error:?}");
        }

        let temp = tempfile::tempdir().expect("provider input");
        for (name, content) in [
            ("provider.json", r#"{"token":"plaintext-provider-token"}"#),
            ("client.json", r#"{"authorization":"Bearer plaintext"}"#),
        ] {
            let path = temp.path().join(name);
            std::fs::write(&path, content).expect("secret fixture");
            let flag = if name == "provider.json" {
                "--provider-config"
            } else {
                "--client-context"
            };
            let args = [
                "homeboy".to_string(),
                "agent-task".to_string(),
                "cook".to_string(),
                "--run-id".to_string(),
                format!("unsafe-{name}"),
                flag.to_string(),
                format!("@{}", path.display()),
            ];
            let error = build_cook_admission_inputs(&args, &format!("unsafe-{name}"), None)
                .expect_err("secret-bearing snapshot rejected");
            assert!(error.message.contains("(rule:"), "{error:?}");
        }
    });
}

#[test]
fn admission_inputs_snapshot_reviewer_safe_gate_env_path() {
    homeboy::core::test_support::with_isolated_home(|_| {
        let gate_path = "/tmp/homeboy-import-loop/accept-gate.sh";
        let verify = r#"bash "$ACCEPT_GATE""#;
        let args = [
            "homeboy",
            "agent-task",
            "cook",
            "--run-id",
            "gate-env-replay",
            "--gate-env",
            &format!("ACCEPT_GATE={gate_path}"),
            "--verify",
            verify,
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let intent = build_cook_admission_inputs(&args, "gate-env-replay", None)
            .expect("reviewer-safe gate env is admitted");

        let serialized = serde_json::to_string(&intent).expect("serialize intent");
        assert!(!serialized.contains(gate_path), "{serialized}");
        let gate_env = intent
            .input_refs
            .iter()
            .find(|reference| reference.kind == "gate-env")
            .expect("gate env snapshotted as an admission input");
        assert_eq!(
            std::fs::read_to_string(&gate_env.path).expect("gate env snapshot"),
            format!("ACCEPT_GATE={gate_path}")
        );
        let token = gate_env.argv_token.as_deref().expect("gate env token");
        assert!(intent
            .argv
            .windows(2)
            .any(|pair| pair[0] == "--gate-env" && pair[1] == token));

        let recorded_verify = intent
            .input_refs
            .iter()
            .find(|reference| reference.kind == "verify")
            .map(|reference| std::fs::read_to_string(&reference.path).expect("verify snapshot"))
            .expect("verify snapshotted");
        assert_eq!(recorded_verify, verify);
        homeboy::agents::agent_task_service::validate_reviewer_visible_gates(
            [("--verify", recorded_verify.as_str())],
            Some("gate-env-replay"),
        )
        .expect("recorded gate is reviewer-safe");
    });
}

/// The failure an operator actually hits is "no ready Lab runner", not
/// "`--placement lab` is unavailable for this local-only command". Reporting the
/// portability contract there contradicts the documented wave guidance (#9373).
#[test]
fn split_placement_cook_without_a_runner_reports_readiness_not_a_placement_contradiction() {
    let cli = Cli::parse_from([
        "homeboy",
        "--placement",
        "lab",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@wave",
        "--verify",
        "true",
        "--prompt",
        "route this attempt to Lab",
    ]);
    for (state, reason, remediation) in [
        (
            "stale",
            "homeboy-lab daemon is stale",
            "homeboy runner doctor homeboy-lab --scope lab-offload",
        ),
        (
            "disconnected",
            "homeboy-lab is disconnected",
            "homeboy runner connect homeboy-lab",
        ),
        (
            "capacity_blocked",
            "homeboy-lab reached capacity",
            "homeboy runner status homeboy-lab",
        ),
    ] {
        let readiness = homeboy::core::parsed_command_preflight::LabReadinessSnapshot {
            state: state.to_string(),
            selected_runner_id: None,
            available_runner_ids: Vec::new(),
            reasons: vec![reason.to_string()],
            remediation_commands: vec![remediation.to_string()],
            repair_admitted_runner_ids: Vec::new(),
        };

        let error = split_placement_lab_runner_unavailable_error(
            &cli.command,
            cli.placement,
            None,
            Some(&readiness),
        )
        .expect("lab placement with no runner must be explained");

        assert_eq!(error.details["field"].as_str(), Some("placement"));
        let problem = error.details["problem"].as_str().expect("problem");
        assert!(
            problem.contains("accepts `--placement lab`"),
            "guidance and runtime must agree: {problem}"
        );
        assert!(
            problem.contains(state),
            "the readiness verdict is the real cause: {problem}"
        );
        assert!(
            problem.contains("controller-owned target preparation did not start"),
            "the refusal must name the controller phase: {problem}"
        );
        let hints = error.details["tried"]
            .as_array()
            .expect("remediation hints")
            .iter()
            .filter_map(|hint| hint.as_str())
            .collect::<Vec<_>>();
        assert!(
            hints.iter().any(|hint| hint.contains(remediation)),
            "readiness remediation must be carried through: {hints:?}"
        );
        assert!(
            hints
                .iter()
                .any(|hint| hint.contains("`--placement lab` is the supported spelling")),
            "remediation must confirm the documented spelling: {hints:?}"
        );
    }
}

#[test]
fn local_placement_records_fallback_or_audited_override_authorization() {
    let source = tempfile::tempdir().expect("source workspace");
    for (placement, authority) in [
        ("lab-or-local", None),
        ("local", Some("operator --placement local")),
    ] {
        let cli = Cli::parse_from([
            "homeboy",
            "--placement",
            placement,
            "agent-task",
            "cook",
            "--to-worktree",
            "fixture@wave",
            "--verify",
            "true",
            "--prompt",
            "run locally",
        ]);

        let decision =
            fixture_preflight_decision(&cli, None, "cook-provider-attempt", Some(source.path()))
                .expect("local placement resolves");

        assert!(decision.permits_local_execution(), "{placement}");
        assert_eq!(
            decision.override_authorization.authorized,
            authority.is_some(),
            "{placement}"
        );
        assert_eq!(
            decision.override_authorization.authority.as_deref(),
            authority,
            "{placement}"
        );
        if authority.is_none() {
            assert!(decision.fallback.local_allowed);
        }
    }
}

#[test]
fn execution_step_corrupt_published_inputs_preserve_staging_and_never_dispatch() {
    homeboy::core::test_support::with_isolated_home(|_| {
        let cook_id = "corrupt-published-admission";
        let args = [
            "homeboy",
            "agent-task",
            "cook",
            "--run-id",
            cook_id,
            "--prompt",
            "immutable mission",
        ]
        .map(str::to_string);
        let staged = stage_cook_admission_inputs(&args, cook_id, None, None).unwrap();
        let staging = staged.staging_root.clone();
        let published = staged.published_root.clone();
        let binding = serde_json::json!({
            "admission_inputs": staged.intent.as_ref().unwrap(),
            "input_publication": {"state": "staged", "staging_root": staging, "published_root": published},
        });
        staged.retain_for_recovery();
        agent_task_lifecycle::prepare_unmaterialized_cook_admission(
            cook_id, binding, "queued", "ready",
        )
        .unwrap();
        std::fs::create_dir_all(&published).unwrap();
        for entry in std::fs::read_dir(&staging).unwrap() {
            let path = entry.unwrap().path();
            std::fs::copy(&path, published.join(path.file_name().unwrap())).unwrap();
        }
        let record = agent_task_lifecycle::exact_record(cook_id).unwrap();
        let prompt = record.unmaterialized_admission().unwrap().binding["admission_inputs"]
            ["input_refs"][0]["path"]
            .as_str()
            .unwrap();
        std::fs::write(prompt, "corrupt mission").unwrap();
        assert!(
            agent_task_lifecycle::recover_unmaterialized_cook_input_publication_in_store(
                &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .expect("lifecycle store"),
                cook_id
            )
            .is_err()
        );
        assert!(staging.is_dir(), "verification must precede cleanup");
        assert_eq!(
            agent_task_lifecycle::exact_record(cook_id).unwrap().state(),
            homeboy_lifecycle_contract::RunExecutionState::Queued
        );
    });
}

#[test]
fn cook_startup_spans_cover_the_step_before_cook_execution() {
    crate::test_support::with_isolated_home(|_| {
        let (_fixture, source) = crate::test_support::shared_committed_git_repo_fixture("startup");
        let _capacity =
            homeboy::core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(
                &source,
            );
        let origin = source.parent().unwrap().join("remote").join("startup.git");
        std::fs::create_dir(origin.parent().unwrap()).unwrap();
        let origin_url = format!("file://localhost{}", origin.display());
        crate::test_support::run_git_command(
            &source,
            &["init", "--bare", origin.to_str().unwrap()],
        );
        crate::test_support::run_git_command(&source, &["remote", "add", "origin", &origin_url]);
        crate::test_support::run_git_command(&source, &["push", "origin", "main"]);
        homeboy::core::component::write_standalone_component_config(
            &homeboy::core::component::Component {
                id: "startup".into(),
                local_path: source.display().to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        let cook_id = "startup-timing-success";
        let result = run_cook_startup_fixture(
            cook_id,
            &[
                "--repo",
                "startup",
                "--base",
                "main",
                "--head",
                "task",
                "--backend",
                "fixture",
            ],
        );
        let (report, code) = result.expect("execute the admitted Cook");
        assert_eq!(code, 0, "{report}");
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .unwrap()
            .open_observation_initialized()
            .unwrap();
        let startup = store.phase_spans(cook_id).unwrap().spans;
        let attempt_id = report["latest_run_id"].as_str().expect("Cook attempt ID");
        let execution = store
            .phase_spans(attempt_id)
            .unwrap()
            .spans
            .into_iter()
            .find(|span| span.id == "cook.execution")
            .expect("Cook execution span");
        let execution_start = chrono::DateTime::parse_from_rfc3339(&execution.started_at).unwrap();
        use homeboy::core::performance_hotspots::{
            phase_hotspots, resource_profile, PhaseHotspotQuery, ResourceProfileQuery,
        };
        let hotspots = phase_hotspots(
            &store,
            &PhaseHotspotQuery {
                last: 20,
                ..Default::default()
            },
        )
        .unwrap();
        let profile = resource_profile(
            &store,
            &ResourceProfileQuery {
                limit: 100,
                ..Default::default()
            },
        )
        .unwrap();
        for phase in ["cook.startup.repository_resolution", "cook.execution"] {
            assert_eq!(
                hotspots
                    .phases
                    .iter()
                    .find(|row| row.phase == phase)
                    .unwrap()
                    .timing
                    .samples,
                1
            );
            assert_eq!(
                profile
                    .phases
                    .iter()
                    .find(|row| row.phase == phase)
                    .unwrap()
                    .instances,
                1
            );
        }
        for phase in [
            "admission_claim",
            "runner_selection",
            "preflight",
            "repository_resolution",
            "destination_resolution",
            "workspace_provisioning",
            "plan_preparation",
            "driver_lock",
            "attempt_lookup",
        ] {
            assert!(
                startup
                    .iter()
                    .any(|span| span.id == format!("cook.startup.{phase}")),
                "missing startup phase {phase}: {startup:?}"
            );
        }
        for span in startup
            .iter()
            .filter(|span| span.id.starts_with("cook.startup."))
        {
            let start = chrono::DateTime::parse_from_rfc3339(&span.started_at).unwrap();
            let elapsed_ms = span.duration_ms.unwrap();
            // Stored timestamps have millisecond precision.
            assert!(
                elapsed_ms <= (execution_start - start).num_milliseconds() as f64 + 1.0,
                "{} overlapped execution",
                span.id
            );
        }
    });
}

#[test]
fn cook_startup_spans_survive_a_step_that_fails_before_cook_execution() {
    crate::test_support::with_isolated_home(|_| {
        let cook_id = "startup-timing-failure";
        let error = run_cook_startup_fixture(cook_id, &[]).unwrap_err();
        assert!(error.message.contains("Cook needs a branch"), "{error:?}");
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .unwrap()
            .open_observation_initialized()
            .unwrap();
        let startup = store.phase_spans(cook_id).unwrap().spans;
        assert!(startup
            .iter()
            .any(|span| span.id == "cook.startup.preflight"));
        assert!(startup
            .iter()
            .any(|span| span.id == "cook.startup.repository_resolution"
                && span.status == homeboy_engine_primitives::phase_timing::PhaseStatus::Failed));
        assert!(!startup.iter().any(|span| span.id == "cook.execution"));
        assert!(store
            .run_ids_with_prefix(&format!("{cook_id}-attempt-"), 1)
            .unwrap()
            .is_empty());
    });
}

fn run_cook_startup_fixture(
    cook_id: &str,
    extra: &[&str],
) -> homeboy::core::Result<(serde_json::Value, i32)> {
    let _preflight = homeboy::core::parsed_command_preflight::isolate_captured_result_for_test();
    let args = [
        "homeboy",
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--run-id",
        cook_id,
        "--prompt",
        "Inspect the task workspace.",
        "--no-finalize",
        "--no-progress",
    ]
    .into_iter()
    .chain(extra.iter().copied())
    .map(str::to_string)
    .collect::<Vec<_>>();
    let staged = stage_cook_admission_inputs(&args, cook_id, None, None).unwrap();
    let binding = serde_json::json!({
        "admission_inputs": staged.intent.as_ref().unwrap(),
        "input_publication": {"state": "staged", "staging_root": staged.staging_root,
            "published_root": staged.published_root},
    });
    let record = agent_task_lifecycle::prepare_unmaterialized_cook_admission(
        cook_id, binding, "queued", "ready",
    )
    .unwrap();
    staged.publish().unwrap();
    crate::agents::agent_task_service::execute_execution_step_reported(
        record.current_execution_intent_id().unwrap(),
        Arc::new(
            crate::agents::agent_task_provider::ExtensionProviderAgentTaskExecutor::discover(),
        ),
        |_| Ok(None),
        &CliExecutionStepTransport,
    )
}

fn execute_admission_fixture(cook_id: &str) {
    struct CountedAdmission(std::cell::Cell<usize>);
    impl crate::agents::agent_task_service::ExecutionStepTransport for CountedAdmission {
        fn admission(&self, argv: Vec<String>, _: Option<String>) -> homeboy::core::Result<i32> {
            assert!(argv.iter().any(|arg| arg == "cook"));
            self.0.set(self.0.get() + 1);
            Ok(0)
        }
    }
    let record = agent_task_lifecycle::exact_record(cook_id).unwrap();
    let id = record.current_execution_intent_id().unwrap();
    let transport = CountedAdmission(std::cell::Cell::new(0));
    for _ in 0..2 {
        let (_, exit) = crate::agents::agent_task_service::execute_execution_step_reported(
            id,
            Arc::new(
                crate::agents::agent_task_provider::ExtensionProviderAgentTaskExecutor::discover(),
            ),
            |_| Ok(None),
            &transport,
        )
        .unwrap();
        assert_eq!(exit, 0);
    }
    assert_eq!(
        transport.0.get(),
        1,
        "only one exact claim reaches transport"
    );
}

pub(super) fn reserved_retry_transport_fixture(
    cli: &Cli,
    normalized_args: &[String],
) -> homeboy::core::Result<Option<AgentTaskRetryHandoff>> {
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Retry(retry),
    }) = &cli.command
    else {
        return Ok(None);
    };
    if !retry.run {
        return Ok(None);
    }
    // Use the same resolution `retry` applies (a cook id resolves to its latest
    // run). A plain exact-match here let a resolvable id fall through and ship an
    // unrunnable `agent-task retry <id>` to a runner with no such record (#8390).
    //
    // When the id does NOT resolve to a controller record, the retry is not the
    // controller's to materialize: it stays portable so the runner reads the run
    // from its own store (a runner-owned retry). Returning `None` here preserves
    // that behavior; only a resolvable controller record is materialized into a
    // self-contained run-plan handoff.
    // The existence check and the cook-id read are one decision about one
    // record, so they resolve one store rather than the environment twice
    // (#7505).
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    if !agent_task_lifecycle::run_record_exists_resolved_in_store(&lifecycle_store, &retry.run_id)?
    {
        return Ok(None);
    }
    if agent_task_lifecycle::reconcile_status_in_store(
        &lifecycle_store,
        &retry.run_id,
        agent_task_lifecycle::AgentTaskStatusOptions::default(),
        false,
    )?
    .record
    .cook_id()
    .is_some()
    {
        // Cook retries must return through the controller so its promotion,
        // gates, and finalization lifecycle consumes the successful patch.
        return Ok(None);
    }

    let idempotency_key = retry
        .idempotency_key
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let acknowledgement = homeboy::agents::agent_task_service::with_scheduling_daemon_start(
        || Ok(()),
        || {
            homeboy::agents::orchestration::execute_retry_action_from_current_environment_with_preflight(
            &retry.run_id,
            &homeboy_control_plane_contract::ControlPlaneActionRequest {
                schema: homeboy_control_plane_contract::CONTROL_PLANE_ACTION_REQUEST_SCHEMA
                    .to_string(),
                action: homeboy_control_plane_contract::ControlPlaneAction::Retry,
                effect_id: homeboy_control_plane_contract::action_effect_id(
                    "cli",
                    &retry.run_id,
                    "retry",
                    &idempotency_key,
                ),
                idempotency_key,
                actor: "homeboy-cli-lab-route".to_string(),
                expected_updated_at: None,
                parameters: homeboy_control_plane_contract::ControlPlaneActionPayload {
                    schema: homeboy_control_plane_contract::CONTROL_PLANE_RETRY_PARAMETERS_SCHEMA
                        .to_string(),
                    data: serde_json::json!({
                        "new_run_id": retry.new_run_id,
                        "force": retry.force,
                    }),
                },
                confirmed: true,
            },
            retry.run,
            validate_generic_lab_command_replay_workspace,
        )
        },
    )?;
    let retry_result = homeboy::agents::agent_task_action_result::retry(&acknowledgement)?;
    if !retry_result.runnable {
        return Ok(None);
    }
    let record = retry_result.record;
    let plan = agent_task_lifecycle::load_plan(&record.run_id)?;
    retry_handoff_for_reserved_plan(&record, plan, normalized_args).map(Some)
}

#[test]
fn admitted_cook_waits_through_busy_or_down_runner_but_fails_on_real_refusals() {
    // #18549: a Lab outage (disconnected, stale daemon) must queue an admitted
    // Cook on its runner exactly like a busy Lab (#18058), so it spends no
    // recovery budget and resumes on its own once the runner returns.
    for (reason, pinned, waits_on) in [
        ("pressure", None, Some("homeboy-lab")),
        ("not_connected", None, Some("homeboy-lab")),
        ("stale_daemon", None, Some("homeboy-lab")),
        (
            "runner `homeboy-lab` does not satisfy required provider capabilities",
            None,
            None,
        ),
        ("not_connected", Some("pinned"), Some("pinned")),
    ] {
        let error = unmaterialized_selection_refusal(
            reason.to_string(),
            pinned.map(str::to_string),
            || Some("homeboy-lab".to_string()),
        );
        assert_eq!(error.retryable, Some(true), "{reason}");
        let disposition = error.details["execution_step_disposition"].as_str();
        assert_eq!(
            disposition,
            waits_on.map(|_| "runner_ineligible"),
            "{reason}"
        );
        assert_eq!(
            error.details["runner_eligible"].as_str(),
            waits_on,
            "{reason}"
        );
    }
}

#[test]
fn lab_cook_batch_waits_for_lab_admission_instead_of_refusing() {
    use homeboy::core::parsed_command_preflight::LabReadinessSnapshot;

    let readiness = |state: &str, reasons: &[&str]| LabReadinessSnapshot {
        state: state.to_string(),
        selected_runner_id: None,
        available_runner_ids: Vec::new(),
        reasons: reasons.iter().map(|reason| reason.to_string()).collect(),
        remediation_commands: Vec::new(),
        repair_admitted_runner_ids: Vec::new(),
    };
    let batch = |extra: &[&str]| {
        let mut argv = vec![
            "homeboy",
            "--placement",
            "lab",
            "agent-task",
            "fanout",
            "cook-batch",
            "https://github.com/o/r/issues/1",
            "https://github.com/o/r/issues/2",
            "--repo",
            "r",
            "--verify",
            "cargo test",
        ];
        argv.extend_from_slice(extra);
        Cli::parse_from(argv)
    };
    let single_cook = Cli::parse_from([
        "homeboy",
        "--placement",
        "lab",
        "agent-task",
        "cook",
        "--to-worktree",
        "fixture@wave",
        "--verify",
        "true",
        "--prompt",
        "route this attempt",
    ]);

    let pressure = readiness("capacity_blocked", &["pressure"]);
    for cli in [batch(&[]), batch(&["--run-plan"])] {
        assert!(fanout_batch_awaits_lab_admission(
            &cli.command,
            cli.placement,
            None,
            Some(&pressure)
        ));
        for waiting in [
            readiness("capacity_blocked", &["capacity_reached"]),
            readiness("connected_ineligible", &[]),
            readiness(
                homeboy::core::parsed_command_preflight::READINESS_UNOBSERVED,
                &[],
            ),
        ] {
            assert!(fanout_batch_awaits_lab_admission(
                &cli.command,
                cli.placement,
                None,
                Some(&waiting)
            ));
        }
        // Hard substrate refusals still fail the batch up front.
        for refused in [
            Some(readiness("disconnected", &["not_connected"])),
            Some(readiness(
                "capacity_blocked",
                &["required_capabilities_unavailable"],
            )),
            None,
        ] {
            assert!(!fanout_batch_awaits_lab_admission(
                &cli.command,
                cli.placement,
                None,
                refused.as_ref()
            ));
        }
        // A selected runner takes the ordinary path.
        assert!(!fanout_batch_awaits_lab_admission(
            &cli.command,
            cli.placement,
            Some("homeboy-lab"),
            Some(&pressure)
        ));
    }
    // Single Cooks keep their own unmaterialized admission path.
    assert!(!fanout_batch_awaits_lab_admission(
        &single_cook.command,
        single_cook.placement,
        None,
        Some(&pressure)
    ));
}

/// #19679: global `--placement lab` on a cook-batch places its children, as
/// the subcommand position does. With a ready runner the controller runs the
/// batch itself in either position; with none it refuses before any runner
/// work, naming the cook-batch.
#[test]
fn global_lab_placement_on_cook_batch_places_children_and_never_offloads_the_controller() {
    let argv = |global: bool| {
        let mut argv = vec!["homeboy".to_string()];
        if global {
            argv.extend(["--placement".to_string(), "lab".to_string()]);
        }
        argv.extend(
            [
                "agent-task",
                "fanout",
                "cook-batch",
                "--repo",
                "r",
                "--verify",
                "cargo test",
                "--run-plan",
                "https://github.com/o/r/issues/1",
            ]
            .map(str::to_string),
        );
        if !global {
            argv.extend(["--placement".to_string(), "lab".to_string()]);
        }
        argv
    };
    for global in [true, false] {
        let normalized = argv(global);
        let cli = Cli::parse_from(&normalized);
        assert_eq!(cli.placement, homeboy::cli_surface::Placement::Lab);

        let routed = crate::test_support::with_isolated_home(|_| {
            let _scope =
                homeboy::core::parsed_command_preflight::isolate_captured_result_for_test();
            crate::cli_runtime::capture_admitted_runner_preflight_for_test(&cli, "homeboy-lab");
            route_after_parse_with_provenance(&cli, &normalized, None, None, None)
        })
        .expect("a ready runner admits the batch on this controller");
        assert_eq!(
            routed, None,
            "global={global}: the controller ran the batch"
        );

        let refused = crate::test_support::with_isolated_home(|_| {
            let _scope = homeboy::core::parsed_command_preflight::isolate_captured_result_for_test();
            homeboy::core::parsed_command_preflight::capture_result(
                crate::cli_runtime::resolve_preflight_for_test(&cli, None).unwrap_or_else(
                    |_| {
                        homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult::new(
                            normalized.clone(),
                            resource_policy::parsed_command_preflight_input(&cli, &normalized),
                            None,
                            None,
                            homeboy::core::parsed_command_preflight::DeferredWorkloadDecision::NotApplicable,
                            homeboy::core::parsed_command_preflight::FallbackDirective::None,
                            crate::cli_runtime::placement_directive(&cli, None, false),
                            None,
                        )
                    },
                ),
            );
            route_after_parse_with_provenance(&cli, &normalized, None, None, None)
        })
        .expect_err("no ready runner refuses before any runner work");
        assert!(
            refused.message.contains("agent-task fanout cook-batch"),
            "global={global}: {}",
            refused.message
        );
    }

    // Help recommends the subcommand form, which names the batch's placement.
    let help = Cli::try_parse_from(["homeboy", "agent-task", "fanout", "cook-batch", "--help"])
        .err()
        .expect("--help exits")
        .to_string();
    assert!(
        help.contains("homeboy agent-task fanout cook-batch --placement lab "),
        "{help}"
    );
    assert!(
        !help.contains("homeboy --placement lab agent-task"),
        "{help}"
    );
}

#[test]
fn auto_cook_lab_route_replaces_replayed_local_placement() {
    crate::test_support::with_isolated_home(|_| {
        let run_id = "cook-lab-placement-mismatch";
        let runner_id = "homeboy-lab";
        let cli = Cli::parse_from(["homeboy", "--placement", "auto", "project", "status"]);
        let local =
            fixture_preflight_decision(&cli, None, "task", None).expect("automatic local decision");
        let mut plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(run_id, vec![]);
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("stage attempt");
        offer_routed_placement(run_id, &local).expect("record local decision");

        let error = super::await_controller_lab_admission(
            run_id,
            runner_id,
            &local,
            Duration::ZERO,
            |_| panic!("admission must reject local placement before dispatch"),
        )
        .expect_err("local placement is not runner ineligibility");
        assert_eq!(
            error.code,
            homeboy::core::ErrorCode::ValidationInvalidArgument
        );
        assert_eq!(
            error.message,
            "homeboy-lab refused: placement decision selected local execution"
        );
        assert_eq!(error.details["refused_by"], "placement_contract");
        assert_eq!(error.details["placement_decision"]["selected"], "local");
        assert_eq!(error.details["placement_decision"]["kind"], "auto");
        assert!(error.details["placement_decision"]["effective"].is_null());
        assert_eq!(
            error.details["runner_state"],
            serde_json::json!({
                "connected": null, "ready": null, "active_slots": null, "free_slots": null,
                "daemon_version": null, "last_seen_at": null,
            })
        );

        let decision = resolve_cook_attempt_placement_decision(
            &mut plan, run_id, &local, runner_id, "task", None,
        )
        .expect("replace the local decision on the Lab route");
        assert_eq!(
            decision.selected,
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab
        );
        assert_eq!(decision.requested, local.requested);
        assert!(decision.is_valid());
        offer_routed_placement(run_id, &decision).expect("record the Lab decision");
        let record = agent_task_lifecycle::exact_record(run_id).expect("read attempt");
        assert_eq!(record.execution_placement_decision(), Some(&decision));
    });
}

/// #20467: a Lab offload that falls back to `RunLocal` because no runner is
/// eligible leaves the controller-owned attempt waiting, and the same attempt
/// is admitted once the runner is eligible again, without `agent-task recover`.
#[test]
fn controller_owned_agent_task_attempt_waits_for_lab_runner_eligibility() {
    crate::test_support::with_isolated_home(|_| {
        let run_id = "cook-runner-eligibility-wait";
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
            run_id,
            vec![serde_json::from_value(serde_json::json!({
                "task_id": "task",
                "executor": { "backend": "fixture" },
                "instructions": "wait for Lab runner eligibility",
                "workspace": { "root": "/runner/workspace" }
            }))
            .expect("task")],
        );
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("stage attempt");

        let cli = Cli::parse_from(["homeboy", "--runner", "homeboy-lab", "project", "status"]);
        let decision = fixture_preflight_decision(&cli, Some("homeboy-lab"), "task", None)
            .expect("Lab placement");
        use homeboy::core::lab_offload::{LabRefusal, LabRefusalRunnerState, LabRefusingCheck};
        let local_route = |decision: &homeboy_lab_contract::ExecutionPlacementDecision| {
            lab_routing::LabLocalRoute::new(
                LabRefusal {
                    refused_by: LabRefusingCheck::Readiness,
                    transient: true,
                    reason: "not connected".into(),
                    runner_state: LabRefusalRunnerState {
                        connected: Some(false),
                        ready: Some(false),
                        daemon_version: Some("1.2.3".into()),
                        ..Default::default()
                    },
                },
                decision.clone(),
            )
        };
        let mut offers = 0;
        let mut waiting_record = None;
        let outcome = super::await_controller_lab_admission(
            run_id,
            "homeboy-lab",
            &decision,
            Duration::from_secs(10),
            |decision| {
                offers += 1;
                if offers == 1 {
                    // Lab is momentarily ineligible: offload falls back to local.
                    return Ok(Ok(LabRouteOutcome::RunLocal(Box::new(local_route(
                        decision,
                    )))));
                }
                waiting_record = Some(agent_task_lifecycle::exact_record(run_id).expect("record"));
                Ok(Ok(LabRouteOutcome::InFlight(
                    homeboy::core::lab_routing::LabRouteOutput {
                        stdout: String::new(),
                        stderr: String::new(),
                        exit_code: 0,
                        output_file_content: None,
                    },
                )))
            },
        )
        .expect("attempt is admitted once the runner is eligible again");

        assert!(matches!(outcome, LabRouteOutcome::InFlight(_)));
        assert_eq!(offers, 2, "the same attempt is re-offered after the wait");
        let waiting = waiting_record.expect("record observed while waiting");
        assert!(!waiting.state().is_terminal(), "the attempt stays pending");
        assert!(waiting.runner_phase().failure().is_null());
        assert_eq!(
            waiting
                .admission_wait()
                .and_then(|wait| wait.blocker.as_deref()),
            Some("homeboy-lab refused: not connected")
        );

        let refusal =
            super::controller_lab_local_refusal(run_id, "homeboy-lab", local_route(&decision));
        assert_eq!(refusal.details["refused_by"], "readiness");
        assert_eq!(refusal.details["runner_state"]["connected"], false);
        assert_eq!(refusal.details["runner_state"]["daemon_version"], "1.2.3");
        assert_eq!(
            refusal.details["placement_decision"]["runner"]["runner_id"],
            "homeboy-lab"
        );
        assert!(refusal.details.get("runner_eligible").is_none());
        assert_ne!(
            refusal.code,
            homeboy::core::ErrorCode::ValidationInvalidArgument
        );
        assert_eq!(refusal.retryable, Some(true));
        assert_eq!(
            refusal.details["blocker_code"],
            "blocked_runner_unavailable"
        );
        assert!(AdmissionVerdict::for_error(&refusal).is_wait());
    });
}

#[test]
fn controller_owned_agent_task_attempt_refuses_permanent_lab_fallback_on_first_poll() {
    use homeboy::core::lab_offload::{LabRefusal, LabRefusalRunnerState, LabRefusingCheck};
    crate::test_support::with_isolated_home(|_| {
        let run_id = "cook-permanent-lab-refusal";
        let runner_id = "homeboy-lab";
        let plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(run_id, vec![]);
        agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("stage attempt");
        let cli = Cli::parse_from(["homeboy", "--runner", runner_id, "project", "status"]);
        let decision =
            fixture_preflight_decision(&cli, Some(runner_id), "task", None).expect("Lab placement");
        let mut offers = 0;
        let reason = "runner lacks the required provider capability";
        let error = super::await_controller_lab_admission(
            run_id,
            runner_id,
            &decision,
            Duration::from_secs(10),
            |decision| {
                offers += 1;
                assert_eq!(offers, 1, "permanent refusal must not be polled again");
                Ok(Ok(LabRouteOutcome::RunLocal(Box::new(
                    lab_routing::LabLocalRoute::new(
                        LabRefusal::new(LabRefusingCheck::Capability, reason),
                        decision.clone(),
                    ),
                ))))
            },
        )
        .expect_err("permanent fallback must stop Lab dispatch");
        assert_eq!(offers, 1);
        assert!(error.message.contains(reason));
        assert_eq!(error.details["refused_by"], "capability");
        assert_eq!(error.retryable, Some(false));
        assert!(error.details.get("substrate_waited_seconds").is_none());
        let record = agent_task_lifecycle::exact_record(run_id).expect("read attempt");
        assert!(record
            .admission_wait()
            .is_some_and(|wait| wait.blocker.is_none()));

        let expired = super::await_controller_lab_admission(
            run_id,
            runner_id,
            &decision,
            Duration::ZERO,
            |decision| {
                Ok(Ok(LabRouteOutcome::RunLocal(Box::new(
                    lab_routing::LabLocalRoute::new(
                        LabRefusal {
                            transient: true,
                            runner_state: LabRefusalRunnerState {
                                free_slots: Some(0),
                                ..Default::default()
                            },
                            ..LabRefusal::new(LabRefusingCheck::Capacity, "runner is at capacity")
                        },
                        decision.clone(),
                    ),
                ))))
            },
        )
        .expect_err("admission budget spent");
        assert_eq!(expired.details["lab_admission_wait_exhausted"], true);
        assert_eq!(expired.details["refused_by"], "capacity");
        assert_eq!(expired.details["runner_state"]["free_slots"], 0);
        assert!(expired.message.contains("Lab admission wait expired"));
        assert!(expired.message.contains("runner is at capacity"));
        let preserved =
            super::durable_lab_preacceptance_transport_error(run_id, runner_id, expired);
        assert_eq!(preserved.details["lab_admission_wait_exhausted"], true);
        assert!(preserved.details.get("pre_execution_phase").is_none());
    });
}
