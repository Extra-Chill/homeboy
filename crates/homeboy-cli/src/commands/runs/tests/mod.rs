//! Tests for the `runs` command dispatch, handlers, and output shaping.

/// The observation store the enclosing isolated home installs.
///
/// A test is the entry point for its own unit of work, so opening once here
/// is a boundary open, not an ambient one inside production code (#7505).
fn test_store() -> homeboy::core::observation::ObservationStore {
    homeboy::core::observation::ObservationStore::open_initialized().expect("observation store")
}

mod export_import;
mod interventions;

use super::dossier::runs_dossier_in_store;
use super::handlers::{artifact_get, artifacts, env, show_run_in_store};
use super::reconcile::{reconcile_runs, RunsReconcileArgs};
use super::{
    dead_owned_run, findings, latest, list_runs, RunsArtifactGetArgs, RunsListArgs, RunsOutput,
};

use homeboy::core::observation::runs_service;
use homeboy::core::observation::{NewFindingRecord, ObservationStore, RunRecord, RunStatus};
use homeboy::test_support::{
    serve_public_artifact_base, serve_public_artifact_base_once, with_isolated_home,
};
use serde_json::Value;

use crate::commands::runs::test_support::sample_run;
#[test]
fn run_list_reads_durable_record_without_reconciliation() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        store
            .import_run(&dead_owned_run("dead-owned-run"))
            .expect("import stale fixture");

        let (output, _) = list_runs(
            &test_store(),
            RunsListArgs {
                kind: Some("bench".to_string()),
                component_id: Some("homeboy".to_string()),
                rig: Some("studio".to_string()),
                ..list_args()
            },
            "runs.list",
        )
        .expect("list");

        let RunsOutput::List(output) = output else {
            panic!("expected list output");
        };
        assert_eq!(output.runs.len(), 1);
        assert_eq!(output.runs[0].id, "dead-owned-run");
        assert_eq!(output.runs[0].status, "running");
        assert!(output.runs[0].finished_at.is_none());
        let stale_runs = output.stale_runs.as_ref().expect("stale-run summary");
        assert_eq!(stale_runs.count, 1);
        assert_eq!(
            stale_runs.action.command,
            "homeboy runs reconcile --dry-run"
        );
        assert_eq!(
            output.actionable.next_actions[0].command,
            "homeboy runs reconcile --dry-run"
        );
        assert_eq!(
            output.runs[0].status_note.as_deref(),
            Some("owner process is not running; run may be stale; run `homeboy runs reconcile`")
        );

        let stored = store
            .get_run("dead-owned-run")
            .expect("get run")
            .expect("run exists");
        assert_eq!(stored.status, "running");
        assert!(stored.metadata_json["homeboy_reconciled"].is_null());
    });
}

#[test]
fn run_list_does_not_classify_terminal_runs_as_stale() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        for status in [
            RunStatus::Pass,
            RunStatus::Fail,
            RunStatus::Error,
            RunStatus::Skipped,
            RunStatus::Stale,
            RunStatus::HandedOff,
        ] {
            let run = store
                .start_run(sample_run(
                    "bench",
                    "homeboy",
                    "studio",
                    serde_json::json!({ "homeboy_run_owner": { "pid": u32::MAX } }),
                ))
                .expect("run");
            store.finish_run(&run.id, status, None).expect("finish run");
        }

        let (output, _) = list_runs(&test_store(), list_args(), "runs.list").expect("list");
        let RunsOutput::List(output) = output else {
            panic!("expected list output");
        };

        assert!(output.stale_runs.is_none());
        assert!(output.actionable.next_actions.is_empty());
    });
}

fn list_args() -> RunsListArgs {
    RunsListArgs {
        runner: None,
        kind: None,
        component_id: None,
        rig: None,
        scenario_id: None,
        status: None,
        running: false,
        since: None,
        until: None,
        id: None,
        command_contains: None,
        workspace: None,
        correlation: None,
        include_mirrors: false,
        limit: 50,
        include_active_runner_jobs: false,
        ..Default::default()
    }
}

fn lab_lineage_metadata(runner: &str, job: &str) -> Value {
    serde_json::json!({ "lab": { "runner_id": runner, "remote_job_id": job } })
}

#[test]
fn run_list_collapses_runner_execution_mirrors_by_default() {
    // #9629: a caller run plus its runner-exec mirrors share one durable job
    // lineage. The default projection returns one canonical row and reports the
    // collapsed mirror count; --include-mirrors exposes every underlying row.
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let lineage = lab_lineage_metadata("homeboy-lab", "job-9629");
        let caller = store
            .start_run(sample_run("bench", "homeboy", "studio", lineage.clone()))
            .expect("caller");
        for _ in 0..2 {
            let mirror = store
                .start_run(
                    homeboy::core::observation::NewRunRecordBuilder::new("runner-exec")
                        .component_id("homeboy")
                        .metadata(lineage.clone())
                        .build(),
                )
                .expect("mirror");
            store
                .finish_run(&mirror.id, RunStatus::Pass, None)
                .expect("finish mirror");
        }
        store
            .finish_run(&caller.id, RunStatus::Pass, None)
            .expect("finish caller");

        let (output, _) = list_runs(&test_store(), list_args(), "runs.list").expect("list");
        let RunsOutput::List(output) = output else {
            panic!("expected list output");
        };
        assert_eq!(
            output.runs.len(),
            1,
            "mirrors should collapse to the caller"
        );
        assert_eq!(output.runs[0].id, caller.id);
        assert_eq!(output.matched_runs, 1);
        assert_eq!(output.hidden_mirrors, 2);

        let (all, _) = list_runs(
            &test_store(),
            RunsListArgs {
                include_mirrors: true,
                ..list_args()
            },
            "runs.list",
        )
        .expect("list all");
        let RunsOutput::List(all) = all else {
            panic!("expected list output");
        };
        assert_eq!(all.runs.len(), 3, "--include-mirrors exposes every row");
        assert_eq!(all.hidden_mirrors, 0);
    });
}

#[test]
fn run_list_applies_kind_component_rig_status_command_and_id_filters() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let keep = store
            .start_run(
                homeboy::core::observation::NewRunRecordBuilder::new("bench")
                    .component_id("homeboy")
                    .rig_id("studio")
                    .command("homeboy workload run --kind bench gutenberg --run-id cook-79020")
                    .build(),
            )
            .expect("keep");
        store
            .finish_run(&keep.id, RunStatus::Pass, None)
            .expect("finish keep");
        let trace = store
            .start_run(sample_run("trace", "homeboy", "studio", Value::Null))
            .expect("trace");
        store
            .finish_run(&trace.id, RunStatus::Fail, None)
            .expect("finish trace");
        let other = store
            .start_run(
                homeboy::core::observation::NewRunRecordBuilder::new("bench")
                    .component_id("homeboy")
                    .rig_id("other-rig")
                    .command("homeboy workload run --kind bench unrelated --run-id cook-00001")
                    .build(),
            )
            .expect("other");
        store
            .finish_run(&other.id, RunStatus::Pass, None)
            .expect("finish other");

        for (case, args) in [
            (
                "kind/component/rig/status",
                RunsListArgs {
                    kind: Some("bench".to_string()),
                    component_id: Some("homeboy".to_string()),
                    rig: Some("studio".to_string()),
                    status: Some("pass".to_string()),
                    ..list_args()
                },
            ),
            (
                "command",
                RunsListArgs {
                    command_contains: Some("gutenberg".to_string()),
                    ..list_args()
                },
            ),
            (
                "id label",
                RunsListArgs {
                    id: Some("cook-79020".to_string()),
                    ..list_args()
                },
            ),
        ] {
            let (output, _) = list_runs(&test_store(), args, "runs.list").expect("list");
            let RunsOutput::List(output) = output else {
                panic!("expected list output");
            };
            assert_eq!(output.runs.len(), 1, "{case}");
            assert_eq!(output.runs[0].id, keep.id, "{case}");
        }
    });
}

#[test]
fn run_list_rediscovers_lab_agent_task_lineage_from_canonical_metadata() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let metadata = serde_json::json!({
            "lab": { "runner_id": "homeboy-lab", "remote_job_id": "job-11958" },
            "agent_task_run": {
                "run_id": "f89379f1-6b70-4dfe-bdb7-11958",
                "plan_id": "wp-build-ux-review",
                "workspace_identity": {
                    "schema": "homeboy/workspace-identity/v1",
                    "kind": "git-worktree",
                    "locator": "Extra-Chill/wp-build@ux-review"
                },
                "metadata": {
                    "runner_id": "homeboy-lab",
                    "runner_job_id": "job-11958"
                },
                "controller_record": {
                    "remote_command": ["homeboy", "agent-task", "cook", "--goal", "ux-review"]
                },
                "provider_handles": [{ "provider": "pi", "session_id": "session-11958" }]
            },
            "agent_task_aggregate": { "plan_id": "wp-build-ux-review" }
        });
        store
            .import_run(&RunRecord {
                id: "f89379f1-6b70-4dfe-bdb7-11958".to_string(),
                kind: "agent-task".to_string(),
                component_id: Some("wp-build-ux-review".to_string()),
                started_at: "2026-08-08T12:00:00Z".to_string(),
                finished_at: Some("2026-08-08T12:01:00Z".to_string()),
                status: RunStatus::Pass.as_str().to_string(),
                command: Some("homeboy agent-task".to_string()),
                metadata_json: metadata.clone(),
                ..Default::default()
            })
            .expect("agent task observation");
        store
            .import_run(&RunRecord {
                id: "runner-mirror-11958".to_string(),
                kind: "runner-exec".to_string(),
                component_id: Some("homeboy-lab".to_string()),
                started_at: "2026-08-08T12:00:01Z".to_string(),
                finished_at: Some("2026-08-08T12:01:00Z".to_string()),
                status: RunStatus::Pass.as_str().to_string(),
                command: Some("homeboy agent-task cook --goal ux-review".to_string()),
                cwd: Some("/runner/workspaces/wp-build".to_string()),
                homeboy_version: None,
                git_sha: None,
                rig_id: None,
                metadata_json: serde_json::json!({
                    "lab": { "runner_id": "homeboy-lab", "remote_job_id": "job-11958" }
                }),
            })
            .expect("runner mirror observation");

        for args in [
            RunsListArgs {
                id: Some("f89379f1".to_string()),
                ..list_args()
            },
            RunsListArgs {
                workspace: Some("wp-build@ux-review".to_string()),
                ..list_args()
            },
            RunsListArgs {
                command_contains: Some("ux-review".to_string()),
                ..list_args()
            },
        ] {
            let (output, _) = list_runs(&test_store(), args, "runs.list").expect("rediscover run");
            let RunsOutput::List(output) = output else {
                panic!("expected list output");
            };
            assert_eq!(output.runs.len(), 1);
            assert_eq!(output.runs[0].id, "f89379f1-6b70-4dfe-bdb7-11958");
        }
    });
}

