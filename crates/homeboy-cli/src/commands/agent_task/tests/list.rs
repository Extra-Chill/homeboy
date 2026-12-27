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
fn list_active_folds_attempts_into_one_row_per_cook_across_repos() {
    with_isolated_home(|_| {
        let alpha_url = "https://github.com/example/alpha/issues/1";
        let beta_url = "https://github.com/example/beta/issues/2";
        persist_run("cook-alpha", "alpha", alpha_url, 30, json!({}));
        let now = chrono::Utc::now().to_rfc3339();
        persist_run("cook-alpha-attempt-1", "alpha", alpha_url, 20, json!({}));
        agent_task_lifecycle::rewrite_record_for_test("cook-alpha-attempt-1", |record| {
            record.set_cook_id_for_test("cook-alpha");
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
        assert_eq!(cooks[1]["phase"], "gating");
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
