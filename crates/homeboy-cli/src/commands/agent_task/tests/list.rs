//! `agent-task list --active`: one row per in-flight Cook across repos, with
//! attempts folded into their Cook (#19802).

use super::support::*;
use crate::cli_surface::{Cli, Commands};
use clap::Parser;

fn persist_run(run_id: &str, repo: &str, task_url: &str, minutes_ago: i64, metadata: Value) {
    let mut plan = test_plan();
    plan.group_key = Some(repo.to_string());
    plan.tasks[0].workspace.task_url = Some(task_url.to_string());
    agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("persist run");
    let at = (chrono::Utc::now() - chrono::Duration::minutes(minutes_ago)).to_rfc3339();
    agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
        record.submitted_at = at.clone();
        record.updated_at = Some(at.clone());
        record.set_state_for_test(RunExecutionState::Running);
        record.lifecycle.execution.state = RunExecutionState::Running.into();
        for (key, value) in metadata.as_object().into_iter().flatten() {
            record.metadata_for_test()[key] = value.clone();
        }
    })
    .expect("seed run");
}

fn list(args: &[&str]) -> crate::commands::CmdResult<Value> {
    let cli = Cli::try_parse_from(
        ["homeboy", "agent-task"]
            .into_iter()
            .chain(args.iter().copied()),
    )
    .expect("command parses");
    let Commands::AgentTask(args) = cli.command else {
        panic!("expected agent-task");
    };
    crate::commands::agent_task::run(args)
}

#[test]
fn verified_blocked_cook_has_a_human_line_in_list_and_status() {
    use crate::commands::agent_task_summary::{render_agent_task_summary, AgentTaskSummaryKind};

    with_isolated_home(|_| {
        let cook_id = "cook-blocked";
        let run_id = "cook-blocked-attempt-1";
        let url = "https://github.com/example/repo/issues/1";
        persist_run(cook_id, "repo", url, 0, json!({}));
        persist_run(run_id, "repo", url, 1, json!({}));
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        agent_task_lifecycle::record_cook_attempt_in_store(&store, cook_id, 1, run_id).unwrap();
        agent_task_lifecycle::record_cook_terminal_result_with_reason_in_store(
            &store,
            run_id,
            homeboy::core::cook_status::CookStatus::NoCandidate,
            1,
            None,
        )
        .unwrap();
        agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
            record.set_cook_delivery_for_test(json!({
                "outcome": {
                    "status": "no_candidate",
                    "exit_code": 1,
                    "agent_blocked_next_action": "Check upstream.\nThen retry the import."
                }
            }));
        })
        .unwrap();

        // The latest attempt is outside the physical list page.
        let (listing, _) = list(&["list", "--limit", "1", "--human"]).unwrap();
        let (status, _) = list(&["status", cook_id, "--human"]).unwrap();
        assert_eq!(status["terminal_outcome"]["kind"], "agent_declined");
        for (kind, payload) in [
            (AgentTaskSummaryKind::List, listing),
            (AgentTaskSummaryKind::StatusLine, status),
        ] {
            let line = render_agent_task_summary(kind, &payload).unwrap();
            assert!(line.starts_with("cook-blocked blocked by agent "), "{line}");
            assert!(
                line.contains("; next action: Check upstream. Then retry the import."),
                "{line}"
            );
            assert!(!line.contains("partial_failure failed"), "{line}");
        }
    });
}