#[test]
fn run_discovery_uses_named_provenance_and_normalized_workspace_boundaries() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        store
            .import_run(&RunRecord {
                id: "safe-provenance-run".to_string(),
                kind: "agent-task".to_string(),
                component_id: None,
                started_at: "2026-08-08T12:00:00Z".to_string(),
                finished_at: None,
                status: RunStatus::Pass.as_str().to_string(),
                command: Some("homeboy agent-task".to_string()),
                cwd: Some("/work/wp-build-other".to_string()),
                homeboy_version: None,
                git_sha: None,
                rig_id: None,
                metadata_json: serde_json::json!({
                    "agent_task_run": {
                        "run_id": "safe-provenance-run",
                        "plan_id": "safe-plan",
                        "workspace_identity": { "locator": "/work/team/../wp-build" },
                        "controller_record": {
                            "remote_command": ["homeboy", "agent-task", "cook"]
                        },
                        "metadata": {
                            "unrelated_diagnostic": "super-secret-value"
                        },
                        "latest_executor_evidence": { "input": "super-secret-value" },
                        "provider_handles": [{ "session_id": "provider-session-11958" }]
                    },
                    "agent_task_aggregate": { "diagnostic": "super-secret-value" }
                }),
            })
            .expect("run");

        let (workspace, _) = list_runs(
            &test_store(),
            RunsListArgs {
                workspace: Some("/work/wp-build".to_string()),
                ..list_args()
            },
            "runs.list",
        )
        .expect("normalized workspace match");
        let RunsOutput::List(workspace) = workspace else {
            panic!("expected list output")
        };
        assert_eq!(workspace.runs.len(), 1);

        store
            .import_run(&RunRecord {
                id: "workspace-boundary-false-match".to_string(),
                kind: "agent-task".to_string(),
                started_at: "2026-08-08T12:00:01Z".to_string(),
                status: RunStatus::Pass.as_str().to_string(),
                command: Some("homeboy agent-task".to_string()),
                cwd: Some("/work/wp-build-other".to_string()),
                metadata_json: Value::Null,
                ..Default::default()
            })
            .expect("boundary run");

        let (path_boundary, _) = list_runs(
            &test_store(),
            RunsListArgs {
                workspace: Some("wp-build".to_string()),
                ..list_args()
            },
            "runs.list",
        )
        .expect("workspace boundary filter");
        let RunsOutput::List(path_boundary) = path_boundary else {
            panic!("expected list output")
        };
        assert!(
            path_boundary
                .runs
                .iter()
                .all(|run| run.id != "workspace-boundary-false-match"),
            "wp-build must not match wp-build-other as a path segment"
        );

        let (secret, _) = list_runs(
            &test_store(),
            RunsListArgs {
                command_contains: Some("super-secret-value".to_string()),
                ..list_args()
            },
            "runs.list",
        )
        .expect("secret values are not searchable");
        let RunsOutput::List(secret) = secret else {
            panic!("expected list output")
        };
        assert!(secret.runs.is_empty());

        let (provider, _) = list_runs(
            &test_store(),
            RunsListArgs {
                correlation: Some("provider-session-11958".to_string()),
                ..list_args()
            },
            "runs.list",
        )
        .expect("provider session match");
        let RunsOutput::List(provider) = provider else {
            panic!("expected list output")
        };
        assert_eq!(provider.runs.len(), 1);
    });
}

#[test]
fn run_discovery_walks_beyond_the_prefetch_prefix() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        for index in 0..5 {
            store
                .import_run(&RunRecord {
                    id: format!("run-{index}"),
                    kind: "bench".to_string(),
                    component_id: None,
                    started_at: format!("2026-08-08T12:00:0{index}Z"),
                    finished_at: None,
                    status: RunStatus::Pass.as_str().to_string(),
                    command: Some(
                        if index == 0 {
                            "target-command"
                        } else {
                            "other-command"
                        }
                        .to_string(),
                    ),
                    cwd: None,
                    homeboy_version: None,
                    git_sha: None,
                    rig_id: None,
                    metadata_json: Value::Null,
                })
                .expect("run");
        }
        let (output, _) = list_runs(
            &test_store(),
            RunsListArgs {
                command_contains: Some("target-command".to_string()),
                limit: 1,
                ..list_args()
            },
            "runs.list",
        )
        .expect("list");
        let RunsOutput::List(output) = output else {
            panic!("expected list output")
        };
        assert_eq!(output.runs.len(), 1);
        assert_eq!(output.runs[0].id, "run-0");
        assert!(output.search.complete);
        assert_eq!(output.search.scanned_rows, 5);
    });
}

#[test]
fn runs_reconcile_explicitly_reconciles_owned_dead_running_runs() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        store
            .import_run(&dead_owned_run("dead-owned-run"))
            .expect("import stale fixture");

        let (output, _) = reconcile_runs(
            &test_store(),
            RunsReconcileArgs {
                reason: None,
                dry_run: false,
                limit: 20,
            },
        )
        .expect("reconcile");

        let RunsOutput::Reconcile(output) = output else {
            panic!("expected reconcile output");
        };
        assert_eq!(output.owner, "observation_runs");
        assert_eq!(output.scope, "up to 20 running observation records");
        assert_eq!(
            output.postcondition,
            "every reported orphaned observation record is stale"
        );
        assert_eq!(output.reconciled.len(), 1);
        assert_eq!(output.reconciled[0].id, "dead-owned-run");
        assert_eq!(output.reconciled[0].status, "stale");

        let stored = store
            .get_run("dead-owned-run")
            .expect("get run")
            .expect("run exists");
        assert_eq!(stored.status, "stale");
        assert_eq!(
            stored.metadata_json["homeboy_reconciled"]["reason"],
            "owner_process_not_running"
        );
    });
}

#[test]
fn runs_reconcile_immediately_terminalizes_dead_deploy_observation_owner() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 0.05"])
            .spawn()
            .expect("child process");
        let child_pid = child.id();
        let run = store
            .start_run(sample_run(
                "deploy",
                "site",
                "studio",
                serde_json::json!({
                    "schema": "homeboy/deploy-lifecycle/v1",
                    "phase": "admitted",
                    "homeboy_run_owner": { "pid": child_pid },
                }),
            ))
            .expect("deploy observation");
        let mut metadata = run.metadata_json.clone();
        metadata["homeboy_run_owner"]["pid"] = serde_json::json!(child_pid);
        store
            .update_run_metadata(&run.id, metadata)
            .expect("record child owner");
        child.wait().expect("child exits");

        let (output, _) = reconcile_runs(
            &test_store(),
            RunsReconcileArgs {
                reason: None,
                dry_run: false,
                limit: 20,
            },
        )
        .expect("reconcile");
        let RunsOutput::Reconcile(output) = output else {
            panic!("expected reconcile output");
        };

        assert_eq!(output.reconciled.len(), 1);
        assert_eq!(output.reconciled[0].id, run.id);
        assert_eq!(output.reconciled[0].owner_pid, Some(child_pid));
        assert_eq!(output.reconciled[0].reason, "owner_process_not_running");
        let stored = store.get_run(&run.id).expect("read run").expect("run");
        assert_eq!(stored.status, "stale");
    });
}

#[test]
fn run_show_includes_metadata_and_artifacts() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run(
                "bench",
                "homeboy",
                "studio",
                serde_json::json!({ "scenario_metrics": [] }),
            ))
            .expect("run");
        let artifact_path = home.path().join("bench-results.json");
        std::fs::write(&artifact_path, b"{}").expect("artifact");
        store
            .record_artifact(&run.id, "bench_results", &artifact_path)
            .expect("record artifact");

        let (output, _) = show_run_in_store(&store, &run.id).expect("show");
        let RunsOutput::Show(output) = output else {
            panic!("expected show output");
        };
        assert_eq!(output.run.summary.id, run.id);
        assert_eq!(
            output.run.metadata["scenario_metrics"],
            serde_json::json!([])
        );
        assert_eq!(output.run.artifacts.len(), 1);
        assert_eq!(output.run.artifacts[0].kind, "bench_results");
    });
}

#[test]
fn runs_dossier_aggregates_failure_env_refs_artifacts_and_commands() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let _public_artifact_base = homeboy_core::test_support::EnvVarGuard::unset(
            homeboy::core::artifacts::PUBLIC_ARTIFACT_BASE_URL_ENV,
        );
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run(
                "bench",
                "homeboy",
                "studio",
                serde_json::json!({
                    "exit_code": 1,
                    "error": "budget exceeded",
                    "gate_failures": ["p95_ms exceeded"],
                    "runner_job_id": "job-123",
                    "handoff": { "ref": "handoff-123" },
                    "result": { "ref": "result-123" },
                    "env_resolution": {
                        "schema": "homeboy/env-resolution/v1",
                        "values_redacted": true,
                        "keys": [
                            {
                                "key": "TOKEN",
                                "classification": "secret",
                                "shadowed_source_layers": ["env"]
                            },
                            {
                                "key": "HOMEBOY_RUNTIME_DIR",
                                "classification": "public",
                                "shadowed_source_layers": []
                            }
                        ]
                    }
                }),
            ))
            .expect("run");
        store
            .finish_run(&run.id, RunStatus::Fail, None)
            .expect("finish run");
        let artifact_path = home.path().join("report.json");
        std::fs::write(&artifact_path, b"{}").expect("artifact");
        store
            .record_artifact(&run.id, "report", &artifact_path)
            .expect("record artifact");
        store
            .record_url_artifact(&run.id, "review", "https://example.test/evidence")
            .expect("record url");

        // Evidence flags retain the exact projection payloads, including schema.
        for (proof, dossier) in [(true, false), (false, true), (false, false)] {
            let (actual, actual_exit) =
                super::evidence::project(&store, &run.id, false, proof, dossier)
                    .expect("evidence projection");
            let (expected, expected_exit) = if proof {
                super::proof::proof(&store, &run.id).expect("proof")
            } else if dossier {
                runs_dossier_in_store(&store, &run.id).expect("dossier")
            } else {
                super::evidence::evidence_projection(&store, &run.id, false)
                    .expect("plain evidence")
            };
            assert_eq!(actual_exit, expected_exit);
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
        let (output, _) =
            super::evidence::project(&store, &run.id, false, false, true).expect("dossier");
        let RunsOutput::Dossier(output) = output else {
            panic!("expected dossier output");
        };

        assert_eq!(output.command, "runs.dossier");
        assert_eq!(output.run_id, run.id);
        assert_eq!(output.run_ref, format!("homeboy://run/{}", run.id));
        assert_eq!(output.status.status, "fail");
        assert_eq!(output.status.category.as_deref(), Some("gate_failure"));
        assert_eq!(output.failure.error.as_deref(), Some("budget exceeded"));
        assert_eq!(output.failure.gate_failures, vec!["p95_ms exceeded"]);
        assert_eq!(output.refs.job_ref.as_deref(), Some("job-123"));
        assert_eq!(output.refs.handoff_ref.as_deref(), Some("handoff-123"));
        assert_eq!(output.refs.result_ref.as_deref(), Some("result-123"));
        assert_eq!(
            output.env.schema.as_deref(),
            Some("homeboy/env-resolution/v1")
        );
        assert!(output.env.values_redacted);
        assert_eq!(output.env.key_count, 2);
        assert_eq!(output.env.secret_key_count, 1);
        assert_eq!(output.env.public_key_count, 1);
        assert_eq!(output.env.shadowed_key_count, 1);
        assert_eq!(output.artifacts.count, 2);
        assert_eq!(output.artifacts.reviewer_visible_count, 1);
        assert_eq!(output.artifacts.fetchable_count, 1);
        assert!(output
            .artifacts
            .artifacts
            .iter()
            .any(|artifact| artifact.visibility_hint
                == "operator-local; fetch before sharing with reviewers"));
        assert!(output
            .inspection_commands
            .iter()
            .any(|command| command.command == format!("homeboy runs evidence {}", run.id)));
        assert!(output.next_commands.iter().any(|command| command.command
            == format!("homeboy runs export --run {} --output <dir>", run.id)));
    });
}

