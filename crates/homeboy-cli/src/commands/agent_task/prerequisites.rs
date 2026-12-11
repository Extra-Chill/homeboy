//! `agent-task cook --after` (#20593): the Cook's supervising process waits
//! for its prerequisites before it compiles a plan, resolves its base, or asks
//! for capacity. `status` reports the wait from the same durable state.

use homeboy::agents::agent_task_lifecycle::{self, AgentTaskLifecycleStore};
use homeboy::agents::agent_task_prerequisites::{
    self as prerequisites, CookPrerequisiteWait, PrerequisiteWaitOutcome, PrerequisiteWaitPolicy,
    PrerequisiteWaitState,
};
use homeboy::core::Error;
use serde_json::{json, Value};

use super::AgentTaskCookArgs;

/// Block until the Cook's `--after` prerequisites are satisfied. A terminal
/// prerequisite failure or an expired `--after-timeout` stops the Cook as
/// blocked with that reason.
pub(super) fn await_cook_prerequisites(cook: &AgentTaskCookArgs) -> homeboy::core::Result<()> {
    if cook.after.is_empty() {
        return Ok(());
    }
    let cook_id = cook.dispatch.run_id.clone().ok_or_else(|| {
        Error::validation_invalid_argument(
            "after",
            "a Cook with --after prerequisites needs a durable Cook id",
            None,
            None,
        )
    })?;
    let store = AgentTaskLifecycleStore::from_environment()?;
    let resolver = prerequisites::DefaultPrerequisiteResolver::new(store.clone());
    let policy = PrerequisiteWaitPolicy::from_environment(cook.after_timeout_seconds);
    let mut announced = false;
    let outcome = prerequisites::wait_for_prerequisites(
        &store,
        &cook_id,
        &cook.after,
        &resolver,
        policy,
        &mut |poll| {
            if !announced {
                announced = true;
                if let Some(wait) = prerequisites::read_cook_prerequisites(&store, &cook_id) {
                    eprintln!("{}", wait_progress(&wait));
                }
            }
            std::thread::sleep(poll);
        },
    )?;
    match outcome {
        PrerequisiteWaitOutcome::Satisfied => Ok(()),
        PrerequisiteWaitOutcome::Blocked(reason) => {
            let message = format!("Cook blocked: {reason}");
            // A supervised Cook's parent settles with the reason; an inline
            // Cook has no handoff and the refusal is a no-op.
            let _ = agent_task_lifecycle::fail_detached_cook_handoff_parent_in_store(
                &store, &cook_id, &message,
            );
            Err(Error::validation_invalid_argument(
                "after",
                message,
                Some(cook_id),
                None,
            ))
        }
    }
}

fn wait_progress(wait: &CookPrerequisiteWait) -> Value {
    json!({
        "schema": "homeboy/agent-task-admission-progress/v1",
        "run_id": wait.cook_id,
        "state": "waiting",
        "phase": "prerequisites",
        "message": wait.describe(),
        "unmet": wait.unmet,
        "status_command": format!("homeboy agent-task status {}", wait.cook_id),
    })
}

/// Project the Cook's prerequisite wait onto its status. While it waits, an
/// in-flight Cook reads `waiting` and names the unmet prerequisites.
pub(super) fn attach_cook_prerequisites(value: &mut Value, wait: Option<CookPrerequisiteWait>) {
    let Some(wait) = wait else {
        return;
    };
    let in_flight = matches!(value["state"].as_str(), Some("queued" | "running") | None);
    match wait.state {
        PrerequisiteWaitState::Waiting if in_flight => {
            value["state"] = json!("waiting");
            value["waiting_for"] = json!("prerequisites");
            value["reason"] = json!(wait.describe());
        }
        PrerequisiteWaitState::Blocked => {
            value["blocked"] = json!(true);
            value["reason"] = json!(wait.describe());
        }
        _ => {}
    }
    value["prerequisites"] = json!(wait);
}