#[test]
fn list_state_and_phase_match_status_for_the_current_attempt() {
    use agent_task_lifecycle::{RunOwnerRole, StoredRunOwner, UnmaterializedAdmissionState};

    with_isolated_home(|_| {
        let cook = "cook-parity";
        let first = "cook-parity-attempt-1";
        let second = "cook-parity-attempt-2";
        let url = "https://github.com/example/repo/issues/1";
        persist_run(cook, "repo", url, 0, json!({}));
        persist_run(first, "repo", url, 2, json!({}));
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        store.record_cook_attempt(cook, 1, first).unwrap();
        let decision = homeboy_lab_contract::ExecutionPlacementDecision::controller_local(
            "fixture",
            "v1",
            homeboy_lab_contract::ExecutionPlacementIdentity {
                repository: "repo".into(),
                workspace: "fixture".into(),
                task: url.into(),
                candidate: None,
                base: None,
            },
            homeboy_lab_contract::Placement::Local,
        );
        assert!(store
            .adopt_execution_placement(
                first,
                &decision,
                agent_task_lifecycle::ExecutionPlacementSource::Route,
            )
            .unwrap());
        let launch = |state| {
            store
                .rewrite_record_for_test(cook, |record| {
                    record.set_state_for_test(state);
                    record.set_unmaterialized_admission_for_test(
                        UnmaterializedAdmissionState::Queued,
                        "queued at launch",
                        json!({}),
                    );
                })
                .unwrap();
        };
        let update_attempt = |run, state, phase| {
            store
                .rewrite_record_for_test(run, |record| {
                    record.set_state_for_test(state);
                    record.cook_progress_for_test().phase = String::from(phase);
                    record.set_run_owner_for_test(StoredRunOwner::for_test(
                        RunOwnerRole::Runner,
                        std::process::id(),
                        None,
                    ));
                })
                .unwrap();
        };
        let compare = |attempt, state, phase, active| {
            let (status, _) = list(&["status", cook]).unwrap();
            assert_eq!(status["run"], attempt);
            assert_eq!(status["state"], state);
            assert_eq!(status["phase"], phase);
            let (listing, _) = list(&["list", "--limit", "1"]).unwrap();
            let row = &listing["entities"][0];
            assert_eq!(row["cook_id"], cook);
            assert!(
                row["attempts"].is_null(),
                "only the launch record is on the page"
            );
            for field in ["state", "phase", "placement"] {
                assert_eq!(row[field], status[field], "{attempt}: {field}");
            }
            assert!(
                row["waiting_for"].is_null(),
                "the Cook has started an attempt"
            );
            let (listing, _) = list(&["list", "--active"]).unwrap();
            assert_eq!(listing["count"], if active { 1 } else { 0 }, "{listing}");
        };

        launch(RunExecutionState::Queued);
        update_attempt(first, RunExecutionState::Running, "provider_execution");
        assert_eq!(
            list(&["status", cook]).unwrap().0["placement"]["decided"],
            "local"
        );
        compare(first, "running", "provider_execution", true);

        launch(RunExecutionState::Succeeded);
        store
            .rewrite_record_for_test(first, |record| {
                record.set_state_for_test(RunExecutionState::CandidateRecoverable);
                homeboy_agents::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotion/status",
                    json!("verification_pending"),
                );
                record.set_run_owner_for_test(StoredRunOwner::for_test(
                    RunOwnerRole::Promotion,
                    std::process::id(),
                    None,
                ));
                record.set_promotion_progress_for_test(Some(
                    serde_json::from_value(json!({
                        "active": true, "phase": "gate", "gate": "cargo test",
                        "updated_at": chrono::Utc::now().to_rfc3339(),
                    }))
                    .unwrap(),
                ));
            })
            .unwrap();
        compare(first, "running", "verifying", true);

        // A launch row still indexed as active cannot keep a published attempt active.
        launch(RunExecutionState::Running);
        store
            .rewrite_record_for_test(first, |record| {
                record.set_state_for_test(RunExecutionState::Succeeded);
                record.set_promotion_progress_for_test(None);
                record.cook_progress_for_test().phase = "published".into();
                homeboy_agents::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/finalization",
                    json!({
                        "status": "review_ready", "pr_url": "https://github.com/example/repo/pull/2"
                    }),
                );
            })
            .unwrap();
        compare(first, "succeeded", "published", false);

        persist_run(second, "repo", url, 1, json!({}));
        store.record_cook_attempt(cook, 2, second).unwrap();
        launch(RunExecutionState::Succeeded);
        update_attempt(second, RunExecutionState::Running, "provider_execution");
        compare(second, "running", "provider_execution", true);
    });
}

#[test]
fn list_active_folds_attempts_into_one_row_per_cook_across_repos() {
    with_isolated_home(|_| {
        let alpha_url = "https://github.com/example/alpha/issues/1";
        let beta_url = "https://github.com/example/beta/issues/2";
        persist_run("cook-alpha", "alpha", alpha_url, 30, json!({}));
        let now = chrono::Utc::now().to_rfc3339();
        persist_run("cook-alpha-attempt-1", "alpha", alpha_url, 20, json!({}));
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        store
            .record_cook_attempt("cook-alpha", 1, "cook-alpha-attempt-1")
            .unwrap();
        agent_task_lifecycle::rewrite_record_for_test("cook-alpha-attempt-1", |record| {
            record.set_run_owner_for_test(agent_task_lifecycle::StoredRunOwner::for_test(
                agent_task_lifecycle::RunOwnerRole::Runner,
                std::process::id(),
                None,
            ));
            record.set_promotion_progress_for_test(Some(
                serde_json::from_value(json!({
                    "active": true, "phase": "gate", "gate": "cargo test",
                    "phase_started_at": now, "updated_at": now,
                }))
                .unwrap(),
            ));
        })
        .unwrap();
        persist_run("cook-beta", "beta", beta_url, 10, json!({}));
        agent_task_lifecycle::rewrite_record_for_test("cook-beta", |record| {
            let progress = record.cook_progress_for_test();
            progress.phase = "workspace_base_capture".into();
            progress.phase_started_at = Some(now.clone());
        })
        .unwrap();

        let (value, code) = list(&["list", "--active"]).expect("list succeeds");
        assert_eq!(code, 0);
        assert_eq!(value["count"], 2, "{value}");
        let cooks = value["entities"].as_array().unwrap();
        assert_eq!(cooks[0]["cook_id"], "cook-beta");
        assert_eq!(cooks[0]["repo"], "beta");
        assert_eq!(cooks[0]["task_url"], beta_url);
        assert_eq!(cooks[0]["phase"], "workspace_base_capture");
        assert_eq!(cooks[0]["waiting_for"], "workspace_base_capture");
        assert_eq!(cooks[1]["cook_id"], "cook-alpha");
        assert_eq!(cooks[1]["repo"], "alpha");
        assert_eq!(cooks[1]["phase"], "gate");
        assert_eq!(cooks[1]["attempts"], json!(["cook-alpha-attempt-1"]));
        let alpha_age = cooks[1]["age_seconds"].as_u64().unwrap();
        assert!((30 * 60..31 * 60).contains(&alpha_age), "{alpha_age}");
        assert!(cooks[1]["last_update_age_seconds"].as_u64().unwrap() < alpha_age);
        let (scoped, _) = list(&["list", "--active", "--repo", "alpha"]).unwrap();
        assert_eq!(scoped["count"], 1);
        assert_eq!(scoped["entities"][0]["cook_id"], "cook-alpha");
        let (scoped, _) = list(&["list", "--active", "--task-url", beta_url]).unwrap();
        assert_eq!(scoped["count"], 1);
        assert_eq!(scoped["entities"][0]["cook_id"], "cook-beta");

        let error = list(&["history"]).expect_err("history needs a task URL");
        assert!(
            error.message.contains("agent-task list --active"),
            "{}",
            error.message
        );
    });
}