#[test]
fn runs_dossier_loads_artifacts_for_a_durable_run_label() {
    with_isolated_home(|_home| {
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(
                homeboy::core::observation::NewRunRecordBuilder::new("agent-task")
                    .metadata(serde_json::json!({"run_id": "dossier-label"}))
                    .build(),
            )
            .expect("run");
        store
            .record_url_artifact(&run.id, "report", "https://example.test/report")
            .expect("artifact");
        drop(store);

        let store = test_store();
        let (output, _) =
            runs_dossier_in_store(&store, "dossier-label").expect("dossier by durable label");
        let RunsOutput::Dossier(output) = output else {
            panic!("expected dossier output");
        };

        assert_eq!(output.run_id, run.id);
        assert_eq!(output.artifacts.count, 1);
        assert_eq!(output.artifacts.artifacts[0].kind, "report");
    });
}

#[test]
fn run_show_reconciles_its_requested_dead_owner_beyond_the_fleet_limit() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        for index in 0..1001 {
            store
                .import_run(&dead_owned_run(&format!("other-dead-owned-run-{index}")))
                .expect("import unrelated stale fixture");
        }
        store
            .import_run(&dead_owned_run("dead-owned-run"))
            .expect("import stale fixture");
        let (output, _) = show_run_in_store(&store, "dead-owned-run").expect("show");
        let RunsOutput::Show(output) = output else {
            panic!("expected show output");
        };
        assert_eq!(output.run.summary.status, "stale");
        assert!(output.run.metadata.get("homeboy_reconciled").is_some());

        let stored = store
            .get_run("dead-owned-run")
            .expect("read selected run")
            .expect("selected run");
        assert_eq!(stored.status, "stale");
    });
}

#[test]
fn runs_env_explains_redacted_lab_env_resolution() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run(
                "bench",
                "homeboy",
                "studio",
                serde_json::json!({
                    "env_resolution": {
                        "schema": "homeboy/env-resolution/v1",
                        "values_redacted": true,
                        "keys": [
                            {
                                "key": "API_TOKEN",
                                "classification": "secret",
                                "value_status": "secret_redacted",
                                "value_preview": "<redacted>",
                                "winning_source_layer": "secret_env_plan_env_delta",
                                "shadowed_source_layers": ["env_delta"],
                                "source_layers": [
                                    {
                                        "source": "env_delta",
                                        "status": "shadowed",
                                        "classification": "secret",
                                        "value_status": "secret_redacted"
                                    },
                                    {
                                        "source": "secret_env_plan_env_delta",
                                        "status": "winner",
                                        "classification": "secret",
                                        "value_status": "secret_redacted"
                                    }
                                ]
                            },
                            {
                                "key": "HOMEBOY_RUNTIME_DIR",
                                "classification": "public",
                                "value_status": "redacted",
                                "value_preview": "<redacted>",
                                "winning_source_layer": "runtime_overlay",
                                "shadowed_source_layers": [],
                                "source_layers": [
                                    {
                                        "source": "runtime_overlay",
                                        "status": "winner",
                                        "classification": "public",
                                        "value_status": "redacted"
                                    }
                                ]
                            }
                        ]
                    }
                }),
            ))
            .expect("run");

        let (output, _) = env(&test_store(), &run.id).expect("runs env");
        let RunsOutput::Env(output) = output else {
            panic!("expected env output");
        };

        assert_eq!(output.command, "runs.env");
        assert_eq!(output.run_id, run.id);
        assert_eq!(output.schema, "homeboy/env-resolution/v1");
        assert!(output.values_redacted);
        assert_eq!(output.summary.key_count, 2);
        assert_eq!(output.summary.secret_key_count, 1);
        assert_eq!(output.summary.public_key_count, 1);
        assert_eq!(output.summary.shadowed_key_count, 1);
        let secret = output
            .keys
            .iter()
            .find(|entry| entry.key == "API_TOKEN")
            .expect("secret entry");
        assert_eq!(secret.winning_source_layer, "secret_env_plan_env_delta");
        assert_eq!(secret.shadowed_source_layers, vec!["env_delta"]);
        assert_eq!(secret.value_preview, "<redacted>");
        assert_eq!(secret.source_layers.len(), 2);
        let serialized = serde_json::to_string(&output).expect("serialize output");
        assert!(serialized.contains("secret_redacted"));
        assert!(!serialized.contains("super-secret"));
    });
}

#[test]
fn runs_env_refuses_unredacted_env_resolution() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run(
                "bench",
                "homeboy",
                "studio",
                serde_json::json!({
                    "env_resolution": {
                        "schema": "homeboy/env-resolution/v1",
                        "values_redacted": false,
                        "keys": [{
                            "key": "API_TOKEN",
                            "value_preview": "super-secret"
                        }]
                    }
                }),
            ))
            .expect("run");

        let error = match env(&test_store(), &run.id) {
            Ok(_) => panic!("unredacted env must fail"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains("not marked redacted"));
        assert!(!message.contains("super-secret"));
    });
}

#[test]
fn artifacts_command_reports_file_paths_and_url_artifacts() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("trace", "homeboy", "studio", Value::Null))
            .expect("run");
        let artifact_path = home.path().join("trace-results.json");
        std::fs::write(&artifact_path, b"{}").expect("artifact");
        store
            .record_artifact(&run.id, "trace_results", &artifact_path)
            .expect("record artifact");
        store
            .record_url_artifact(&run.id, "frontend_url", "https://example.test/")
            .expect("record URL artifact");

        let (output, _) = artifacts(&run.id).expect("artifacts");
        let RunsOutput::Artifacts(output) = output else {
            panic!("expected artifacts output");
        };
        assert_eq!(output.artifacts.len(), 2);
        let file = output
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == "trace_results")
            .expect("file artifact");
        let reported_path = std::path::PathBuf::from(&file.path);
        let expected_file_name = format!("{}-trace-results.json", file.id);
        assert_ne!(reported_path, artifact_path);
        assert!(reported_path.is_file());
        assert_eq!(
            reported_path.file_name().and_then(|name| name.to_str()),
            Some(expected_file_name.as_str())
        );
        let url = output
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == "frontend_url")
            .expect("URL artifact");
        assert_eq!(url.artifact_type, "url");
        assert_eq!(url.url.as_deref(), Some("https://example.test/"));
    });
}

#[test]
fn runner_job_artifact_listing_includes_related_sibling_lab_run_artifacts() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let job_id = "job-123";
        let runner_run = RunRecord {
            id: "runner-exec-lab-job-123".to_string(),
            kind: "runner-exec".to_string(),
            component_id: None,
            started_at: "2026-06-12T00:00:00Z".to_string(),
            finished_at: None,
            status: "running".to_string(),
            command: Some("homeboy workload run --kind bench".to_string()),
            cwd: Some("/srv/homeboy/project".to_string()),
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: serde_json::json!({
                "lab": {
                    "runner": { "id": "lab" },
                    "remote_job": { "id": job_id }
                }
            }),
        };
        store.upsert_imported_run(&runner_run).expect("runner run");
        let remote_run = RunRecord {
            id: "bench-run-1".to_string(),
            kind: "bench".to_string(),
            component_id: Some("homeboy".to_string()),
            started_at: "2026-06-12T00:00:01Z".to_string(),
            finished_at: Some("2026-06-12T00:10:00Z".to_string()),
            status: "pass".to_string(),
            command: Some("homeboy workload run --kind bench".to_string()),
            cwd: Some("/srv/homeboy/project".to_string()),
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: serde_json::json!({
                "lab": { "remote_job_id": job_id }
            }),
        };
        store.upsert_imported_run(&remote_run).expect("remote run");
        let summary = home.path().join("homeboy-summary.json");
        std::fs::write(&summary, br#"{"passed":true}"#).expect("summary");
        let artifact = store
            .record_artifact(&remote_run.id, "homeboy_summary", &summary)
            .expect("artifact");

        let artifacts = runs_service::related_lab_artifacts_for_runner_job(&store, &runner_run)
            .expect("related artifacts");

        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].id, artifact.id);
        assert_eq!(artifacts[0].run_id, remote_run.id);
    });
}