/// The persisted wait for `cook_id` in the current store.
pub(super) fn read_cook_prerequisites(cook_id: &str) -> Option<CookPrerequisiteWait> {
    let store = AgentTaskLifecycleStore::from_environment().ok()?;
    prerequisites::read_cook_prerequisites(&store, cook_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy::agents::agent_task_prerequisites::PrerequisiteCheck;

    fn wait(state: PrerequisiteWaitState, reason: Option<&str>) -> CookPrerequisiteWait {
        CookPrerequisiteWait {
            schema: prerequisites::COOK_PREREQUISITES_SCHEMA.to_string(),
            cook_id: "agent-task-cook".to_string(),
            state,
            prerequisites: vec![PrerequisiteCheck {
                reference: "https://github.com/o/r/pull/1".to_string(),
                kind: "pull_request".to_string(),
                status: "pending".to_string(),
                detail: "pull request is open".to_string(),
            }],
            unmet: vec!["https://github.com/o/r/pull/1".to_string()],
            reason: reason.map(str::to_string),
            since: "2026-12-11T00:00:00Z".to_string(),
            checked_at: "2026-12-11T00:01:00Z".to_string(),
            timeout_seconds: None,
        }
    }

    #[test]
    fn status_reports_a_waiting_cook_and_its_unmet_prerequisites() {
        let mut value = json!({ "state": "running" });
        attach_cook_prerequisites(&mut value, Some(wait(PrerequisiteWaitState::Waiting, None)));
        assert_eq!(value["state"], "waiting");
        assert_eq!(value["waiting_for"], "prerequisites");
        assert_eq!(
            value["reason"],
            "waiting for prerequisites: https://github.com/o/r/pull/1"
        );
        assert_eq!(
            value["prerequisites"]["unmet"],
            json!(["https://github.com/o/r/pull/1"])
        );
    }

    #[test]
    fn status_reports_a_blocked_cook_with_its_reason() {
        let mut value = json!({ "state": "failed" });
        attach_cook_prerequisites(
            &mut value,
            Some(wait(
                PrerequisiteWaitState::Blocked,
                Some("prerequisite https://github.com/o/r/pull/1 failed: pull request closed without merging"),
            )),
        );
        assert_eq!(value["state"], "failed");
        assert_eq!(value["blocked"], true);
        assert_eq!(
            value["reason"],
            "blocked: prerequisite https://github.com/o/r/pull/1 failed: pull request closed without merging"
        );
    }

    #[test]
    fn a_started_cook_keeps_its_own_state() {
        let mut value = json!({ "state": "running" });
        attach_cook_prerequisites(
            &mut value,
            Some(wait(PrerequisiteWaitState::Satisfied, None)),
        );
        assert_eq!(value["state"], "running");
        assert_eq!(value["prerequisites"]["state"], "satisfied");
        assert!(value.get("waiting_for").is_none());
    }

    fn cook_args(argv: &[&str]) -> AgentTaskCookArgs {
        use clap::Parser;
        let mut full = vec!["homeboy", "agent-task", "cook", "--prompt", "x"];
        full.extend_from_slice(argv);
        let cli = crate::cli_surface::Cli::try_parse_from(full).expect("parse");
        let crate::cli_surface::Commands::AgentTask(super::super::AgentTaskArgs {
            command: super::super::AgentTaskCommand::Cook(cook),
        }) = cli.command
        else {
            panic!("cook");
        };
        *cook
    }

    /// A Cook whose prerequisite run cannot succeed stops as blocked, and its
    /// status names why.
    #[test]
    fn a_cook_after_a_failed_run_stops_blocked_and_status_says_why() {
        crate::test_support::with_isolated_home(|_| {
            let cook = cook_args(&[
                "--run-id",
                "agent-task-blocked-cook",
                "--after",
                "agent-task-missing-upstream",
            ]);
            let error = await_cook_prerequisites(&cook).expect_err("blocked");
            assert!(
                error.message.contains(
                    "Cook blocked: prerequisite agent-task-missing-upstream failed: no Homeboy run or Cook named"
                ),
                "{}",
                error.message
            );
            let mut value = json!({ "state": "failed" });
            attach_cook_prerequisites(
                &mut value,
                read_cook_prerequisites("agent-task-blocked-cook"),
            );
            assert_eq!(value["blocked"], true);
            assert_eq!(value["prerequisites"]["state"], "blocked");
        });
    }

    #[test]
    fn a_cook_without_prerequisites_starts_immediately() {
        await_cook_prerequisites(&cook_args(&[])).expect("no wait");
    }

    #[test]
    fn cook_accepts_repeatable_after_refs_and_rejects_unknown_ones() {
        use clap::Parser;
        let cli = crate::cli_surface::Cli::try_parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "x",
            "--after",
            "https://github.com/o/r/pull/1",
            "--after",
            "agent-task-upstream",
            "--after-timeout",
            "3600",
        ])
        .expect("parse");
        let crate::cli_surface::Commands::AgentTask(super::super::AgentTaskArgs {
            command: super::super::AgentTaskCommand::Cook(cook),
        }) = cli.command
        else {
            panic!("cook");
        };
        assert_eq!(
            cook.after
                .iter()
                .map(|after| after.reference())
                .collect::<Vec<_>>(),
            ["https://github.com/o/r/pull/1", "agent-task-upstream"]
        );
        assert_eq!(cook.after_timeout_seconds, Some(3600));
        assert!(crate::cli_surface::Cli::try_parse_from([
            "homeboy",
            "agent-task",
            "cook",
            "--prompt",
            "x",
            "--after",
            "https://github.com/o/r",
        ])
        .is_err());
    }
}