#[test]
fn runner_job_artifact_listing_includes_related_lab_run_artifacts() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let job_id = "job-123";
        let runner_run = RunRecord {
            id: "runner-exec-lab-job-123".to_string(),
            kind: "runner-exec".to_string(),
            component_id: None,
            started_at: "2026-06-12T00:00:00Z".to_string(),
            finished_at: None,
            status: "running".to_string(),
            command: Some("homeboy workload run --kind bench".to_string()),
            cwd: Some("/srv/homeboy/project".to_string()),
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: serde_json::json!({
                "lab": {
                    "runner": { "id": "lab" },
                    "remote_job": { "id": job_id }
                }
            }),
        };
        store.upsert_imported_run(&runner_run).expect("runner run");
        let remote_run = RunRecord {
            id: "woocommerce-fuzz-run".to_string(),
            kind: "fuzz".to_string(),
            component_id: Some("woocommerce".to_string()),
            started_at: "2026-06-12T00:00:01Z".to_string(),
            finished_at: Some("2026-06-12T00:10:00Z".to_string()),
            status: "fail".to_string(),
            command: Some("homeboy workload run --kind fuzz".to_string()),
            cwd: Some("/srv/homeboy/woocommerce".to_string()),
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: serde_json::json!({
                "lab": { "remote_job_id": job_id }
            }),
        };
        store.upsert_imported_run(&remote_run).expect("remote run");
        let runner_summary = home.path().join("runner-matrix-summary.json");
        std::fs::write(
            &runner_summary,
            br#"{"schema":"example/matrix-summary/v1","fixture_count":1,"finding_count":0}"#,
        )
        .expect("runner summary");
        let runner_artifact = store
            .record_artifact(&runner_run.id, "matrix_summary", &runner_summary)
            .expect("runner artifact");
        let remote_summary = home.path().join("woocommerce-fuzz-summary.json");
        std::fs::write(
            &remote_summary,
            br#"{"schema":"example/matrix-summary/v1","fixture_count":99,"finding_count":99,"findings":[{"kind":"unrelated_fuzz","fixture":"cart"}]}"#,
        )
        .expect("remote summary");
        let remote_artifact = store
            .record_artifact(&remote_run.id, "fuzz_matrix_summary", &remote_summary)
            .expect("remote artifact");

        let (output, _) = artifacts(&runner_run.id).expect("artifacts");
        let RunsOutput::Artifacts(output) = output else {
            panic!("expected artifacts output");
        };

        assert!(!output
            .artifacts
            .iter()
            .any(|artifact| artifact.id == remote_artifact.id));
        let summary = output.matrix_summary.expect("matrix summary");
        assert_eq!(summary.fixture_count, 1);
        assert_eq!(summary.finding_count, 0);
        assert_eq!(summary.result_refs.len(), 1);
        assert_eq!(summary.result_refs[0].id, runner_artifact.id);
        assert_eq!(summary.result_refs[0].run_id, runner_run.id);
        assert!(!summary
            .top_diagnostic_kinds
            .iter()
            .any(|count| count.key == "unrelated_fuzz"));
    });
}

#[test]
fn bench_artifact_listing_does_not_include_sibling_lab_run_artifacts() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let job_id = "job-123";
        let requested_run = RunRecord {
            id: "bench-run-1".to_string(),
            kind: "bench".to_string(),
            component_id: Some("homeboy".to_string()),
            started_at: "2026-06-12T00:00:00Z".to_string(),
            finished_at: Some("2026-06-12T00:10:00Z".to_string()),
            status: "fail".to_string(),
            command: Some("homeboy workload run --kind bench".to_string()),
            cwd: Some("/srv/homeboy/project".to_string()),
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: serde_json::json!({
                "lab": {
                    "runner": { "id": "lab" },
                    "remote_job_id": job_id
                }
            }),
        };
        store
            .upsert_imported_run(&requested_run)
            .expect("requested run");
        let sibling_run = RunRecord {
            id: "bench-run-2".to_string(),
            kind: "bench".to_string(),
            component_id: Some("homeboy".to_string()),
            started_at: "2026-06-12T00:00:01Z".to_string(),
            finished_at: Some("2026-06-12T00:10:00Z".to_string()),
            status: "pass".to_string(),
            command: Some("homeboy workload run --kind bench".to_string()),
            cwd: Some("/srv/homeboy/project".to_string()),
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: serde_json::json!({
                "lab": { "remote_job_id": job_id }
            }),
        };
        store
            .upsert_imported_run(&sibling_run)
            .expect("sibling run");
        let requested_summary = home.path().join("requested-summary.json");
        std::fs::write(&requested_summary, br#"{"passed":false}"#).expect("summary");
        let requested_artifact = store
            .record_artifact(&requested_run.id, "bench_results", &requested_summary)
            .expect("requested artifact");
        let sibling_summary = home.path().join("sibling-summary.json");
        std::fs::write(&sibling_summary, br#"{"passed":true}"#).expect("summary");
        store
            .record_artifact(&sibling_run.id, "bench_results", &sibling_summary)
            .expect("sibling artifact");

        let artifacts =
            runs_service::list_artifacts_for_run(&store, &requested_run.id).expect("artifacts");

        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].id, requested_artifact.id);
        assert_eq!(artifacts[0].run_id, requested_run.id);
    });
}

#[test]
fn runner_job_show_and_artifacts_keep_local_evidence_when_refresh_runner_is_unavailable() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = RunRecord {
            id: "runner-exec-missing-lab-job-456".to_string(),
            kind: "runner-exec".to_string(),
            component_id: None,
            started_at: "2026-06-12T00:00:00Z".to_string(),
            finished_at: None,
            status: "running".to_string(),
            command: Some("homeboy workload run --kind bench".to_string()),
            cwd: Some("/srv/homeboy/project".to_string()),
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: serde_json::json!({
                "lab": {
                    "runner": { "id": "missing-lab" },
                    "remote_job": { "id": "job-456" }
                }
            }),
        };
        store.upsert_imported_run(&run).expect("runner run");
        let local = home.path().join("timeout-note.txt");
        std::fs::write(&local, b"still readable").expect("artifact");
        let artifact = store
            .record_artifact(&run.id, "timeout_note", &local)
            .expect("artifact");

        let (output, exit_code) = show_run_in_store(&store, &run.id).expect("show local evidence");
        assert_eq!(exit_code, 0);
        let RunsOutput::Show(output) = output else {
            panic!("expected show output");
        };
        assert_eq!(output.run.summary.id, run.id);
        assert_eq!(output.run.summary.status, "running");

        let (output, exit_code) = artifacts(&run.id).expect("artifacts local evidence");

        assert_eq!(exit_code, 0);
        let RunsOutput::Artifacts(output) = output else {
            panic!("expected artifacts output");
        };
        assert_eq!(output.artifacts.len(), 1);
        assert_eq!(output.artifacts[0].id, artifact.id);
    });
}

#[test]
fn artifacts_command_marks_directory_publication_status_and_command() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let _artifact_url = homeboy_core::test_support::EnvVarGuard::set(
            homeboy::core::artifacts::PUBLIC_ARTIFACT_BASE_URL_ENV,
            "https://artifacts.example.test/homeboy",
        );
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");
        let directory = home.path().join("fuzz-artifacts");
        std::fs::create_dir_all(&directory).expect("directory");
        std::fs::write(directory.join("summary.json"), br#"{"ok":true}"#).expect("file");
        let artifact = store
            .record_directory_artifact_with_metadata(
                &run.id,
                "fuzz_artifacts",
                &directory,
                // A public URL is presentable only with recorded reachability
                // evidence (#16785).
                serde_json::json!({ "public_url_validation": { "reachable": true } }),
            )
            .expect("directory artifact");

        let (output, _) = artifacts(&run.id).expect("artifacts");

        let RunsOutput::Artifacts(output) = output else {
            panic!("expected artifacts output");
        };
        let guidance = output
            .directory_publication
            .iter()
            .find(|entry| entry.artifact_id == artifact.id)
            .expect("directory guidance");
        assert_eq!(guidance.kind, "fuzz_artifacts");
        assert_eq!(guidance.guidance.status, "published");
        assert!(guidance
            .guidance
            .public_url
            .as_deref()
            .expect("public url")
            .starts_with("https://artifacts.example.test/homeboy/"));
        assert!(guidance.guidance.command.is_none());
    });
}

#[test]
fn artifacts_command_lists_copy_paste_get_commands_with_names() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");
        let named_path = home.path().join("named-report.json");
        std::fs::write(&named_path, br#"{"named":true}"#).expect("named artifact");
        let named = store
            .record_artifact_with_metadata(
                &run.id,
                "bench_results",
                &named_path,
                serde_json::json!({ "name": "readable-report" }),
            )
            .expect("named record");
        let duplicate_path = home.path().join("duplicate-report.json");
        std::fs::write(&duplicate_path, br#"{"duplicate":true}"#).expect("duplicate artifact");
        let duplicate = store
            .record_artifact(&run.id, "bench_results", &duplicate_path)
            .expect("duplicate record");

        let (output, _) = artifacts(&run.id).expect("artifacts");

        let RunsOutput::Artifacts(output) = output else {
            panic!("expected artifacts output");
        };
        let named_command = output
            .next_commands
            .iter()
            .find(|command| command.artifact_id == named.id)
            .expect("named command");
        assert_eq!(named_command.token, "readable-report");
        assert_eq!(
            named_command.get_command,
            format!("homeboy runs artifact get {} readable-report", run.id)
        );
        let duplicate_command = output
            .next_commands
            .iter()
            .find(|command| command.artifact_id == duplicate.id)
            .expect("duplicate command");
        assert_eq!(duplicate_command.token, duplicate.id);
        assert_eq!(
            duplicate_command.get_command,
            format!("homeboy runs artifact get {} {}", run.id, duplicate.id)
        );

        let downloaded = home.path().join("downloaded-named.json");
        let (output, _) = artifact_get(
            &store,
            RunsArtifactGetArgs {
                run_id: run.id.clone(),
                artifact_id: "readable-report".to_string(),
                runner: None,
                output: Some(downloaded.clone()),
                field: Vec::new(),
            },
        )
        .expect("get by readable name");
        let RunsOutput::ArtifactGet(output) = output else {
            panic!("expected artifact get output");
        };
        assert_eq!(output.artifact_id, named.id);
        assert_eq!(
            std::fs::read(&downloaded).expect("downloaded named"),
            br#"{"named":true}"#
        );
    });
}

#[test]
fn artifact_get_qualified_reference_copies_retained_bytes_after_producer_removal() {
    with_isolated_home(|home| {
        let store = test_store();
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");
        let source = home.path().join("producer.patch");
        std::fs::write(&source, b"retained producer patch").expect("source");
        let canonical = store.record_artifact_with_metadata(&run.id, "patch", &source,
            serde_json::json!({"agent_task": {"task_id": "producing-task", "logical_artifact_id": "patch"}})).expect("retained record");
        std::fs::remove_file(&source).expect("remove producer");
        let token = format!(
            "homeboy://agent-task/run/{}/artifacts#task=producing-task&artifact=patch",
            run.id
        );
        let destination = home.path().join("selected.patch");
        let (output, _) = artifact_get(
            &store,
            RunsArtifactGetArgs {
                run_id: run.id.clone(),
                artifact_id: token,
                runner: None,
                output: Some(destination.clone()),
                field: vec![],
            },
        )
        .expect("get selected producer bytes");
        let RunsOutput::ArtifactGet(output) = output else {
            panic!("artifact get");
        };
        assert_eq!(output.artifact_id, canonical.id);
        assert_eq!(
            std::fs::read(&destination).expect("bytes"),
            b"retained producer patch"
        );
        assert_eq!(
            homeboy::core::artifact_metadata::sha256_file(&destination)
                .expect("independent digest"),
            canonical.sha256.unwrap()
        );
        for token in [
            source.display().to_string(),
            format!("file://{}", source.display()),
            format!(
                "homeboy://agent-task/run/{}/artifacts#task=wrong-task&artifact=patch",
                run.id
            ),
        ] {
            assert!(artifact_get(
                &store,
                RunsArtifactGetArgs {
                    run_id: run.id.clone(),
                    artifact_id: token,
                    runner: None,
                    output: Some(home.path().join("unauthorized.patch")),
                    field: vec![]
                }
            )
            .is_err());
            assert!(!home.path().join("unauthorized.patch").exists());
        }
    });
}

#[test]
fn artifact_get_status_pointer_retrieves_retained_patch_after_producer_removal() {
    with_isolated_home(|home| {
        const RUN: &str = "status-pointer-cli-proof";
        let lifecycle =
            homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("rooted lifecycle");
        let uri = format!("homeboy://agent-task/run/{RUN}/artifacts#task=producer&artifact=patch");
        let record: homeboy::agents::agent_task_lifecycle::AgentTaskRunRecord = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-run/v1", "run_id": RUN, "plan_id": "status-pointer-cli-proof",
            "state": "succeeded", "submitted_at": "2026-10-08T00:00:00Z",
            "plan_path": home.path().join("plan.json"),
            "artifact_refs": [{"task_id": "producer", "kind": "patch", "uri": uri}]
        })).expect("lifecycle fixture");
        lifecycle
            .write_record(&record)
            .expect("persist lifecycle through its owner");
        homeboy::agents::orchestration::register();
        let store = test_store();
        let producer = home.path().join("producer.patch");
        let bytes = b"diff --git a/source b/source\n+status pointer CLI proof\n";
        std::fs::write(&producer, bytes).expect("producer bytes");
        let expected_digest =
            homeboy::core::artifact_metadata::sha256_file(&producer).expect("producer digest");
        let canonical = store
            .record_artifact_with_id(
                RUN,
                "patch",
                &producer,
                "controller-retained-cli-patch",
                serde_json::json!({
                    "agent_task": {"task_id": "producer", "logical_artifact_id": "patch"}
                }),
            )
            .expect("retain patch in real store");
        assert_eq!(canonical.sha256.as_deref(), Some(expected_digest.as_str()));
        let run = homeboy_control_plane_contract::RunId::new(RUN).expect("run identity");
        let status =
            homeboy::core::control_plane::run(&run).expect("registered orchestration status");
        let pointer = status
            .artifacts
            .into_iter()
            .find(|reference| reference.uri == uri)
            .expect("actual status pointer");
        assert_ne!(pointer.id, canonical.id);
        std::fs::remove_file(&producer).expect("remove producer before artifact_get");
        assert!(!producer.exists());
        for (index, token) in [pointer.id.clone(), format!("artifact/{}", pointer.id)]
            .into_iter()
            .enumerate()
        {
            let destination = home.path().join(format!("status-pointer-{index}.patch"));
            // This is the existing CLI handler on both base and candidate; the
            // baseline has no new reference-selection APIs to invoke directly.
            let (output, exit_code) = artifact_get(&store, RunsArtifactGetArgs {
                run_id: RUN.to_string(), artifact_id: token.clone(), runner: None,
                output: Some(destination.clone()), field: Vec::new(),
            }).unwrap_or_else(|error| panic!("status pointer `{token}` must retrieve retained bytes through artifact_get: {error}"));
            assert_eq!(exit_code, 0);
            let RunsOutput::ArtifactGet(output) = output else {
                panic!("artifact get output");
            };
            assert_eq!(output.artifact_id, canonical.id);
            assert_eq!(
                std::fs::read(&destination).expect("retrieved destination"),
                bytes
            );
            assert_eq!(
                homeboy::core::artifact_metadata::sha256_file(&destination)
                    .expect("independent destination digest"),
                expected_digest
            );
        }
    });
}

#[test]
fn artifact_get_accepts_listed_tokens_and_names_the_default_destination() {
    with_isolated_home(|home| {
        let store = test_store();
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .unwrap();
        let source = home.path().join(".tmp1234");
        std::fs::write(&source, b"candidate").unwrap();
        let artifact = store
            .record_artifact(&run.id, "git_bundle", &source)
            .unwrap();
        store.update_artifact_metadata(&artifact.id, serde_json::json!({"name": "candidate.bundle", "agent_task": {"logical_artifact_id": "cook-homeboy-attempt-1-patch"}})).unwrap();
        for token in [
            artifact.id.as_str(),
            "cook-homeboy-attempt-1-patch",
            "git_bundle",
        ] {
            let destination = home.path().join("retrieved.bundle");
            let (output, _) = artifact_get(
                &store,
                RunsArtifactGetArgs {
                    run_id: run.id.clone(),
                    artifact_id: token.to_string(),
                    runner: None,
                    output: Some(destination.clone()),
                    field: vec![],
                },
            )
            .unwrap();
            let RunsOutput::ArtifactGet(output) = output else {
                panic!("get")
            };
            assert_eq!(std::path::Path::new(&output.output_path), destination);
            assert!(std::path::Path::new(&output.output_path).is_absolute());
            assert_eq!(std::fs::read(destination).unwrap(), b"candidate");
        }
        let (output, _) = artifact_get(
            &store,
            RunsArtifactGetArgs {
                run_id: run.id,
                artifact_id: artifact.id,
                runner: None,
                output: None,
                field: vec![],
            },
        )
        .unwrap();
        let RunsOutput::ArtifactGet(output) = output else {
            panic!("get")
        };
        let path = std::path::Path::new(&output.output_path);
        let root = homeboy::core::paths::PathRoots::from_environment().unwrap();
        assert_eq!(
            path,
            root.artifacts()
                .join("runner/controller")
                .join(&output.run_id)
                .join("candidate.bundle")
        );
        assert_eq!(std::fs::read(path).unwrap(), b"candidate");
        use homeboy::core::runner_download_cache::{
            read_download_ownership, RunnerDownloadIntent, RunnerDownloadOwnership,
        };
        assert_eq!(
            read_download_ownership(path.parent().unwrap()),
            RunnerDownloadOwnership::Tagged(RunnerDownloadIntent::OperatorPull)
        );
    });
}

#[test]
fn artifact_get_canonical_pin_outranks_older_friendly_alias() {
    with_isolated_home(|home| {
        let store = test_store();
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");
        let source = home.path().join("canonical.patch");
        std::fs::write(&source, b"canonical patch bytes").expect("source");
        let canonical = store
            .record_artifact(&run.id, "patch", &source)
            .expect("canonical");
        let mut alias = canonical.clone();
        alias.id = "older-alias".to_string();
        alias.kind = canonical.id.clone();
        alias.created_at = "2000-01-01T00:00:00Z".to_string();
        alias.path = home.path().join("wrong.patch").display().to_string();
        std::fs::write(&alias.path, b"wrong bytes").expect("alias bytes");
        store.import_artifact(&alias).expect("alias record");
        let destination = home.path().join("retrieved.patch");
        let (output, _) = artifact_get(
            &store,
            RunsArtifactGetArgs {
                run_id: run.id,
                artifact_id: canonical.id.clone(),
                runner: None,
                output: Some(destination.clone()),
                field: Vec::new(),
            },
        )
        .expect("canonical get");
        let RunsOutput::ArtifactGet(output) = output else {
            panic!("artifact get");
        };
        assert_eq!(output.artifact_id, canonical.id);
        assert_eq!(
            std::fs::read(&destination).expect("bytes"),
            b"canonical patch bytes"
        );
        assert_eq!(
            homeboy::core::artifact_metadata::sha256_file(&destination).expect("digest"),
            canonical.sha256.expect("recorded digest")
        );
    });
}

#[test]
fn artifact_get_field_selector_projects_only_requested_fields() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");
        let artifact_path = home.path().join("bench-results.json");
        std::fs::write(&artifact_path, br#"{"ok":true}"#).expect("artifact");
        let artifact = store
            .record_artifact(&run.id, "bench_results", &artifact_path)
            .expect("record artifact");
        let output_path = home.path().join("downloaded.json");

        let (output, _) = artifact_get(
            &store,
            RunsArtifactGetArgs {
                run_id: run.id.clone(),
                artifact_id: artifact.id.clone(),
                runner: None,
                output: Some(output_path.clone()),
                field: vec!["$.output_path".to_string(), "$.artifact_id".to_string()],
            },
        )
        .expect("get artifact with field selector");

        // The artifact bytes are still written even when fields are projected.
        assert_eq!(
            std::fs::read(&output_path).expect("downloaded"),
            br#"{"ok":true}"#
        );

        let RunsOutput::FieldSelection(selection) = output else {
            panic!("expected field-selection output");
        };
        assert_eq!(selection.command, "runs.field");
        assert_eq!(selection.run_id, run.id);
        assert_eq!(selection.artifact_id.as_deref(), Some(artifact.id.as_str()));
        assert_eq!(selection.fields.len(), 2);
        assert_eq!(selection.fields[0].field, "$.output_path");
        assert_eq!(
            selection.fields[0].value,
            Value::String(output_path.display().to_string())
        );
        assert_eq!(selection.fields[1].field, "$.artifact_id");
        assert_eq!(
            selection.fields[1].value,
            Value::String(artifact.id.clone())
        );
    });
}

#[test]
fn show_run_field_selector_projects_run_detail_fields() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");

        let (output, _) = show_run_in_store(&store, &run.id).expect("show");
        let (selection_output, _) =
            super::handlers::apply_field_selection(output, &["$.status".to_string()])
                .expect("apply field selection");
        let RunsOutput::FieldSelection(selection) = selection_output else {
            panic!("expected field-selection output");
        };
        assert_eq!(selection.run_id, run.id);
        assert!(selection.artifact_id.is_none());
        assert_eq!(selection.fields[0].field, "$.status");
        assert_eq!(selection.fields[0].value, Value::String("running".into()));
    });
}

#[test]
fn artifact_get_fetches_nested_publication_artifact_store_ref() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");
        let locator = "homeboy/workflow-bench/runs/run-1/artifacts/scenario/adapter/attempt-1/nested-result.json";
        let package_root = home.path().join("publication-package");
        let nested_source = package_root.join("scenario/adapter/attempt-1/nested-result.json");
        std::fs::create_dir_all(nested_source.parent().expect("nested parent"))
            .expect("create nested parent");
        std::fs::write(&nested_source, br#"{"nested":true}"#).expect("nested bytes");
        let manifest_path = package_root.join("manifest.json");
        std::fs::write(
            &manifest_path,
            serde_json::json!({
                "id": "publication-run-1",
                "artifacts": [{
                    "id": "scenario/adapter/attempt-1/nested-result",
                    "kind": "nested-publication-artifact",
                    "locator": {
                        "type": "artifact-store",
                        "value": locator,
                    },
                    "media_type": "application/json"
                }]
            })
            .to_string(),
        )
        .expect("manifest bytes");
        let manifest_artifact = store
            .record_artifact(&run.id, "publication_manifest", &manifest_path)
            .expect("record manifest");
        let artifact_root = home.path().join(".local/share/homeboy/artifacts");
        let materialized = artifact_root.join(locator);

        assert!(materialized.is_file());
        let nested = store
            .get_artifact_for_run_token(&run.id, "nested-result")
            .expect("lookup nested")
            .expect("nested artifact indexed");
        assert_ne!(nested.id, manifest_artifact.id);
        assert_eq!(nested.path, materialized.to_string_lossy());

        let output_path = home.path().join("downloaded-nested.json");
        let (output, _) = artifact_get(
            &store,
            RunsArtifactGetArgs {
                run_id: run.id.clone(),
                artifact_id: "nested-result".to_string(),
                runner: None,
                output: Some(output_path.clone()),
                field: Vec::new(),
            },
        )
        .expect("get nested artifact");

        let RunsOutput::ArtifactGet(output) = output else {
            panic!("expected artifact get output");
        };
        assert_eq!(output.command, "runs.artifact.get");
        assert_eq!(output.artifact_id, nested.id);
        assert_eq!(
            std::fs::read(&output_path).expect("downloaded nested"),
            br#"{"nested":true}"#
        );
    });
}

#[test]
fn artifacts_index_and_fetch_nested_visual_summary_refs_from_public_urls() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run(
                "fixture.matrix",
                "static-site-importer",
                "ssi",
                Value::Null,
            ))
            .expect("run");
        // The local runner directory has already been cleaned. The declared
        // public URLs are the only valid evidence source for this run.
        let public_url = serve_public_artifact_base_once(200);
        let summary = home.path().join("fixture-result.json");
        std::fs::write(
            &summary,
            serde_json::json!({
                "fixtures": [{
                    "fixture_id": "15-saas",
                    "visual_compare": { "artifacts": [
                        { "id": "visual_compare_15-saas_source", "kind": "visual_source", "path": "/gone/source.png", "public_url": format!("{public_url}/source.png") },
                        { "id": "visual_compare_15-saas_candidate", "kind": "visual_candidate", "path": "/gone/candidate.png", "public_url": format!("{public_url}/candidate.png") },
                        { "id": "visual_compare_15-saas_diff", "kind": "visual_diff", "path": "/gone/diff.png", "public_url": format!("{public_url}/diff.png") },
                        { "artifact_id": "visual_compare_15-saas_dom", "kind": "dom_snapshot", "path": "/gone/dom.html", "public_url": format!("{public_url}/dom.html") }
                    ]}
                }]
            })
            .to_string(),
        )
        .expect("summary");
        store
            .record_artifact(&run.id, "fixture_result", &summary)
            .expect("record summary");

        let (listed, _) = artifacts(&run.id).expect("list artifacts");
        let RunsOutput::Artifacts(listed) = listed else {
            panic!("expected artifacts")
        };
        assert_eq!(listed.artifacts.len(), 5);
        for id in [
            "visual_compare_15-saas_source",
            "visual_compare_15-saas_candidate",
            "visual_compare_15-saas_diff",
            "visual_compare_15-saas_dom",
        ] {
            assert!(
                listed.artifacts.iter().any(|artifact| {
                    artifact.metadata_json["original_manifest_id"] == id
                        && artifact.artifact_type == "url"
                }),
                "missing indexed {id}"
            );
        }

        let output_path = home.path().join("visual-source.png");
        let (fetched, _) = artifact_get(
            &store,
            RunsArtifactGetArgs {
                run_id: run.id.clone(),
                artifact_id: "visual_compare_15-saas_source".to_string(),
                runner: None,
                output: Some(output_path.clone()),
                field: Vec::new(),
            },
        )
        .expect("fetch public fallback");
        let RunsOutput::ArtifactGet(fetched) = fetched else {
            panic!("expected artifact get")
        };
        assert_eq!(
            std::fs::read(&output_path).expect("downloaded bytes"),
            b"{}"
        );
        assert_eq!(fetched.size_bytes, Some(2));
    });
}

#[test]
fn artifacts_command_derives_viewer_links_from_public_artifact_url_metadata() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let public_artifact_base = serve_public_artifact_base(200, 2);
        let _artifact_url = homeboy_core::test_support::EnvVarGuard::set(
            homeboy::core::artifacts::PUBLIC_ARTIFACT_BASE_URL_ENV,
            &public_artifact_base,
        );
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");
        let locator =
            "homeboy/workflow-bench/runs/run-1/artifacts/scenario/adapter/attempt-1/replay.json";
        let package_root = home.path().join("publication-package");
        let nested_source = package_root.join("scenario/adapter/attempt-1/replay.json");
        std::fs::create_dir_all(nested_source.parent().expect("nested parent"))
            .expect("create nested parent");
        std::fs::write(&nested_source, br#"{"steps":[]}"#).expect("nested bytes");
        let manifest_path = package_root.join("manifest.json");
        std::fs::write(
            &manifest_path,
            serde_json::json!({
                "id": "publication-run-1",
                "artifacts": [{
                    "id": "scenario/adapter/attempt-1/replay",
                    "kind": "replay-artifact",
                    "locator": {
                        "type": "artifact-store",
                        "value": locator,
                    },
                    "contentType": "application/json",
                    "sha256": {
                        "algorithm": "sha256",
                        "value": "abc123"
                    },
                    "viewer": {
                        "kind": "hosted-blueprint",
                        "base": "https://example.com/blueprint-viewer/",
                        "query": {
                            "parameter": "blueprint-url",
                            "value": { "source": "public-artifact-url" },
                            "encoding": "url"
                        },
                        "replay": {
                            "status": "partial",
                            "limitations": ["fixture limitation"]
                        }
                    }
                }]
            })
            .to_string(),
        )
        .expect("manifest bytes");
        store
            .record_artifact(&run.id, "publication_manifest", &manifest_path)
            .expect("record manifest");

        let (output, _) = artifacts(&run.id).expect("artifacts");
        let RunsOutput::Artifacts(output) = output else {
            panic!("expected artifacts output");
        };
        let replay = output
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == "replay-artifact")
            .expect("replay artifact");
        let artifact_url = replay.public_url.as_deref().expect("public url");
        assert_eq!(
            artifact_url,
            format!(
                "{public_artifact_base}/homeboy/workflow-bench/runs/run-1/artifacts/scenario/adapter/attempt-1/replay.json"
            )
        );
        assert!(!artifact_url.ends_with("/content"));
        assert_eq!(replay.mime.as_deref(), Some("application/json"));
        assert_eq!(replay.sha256.as_deref(), Some("abc123"));
        assert_eq!(replay.viewer_links[0].kind, "hosted-blueprint");
        assert_eq!(
            replay.viewer_url.as_deref(),
            Some(replay.viewer_links[0].url.as_str())
        );
        assert!(replay.viewer_links[0]
            .url
            .starts_with("https://example.com/blueprint-viewer/?blueprint-url="));
        assert!(replay.viewer_links[0]
            .url
            .contains("http%3A%2F%2F127.0.0.1%3A"));
        assert_eq!(
            replay.metadata_json["public_url_validation"]["reachable"],
            true
        );
        assert_eq!(
            replay.viewer_links[0]
                .replay
                .as_ref()
                .and_then(|replay| replay.get("status"))
                .and_then(Value::as_str),
            Some("partial")
        );
        assert_eq!(
            replay.metadata_json["viewer"]["query"]["value"]["source"],
            "public-artifact-url"
        );
    });
}

#[test]
fn artifacts_command_suppresses_viewer_links_when_public_url_is_unreachable() {
    with_isolated_home(|home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let public_artifact_base = serve_public_artifact_base(404, 2);
        let _artifact_url = homeboy_core::test_support::EnvVarGuard::set(
            homeboy::core::artifacts::PUBLIC_ARTIFACT_BASE_URL_ENV,
            &public_artifact_base,
        );
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("bench", "homeboy", "studio", Value::Null))
            .expect("run");
        let artifact_path = home.path().join("blueprint.after.json");
        std::fs::write(&artifact_path, br#"{"steps":[]}"#).expect("artifact bytes");
        store
            .record_artifact_with_metadata(
                &run.id,
                "bench_artifact",
                &artifact_path,
                serde_json::json!({
                    "viewer": {
                        "kind": "hosted-blueprint",
                        "base": "https://example.com/blueprint-viewer/",
                        "query": {
                            "parameter": "blueprint-url",
                            "value": { "source": "public-artifact-url" },
                            "encoding": "url"
                        }
                    }
                }),
            )
            .expect("record artifact");

        let (output, _) = artifacts(&run.id).expect("artifacts");
        let RunsOutput::Artifacts(output) = output else {
            panic!("expected artifacts output");
        };
        let artifact = output
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == "bench_artifact")
            .expect("bench artifact");

        assert_eq!(artifact.public_url, None);
        assert!(artifact.viewer_links.is_empty());
        assert_eq!(artifact.viewer_url, None);
        assert_eq!(
            artifact.metadata_json["public_url_validation"]["reachable"],
            false
        );
        assert_eq!(
            artifact.metadata_json["public_url_validation"]["status_code"],
            404
        );
    });
}

#[test]
fn findings_command_lists_records() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .start_run(sample_run("lint", "homeboy", "studio", Value::Null))
            .expect("run");
        let recorded = store
            .record_findings(&[NewFindingRecord {
                run_id: run.id.clone(),
                tool: "lint".to_string(),
                rule: Some("security".to_string()),
                file: Some("src/foo.php".to_string()),
                line: Some(12),
                severity: Some("error".to_string()),
                fingerprint: Some("src/foo.php::security".to_string()),
                message: "Missing escaping".to_string(),
                fixable: Some(true),
                metadata_json: serde_json::json!({ "category": "security" }),
            }])
            .expect("finding");

        let (output, _) = findings::findings(
            &test_store(),
            findings::RunsFindingsArgs {
                run_id: run.id,
                tool: Some("lint".to_string()),
                file: Some("src/foo.php".to_string()),
                fingerprint: None,
                limit: 20,
            },
        )
        .expect("list findings");
        let RunsOutput::Findings(output) = output else {
            panic!("expected findings output");
        };
        assert_eq!(output.findings.len(), 1);
        assert_eq!(output.findings[0].id, recorded[0].id);
        assert_eq!(output.findings[0].finding.message, "Missing escaping");
        assert_eq!(
            output.findings[0].finding.category.as_deref(),
            Some("security")
        );
        assert_eq!(output.findings[0].finding.fix.fixable, Some(true));
    });
}

#[test]
fn latest_run_command_returns_newest_matching_run() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let old = store
            .start_run(sample_run("lint", "homeboy", "studio", Value::Null))
            .expect("old");
        store
            .finish_run(&old.id, RunStatus::Pass, None)
            .expect("finish old");
        let latest = store
            .start_run(sample_run("lint", "homeboy", "studio", Value::Null))
            .expect("latest");
        store
            .finish_run(&latest.id, RunStatus::Fail, None)
            .expect("finish latest");

        let (output, _) = latest::latest_run(latest::RunsLatestRunArgs {
            kind: Some("lint".to_string()),
            component_id: Some("homeboy".to_string()),
            rig: Some("studio".to_string()),
            status: None,
        })
        .expect("latest run");

        let RunsOutput::LatestRun(output) = output else {
            panic!("expected latest run output");
        };
        assert_eq!(output.command, "runs.latest-run");
        assert_eq!(output.run.id, latest.id);
    });
}

#[test]
fn bench_history_orders_and_filters_by_scenario() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let old = store
            .start_run(sample_run(
                "bench",
                "homeboy",
                "studio",
                serde_json::json!({
                    "case_ids": ["cold"], "metrics": { "cold/p95_ms": 10.0 }
                }),
            ))
            .expect("old");
        store
            .finish_run(&old.id, RunStatus::Pass, None)
            .expect("finish old");
        let new = store
            .start_run(sample_run(
                "bench",
                "homeboy",
                "studio",
                serde_json::json!({
                    "case_ids": ["cold"], "metrics": { "cold/p95_ms": 12.0 }
                }),
            ))
            .expect("new");
        store
            .finish_run(&new.id, RunStatus::Pass, None)
            .expect("finish new");

        let (output, _) = list_runs(
            &test_store(),
            RunsListArgs {
                kind: Some("bench".to_string()),
                component_id: Some("homeboy".to_string()),
                rig: Some("studio".to_string()),
                scenario_id: Some("cold".to_string()),
                ..list_args()
            },
            "runs.list",
        )
        .expect("history");
        let RunsOutput::List(output) = output else {
            panic!("expected history output");
        };
        assert_eq!(output.runs.len(), 2);
        assert_eq!(output.runs[0].id, new.id);
        assert_eq!(output.runs[1].id, old.id);
    });
}

#[test]
fn artifact_list_opens_full_stderr_from_a_failed_workflow_exec() {
    use homeboy::core::api_jobs::JobStore;
    use homeboy::core::daemon::{workflow_job, DaemonControllerJobService};
    use homeboy::core::workflow::definition::WorkflowDefinition;
    use serde_json::json;
    use std::time::{Duration, Instant};

    with_isolated_home(|home| {
        let definition = WorkflowDefinition::from_value(json!({
            "schema": "homeboy/workflow/v1",
            "id": "failed-exec-output",
            "steps": [{"id": "replay", "capacity": "none", "exec": {"program": "sh", "args": ["-c",
                "echo started; echo 'Error: replay failed' >&2; i=1; while [ \"$i\" -le 50 ]; do echo \"  at frame $i\" >&2; i=$((i+1)); done; exit 1"
            ]}}]
        })).unwrap();
        let inputs = definition.resolve_inputs(&Default::default()).unwrap();
        let request = workflow_job::WorkflowJobRequest {
            schema: workflow_job::WORKFLOW_JOB_REQUEST_SCHEMA.into(),
            instance: definition.instance_id(&inputs, None),
            definition_digest: definition.digest(),
            definition,
            inputs,
            homeboy_program: "/bin/sh".into(),
            cwd: home.path().display().to_string(),
            programs: [("sh".into(), "/bin/sh".into())].into(),
            instance_name: None,
            resumed_from: None,
            upgraded: None,
            definition_source: None,
            parent: None,
            env: Default::default(),
            homeboy_env: Default::default(),
            notification_route: None,
            cadence_slot: false,
        };
        workflow_job::register_workflow_job_driver();
        let store =
            JobStore::open_without_reconciliation(homeboy::core::paths::observation_db().unwrap())
                .unwrap();
        let service = DaemonControllerJobService::new(store);
        let job = service
            .submit_with_disposition(request.submission().unwrap())
            .unwrap()
            .job;
        let deadline = Instant::now() + Duration::from_secs(15);
        while !service
            .status(&job.id.to_string())
            .unwrap()
            .status
            .is_terminal()
        {
            assert!(Instant::now() < deadline, "workflow did not settle");
            std::thread::sleep(Duration::from_millis(25));
        }
        let view = workflow_job::read_workflow_status(&request.instance).unwrap();
        assert_eq!(view["status"], "failed", "{view}");
        let reason = view["reason"].as_str().unwrap();
        assert!(
            reason.contains("Error: replay failed | at frame 50"),
            "{reason}"
        );

        use clap::Parser;
        let cli = crate::cli_surface::Cli::try_parse_from([
            "homeboy",
            "runs",
            "artifact",
            "list",
            &request.instance,
        ])
        .unwrap();
        let crate::cli_surface::Commands::Runs(args) = cli.command else {
            unreachable!()
        };
        let (list, code) = super::run(args).unwrap();
        assert_eq!(code, 0);
        let list = serde_json::to_value(list).unwrap();
        let rows = list["payload"]["artifacts"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{list}");
        for (stream, expected) in [
            ("stdout", "started\n".to_owned()),
            (
                "stderr",
                format!(
                    "Error: replay failed\n{}",
                    (1..=50)
                        .map(|i| format!("  at frame {i}\n"))
                        .collect::<String>()
                ),
            ),
        ] {
            let row = rows
                .iter()
                .find(|row| row["id"].as_str().unwrap().ends_with(stream))
                .unwrap();
            assert_eq!(row["step"], "replay");
            assert!(reason.contains(row["handle"].as_str().unwrap()), "{reason}");
            let args = super::RunsArtifactShowArgs {
                run_id: request.instance.clone(),
                artifact_id: row["id"].as_str().unwrap().to_owned(),
                tail: Some(100),
                grep: None,
            };
            assert_eq!(super::artifact_show::run(args).unwrap(), (expected, 0));
        }
    });
}

#[test]
fn artifact_list_opens_persisted_gate_logs_for_a_run_or_cook() {
    use clap::Parser;
    use homeboy::agents::{agent_task_lifecycle, agent_task_schedule::AgentTaskPlan};
    use serde_json::json;

    with_isolated_home(|_| {
        let lifecycle = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        let cook = "cook-gate-logs";
        let plan = AgentTaskPlan::new("verify-artifacts", Vec::new());
        let attempts = ["gate-log-attempt-one", "gate-log-attempt-two"];
        for (index, attempt) in attempts.iter().enumerate() {
            agent_task_lifecycle::submit_plan(&plan, Some(attempt)).unwrap();
            lifecycle
                .record_cook_attempt(cook, index as u32 + 1, attempt)
                .unwrap();
            lifecycle.record_promotion(attempt, json!({
                "schema": "homeboy/agent-task-promotion-report/v1",
                "status": "gate_failed",
                "deterministic_gates": [
                    {"id": "verify-tests", "status": "failed", "stderr": format!("failed on {attempt}\n")},
                    {"id": "private-tests", "status": "failed", "visibility": "private", "stderr": "not for publication"}
                ]
            })).unwrap();
        }

        let parse = |argv: Vec<String>| {
            let cli = crate::cli_surface::Cli::try_parse_from(argv).unwrap();
            let crate::cli_surface::Commands::Runs(args) = cli.command else {
                unreachable!()
            };
            args
        };
        for (scope, expected) in [(attempts[0], &attempts[..1]), (cook, &attempts[..])] {
            let argv = format!("homeboy runs artifact list {scope}");
            let parse_command = |command: &str| parse(shlex::split(command).unwrap());
            let (output, code) = super::run(parse_command(&argv)).unwrap();
            assert_eq!(code, 0);
            let output = serde_json::to_value(output).unwrap();
            let artifacts = output["payload"]["artifacts"].as_array().unwrap();
            assert_eq!(artifacts.len(), expected.len(), "{output}");
            let table = super::artifact_list::render_table(&output).unwrap();
            for (row, attempt) in artifacts.iter().zip(expected) {
                let log = format!("failed on {attempt}\n");
                assert_eq!(row["run_id"], *attempt);
                assert_eq!(row["kind"], "gate-log");
                assert_eq!(row["step"], "verify");
                assert_eq!(row["gate"], "verify-tests");
                assert_eq!(row["size_bytes"], log.len());
                let command = row["show_command"].as_str().unwrap();
                assert!(table.contains(command));
                let args = parse_command(command).into_artifact_show().ok().unwrap();
                assert_eq!(super::artifact_show::run(args).unwrap(), (log, 0));
            }
        }
    });
}

#[test]
fn runs_show_cook_id_follows_latest_attempt_not_admission_pass() {
    with_isolated_home(|_| {
        use homeboy::agents::agent_task_lifecycle;
        use homeboy::agents::agent_task_schedule::AgentTaskPlan;

        let cook_id = "agent-task-cook-watch";
        let lifecycle =
            agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().expect("lifecycle");
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&lifecycle, cook_id)
            .expect("parent");
        let attempt_id = "agent-task-cook-watch-attempt-1-abcd1234";
        let plan = AgentTaskPlan::new("watch-attempt", Vec::new());
        agent_task_lifecycle::submit_plan(&plan, Some(attempt_id)).expect("attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(&lifecycle, cook_id, 1, attempt_id)
            .expect("index");

        let store = test_store();
        let (output, _) = show_run_in_store(&store, cook_id).expect("show indexed cook");
        let RunsOutput::Show(show) = output else {
            panic!("expected show output");
        };
        assert_eq!(show.run.summary.id, cook_id);
        assert_ne!(
            show.run.summary.status, "pass",
            "admission bookkeeping must not report pass"
        );

        // Persist the refusal through the writer so the Cook root settles too (#19398).
        agent_task_lifecycle::record_pre_execution_failure_in_store(
            &lifecycle,
            attempt_id,
            &plan,
            "lab_admission",
            &homeboy::core::Error::internal_unexpected("admission failed"),
        )
        .expect("fail attempt before provider dispatch");

        let (output, _) = show_run_in_store(&store, cook_id).expect("show failed cook");
        let RunsOutput::Show(show) = output else {
            panic!("expected show output");
        };
        assert_eq!(show.run.summary.id, cook_id);
        // The cook id reports its selected attempt's canonical Cook state,
        // the same one `agent-task status` reports (#15885).
        assert_eq!(show.run.summary.status, "failed");
        assert_eq!(
            show.run.cook.as_ref().map(|cook| cook.run_id.as_str()),
            Some(attempt_id)
        );
        assert_eq!(show.run.observation_status.as_deref(), Some("fail"));
    });
}

#[test]
fn cook_row_follows_stored_root_through_recovery() {
    with_isolated_home(|_| {
        use homeboy::agents::agent_task_lifecycle;
        use homeboy::agents::agent_task_schedule::AgentTaskPlan;

        let cook_id = "agent-task-cook-row";
        let lifecycle =
            agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().expect("lifecycle");
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&lifecycle, cook_id)
            .expect("parent");
        let first = "agent-task-cook-row-attempt-1-abcd1234";
        agent_task_lifecycle::submit_plan(&AgentTaskPlan::new("row-1", Vec::new()), Some(first))
            .expect("attempt 1");
        agent_task_lifecycle::record_cook_attempt_in_store(&lifecycle, cook_id, 1, first)
            .expect("index attempt 1");
        let store = test_store();
        let row = |id: &str| store.get_run(id).expect("read row").expect("row");
        let running_ids = || {
            let mut args = list_args();
            args.status = Some("running".to_string());
            let (output, _) = list_runs(&test_store(), args, "runs.list").expect("list");
            let RunsOutput::List(output) = output else {
                panic!("expected list output");
            };
            output
                .runs
                .into_iter()
                .map(|run| run.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(row(cook_id).status, "running");
        assert!(running_ids().contains(&cook_id.to_string()));

        // The attempt ends: the stored Cook row ends with it, so a status
        // filter and every other row reader agree with `agent-task status`.
        use homeboy_core::cook_status::CookStatus;
        let settle = |id, status, code| {
            agent_task_lifecycle::record_cook_terminal_result_with_reason_in_store(
                &lifecycle, id, status, code, None,
            )
            .expect("settle Cook exit")
        };
        settle(first, CookStatus::Failed, 1);
        let ended = row(cook_id);
        assert_eq!(ended.status, "fail");
        assert_eq!(ended.finished_at, row(first).finished_at);
        assert!(ended.finished_at.is_some());
        assert!(!running_ids().contains(&cook_id.to_string()));

        // Recovery registers a new latest attempt: the Cook runs again.
        let second = "agent-task-cook-row-attempt-2-ef567890";
        agent_task_lifecycle::submit_plan(&AgentTaskPlan::new("row-2", Vec::new()), Some(second))
            .expect("attempt 2");
        agent_task_lifecycle::record_cook_attempt_in_store(&lifecycle, cook_id, 2, second)
            .expect("index attempt 2");
        let recovered = row(cook_id);
        assert_eq!(recovered.status, "running");
        assert_eq!(recovered.finished_at, None);
        assert!(running_ids().contains(&cook_id.to_string()));

        // A late write to the superseded attempt does not speak for the Cook.
        settle(first, CookStatus::Failed, 1);
        assert_eq!(row(cook_id).status, "running");

        settle(second, CookStatus::GreenNoFinalize, 0);
        assert_eq!(row(cook_id).status, row(second).status);
        assert!(row(cook_id).finished_at.is_some());
    });
}

#[test]
fn runs_list_groups_cook_sub_runs_under_the_cook() {
    with_isolated_home(|_| {
        use homeboy::agents::agent_task_lifecycle;
        use homeboy::agents::agent_task_schedule::AgentTaskPlan;

        let cook_id = "agent-task-cook-list";
        let lifecycle =
            agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().expect("lifecycle");
        agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&lifecycle, cook_id)
            .expect("parent");
        let attempt_id = "agent-task-cook-list-attempt-1-abcd1234";
        let plan = AgentTaskPlan::new("list-attempt", Vec::new());
        agent_task_lifecycle::submit_plan(&plan, Some(attempt_id)).expect("attempt");
        agent_task_lifecycle::record_cook_attempt_in_store(&lifecycle, cook_id, 1, attempt_id)
            .expect("index");

        let store = ObservationStore::open_initialized().expect("store");
        let hydration_id = format!("{attempt_id}-lab-hydration-0");
        homeboy::agents::agent_task_lifecycle::record_runner_exec_job_identity(
            &hydration_id,
            "lab",
            "hydration-job",
            "/tmp/workspace",
            &["npm".to_string(), "ci".to_string()],
        )
        .expect("hydration child");

        let bare_id = "11111111-2222-3333-4444-555555555555";
        let mut bare = dead_owned_run(bare_id);
        bare.started_at = "2099-01-02T00:00:00Z".to_string();
        bare.kind = "runner-exec".to_string();
        bare.metadata_json["parent_run_id"] = Value::String(cook_id.to_string());
        store.import_run(&bare).expect("bare child");

        let (output, _) = list_runs(&test_store(), list_args(), "runs.list").expect("list");
        let RunsOutput::List(output) = output else {
            panic!("expected list output");
        };
        let top_level = output
            .runs
            .iter()
            .map(|run| run.id.as_str())
            .collect::<Vec<_>>();
        assert!(
            top_level.contains(&cook_id),
            "cook should be a top-level row: {top_level:?}"
        );
        assert!(
            !top_level.contains(&attempt_id),
            "attempt should be grouped under the cook: {top_level:?}"
        );
        assert!(
            !top_level.iter().any(|id| id.contains("-lab-hydration-")),
            "hydration sub-run should be grouped under the cook: {top_level:?}"
        );
        assert!(
            !top_level.contains(&bare_id),
            "parent-linked sub-run should be grouped under the cook: {top_level:?}"
        );
        let cook = output
            .runs
            .iter()
            .find(|run| run.id == cook_id)
            .expect("cook row");
        let nested = cook
            .sub_runs
            .iter()
            .map(|run| run.id.as_str())
            .collect::<Vec<_>>();
        assert!(nested.contains(&attempt_id), "nested: {nested:?}");
        assert!(
            nested.iter().any(|id| id.contains("-lab-hydration-")),
            "nested: {nested:?}"
        );
        assert!(nested.contains(&bare_id), "nested: {nested:?}");
    });
}

#[test]
fn missing_and_mismatched_run_ids_return_clear_errors() {
    with_isolated_home(|_home| {
        let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
        let store = ObservationStore::open_initialized().expect("store");
        let trace = store
            .start_run(sample_run("trace", "homeboy", "studio", Value::Null))
            .expect("trace");

        let missing = show_run_in_store(&store, "missing-run")
            .err()
            .expect("missing should fail");
        assert_eq!(missing.code.as_str(), "validation.invalid_argument");
        assert!(missing.message.contains("run record not found"));
        assert!(!missing.details.to_string().contains("agent-task status"));

        // #20445: an agent-task id points at `agent-task status` first.
        let cook = show_run_in_store(&store, "agent-task-7b2934b3")
            .err()
            .expect("missing Cook should fail");
        assert!(cook.message.contains("run record not found"));
        assert_eq!(
            cook.details["tried"][0],
            "This is an agent-task run; inspect it with `homeboy agent-task status agent-task-7b2934b3`."
        );

        let mismatch = crate::commands::workload::compare_runs(
            &store,
            "bench",
            &trace.id,
            &trace.id,
            "runs.compare",
        )
        .err()
        .expect("kind mismatch should fail");
        assert_eq!(mismatch.code.as_str(), "validation.invalid_argument");
        assert!(mismatch.message.contains("not `bench`"));
    });
}

/// #20474: the `homeboy://run/<run>/artifact/<id>` URI a failure message
/// prints retrieves the artifact through `get-handle` and `get`, and a URI
/// naming another run resolves nothing.
#[test]
fn artifact_uri_retrieves_through_get_handle_and_get() {
    use clap::Parser;
    with_isolated_home(|home| {
        let store = test_store();
        let run = store
            .start_run(sample_run("lab", "homeboy", "studio", Value::Null))
            .unwrap();
        let source = home.path().join("diagnostic.json");
        std::fs::write(&source, br#"{"code":"dependency_step_failed"}"#).unwrap();
        let artifact = store
            .record_artifact(&run.id, "lab-gate-diagnostic", &source)
            .unwrap();
        let uri = homeboy::core::artifact_ref::artifact_uri(&run.id, &artifact.id);
        let fetch = |argv: &[&str]| {
            let cli = crate::cli_surface::Cli::try_parse_from(argv).expect("parse runs command");
            let crate::cli_surface::Commands::Runs(args) = cli.command else {
                unreachable!()
            };
            super::run(args)
        };

        for (index, command) in ["get-handle", "get"].into_iter().enumerate() {
            let destination = home.path().join(format!("retrieved-{index}.json"));
            let destination_arg = destination.display().to_string();
            let (output, exit_code) = fetch(&[
                "homeboy",
                "runs",
                "artifact",
                command,
                &uri,
                "-o",
                &destination_arg,
            ])
            .unwrap_or_else(|error| panic!("{command} resolves the artifact URI: {error}"));
            assert_eq!(exit_code, 0);
            let RunsOutput::ArtifactGet(output) = output else {
                panic!("artifact get output")
            };
            assert_eq!(output.artifact_id, artifact.id);
            assert_eq!(
                std::fs::read(&destination).unwrap(),
                br#"{"code":"dependency_step_failed"}"#
            );
        }

        let foreign = homeboy::core::artifact_ref::artifact_uri("another-run", &artifact.id);
        let error = fetch(&["homeboy", "runs", "artifact", "get-handle", &foreign])
            .err()
            .expect("a URI naming another run resolves nothing");
        assert!(error.message.contains("artifact handle was not found"));
    });
}
