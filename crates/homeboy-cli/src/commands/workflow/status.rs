//! `homeboy workflow status <instance>`: a compact view of one instance.
//!
//! This reads the same daemon snapshot and cook-batch rollup `homeboy runs
//! show <instance>` reads; it only selects the fields an operator needs to
//! find each child Cook: the instance state, every Cook id with its state and
//! phase, its candidate or pull request, and the next action.

use homeboy::core::daemon::LocalControllerJobClient;
use serde_json::{json, Value};

use super::super::runs::workflow::exit_code;
use super::CmdResult;
use crate::commands::agent_task::cook_batch::batch_status_view;

pub const WORKFLOW_STATUS_SCHEMA: &str = "homeboy/workflow-status/v1";

pub(super) fn run(instance: &str) -> CmdResult<Value> {
    let client = LocalControllerJobClient::connect()?;
    let view = status_view(&batch_status_view(&client.workflow(instance)?));
    let code = exit_code(&view);
    Ok((view, code))
}

/// Project an enriched `runs show` snapshot onto its Cooks.
pub(crate) fn status_view(view: &Value) -> Value {
    let instance = view["instance"].as_str().unwrap_or_default();
    let status = view["status"].as_str().unwrap_or("unknown");
    let cooks = match view["children"]
        .as_array()
        .filter(|_| view["counts"].is_object())
    {
        // A cook-batch: its rollup already resolved each child's run.
        Some(children) => children.iter().map(batch_cook).collect::<Vec<_>>(),
        None => step_cooks(view),
    };
    let next_action = if matches!(status, "running" | "queued") {
        Value::String(format!("homeboy runs watch {instance}"))
    } else {
        cooks
            .iter()
            .find_map(|cook| cook["next_action"].as_str())
            .map(|action| json!(action))
            .unwrap_or(Value::Null)
    };
    json!({
        "schema": WORKFLOW_STATUS_SCHEMA,
        "instance": instance,
        "workflow": view["workflow"],
        "status": status,
        "reason": view["reason"],
        "counts": view["counts"],
        "cooks": cooks,
        "next_action": next_action,
        "show_command": format!("homeboy runs show {instance}"),
        "cancel_command": format!("homeboy workflow cancel {instance}"),
    })
}

fn batch_cook(child: &Value) -> Value {
    json!({
        "cook_id": child["child_id"],
        "run_id": child["run_id"],
        "task_url": child["task_url"],
        "state": child["state"],
        "phase": child["phase"],
        "candidate": child["candidate"],
        "pr_url": child["pr_url"],
        "reason": child["reason"],
        "next_action": child["next_action"],
    })
}

/// Cooks a general workflow launched: every step or fan-out item with a run id.
fn step_cooks(view: &Value) -> Vec<Value> {
    let Some(steps) = view["steps"].as_object() else {
        return Vec::new();
    };
    let entry = |step: &str, record: &Value| {
        let run_id = record["run_id"].as_str()?;
        let state = record["outcome"]
            .as_str()
            .filter(|_| record["phase"] == "done")
            .or_else(|| record["run"]["state"].as_str())
            .or_else(|| record["phase"].as_str());
        Some(json!({
            "cook_id": run_id,
            "run_id": run_id,
            "step": step,
            "state": state,
            "phase": record["run"]["phase"].as_str().or_else(|| record["phase"].as_str()),
            "candidate": Value::Null,
            "pr_url": Value::Null,
            "next_action": format!("homeboy agent-task status {run_id}"),
        }))
    };
    steps
        .iter()
        .flat_map(|(id, step)| {
            let items = step["items"].as_array().cloned().unwrap_or_default();
            entry(id, step)
                .into_iter()
                .chain(
                    items
                        .iter()
                        .filter_map(|item| entry(id, item))
                        .collect::<Vec<_>>(),
                )
                .collect::<Vec<_>>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy::core::workflow::advance::{
        advance, Event, FinishedStatus, InstanceState, StepResult,
    };
    use homeboy::core::workflow::{WorkflowDefinition, WORKFLOW_SCHEMA};
    use std::collections::BTreeMap;

    /// #19525: a fanout's status names every child Cook id with its state,
    /// phase and next action, from the same rollup `runs show` reads.
    #[test]
    fn workflow_status_lists_fanout_child_cook_ids() {
        crate::test_support::with_isolated_home(|_| {
            let instance = "wf-cook-batch-status";
            let definition = WorkflowDefinition::from_value(json!({
                "schema": WORKFLOW_SCHEMA,
                "id": "cook-batch",
                "steps": [
                    {"id": "prepare", "homeboy": ["agent-task", "batch-prepare"]},
                    {"id": "cook", "needs": ["prepare"],
                     "foreach": "{{steps.prepare.output/children}}", "max_parallel": 2,
                     "cook": {"repo": "scratch", "task-url": "{{item.issue_url}}"}}
                ]
            }))
            .unwrap();
            let initial = InstanceState::new(&definition, instance, BTreeMap::new());
            let (state, _) = advance(&definition, &initial, &Event::Start, 0);
            let key = state.steps["prepare"].key.clone().unwrap();
            let urls = [
                "https://github.com/o/r/issues/1",
                "https://github.com/o/r/issues/2",
            ];
            let (state, _) = advance(
                &definition,
                &state,
                &Event::StepFinished(StepResult {
                    key,
                    error: None,
                    status: FinishedStatus::Succeeded,
                    outcome: None,
                    output: Some(json!({
                        "children": urls.iter().map(|url| json!({"issue_url": url})).collect::<Vec<_>>()
                    })),
                    run_id: None,
                    usage: None,
                }),
                1,
            );
            let mut snapshot = homeboy::core::daemon::workflow_job::projection(&state, None);
            snapshot["workflow"] = json!("cook-batch");

            let status = status_view(&batch_status_view(&snapshot));
            assert_eq!(status["schema"], WORKFLOW_STATUS_SCHEMA);
            assert_eq!(status["instance"], instance);
            assert_eq!(status["status"], "running");
            assert_eq!(
                status["next_action"],
                format!("homeboy runs watch {instance}")
            );
            let cooks = status["cooks"].as_array().unwrap();
            assert_eq!(cooks.len(), 2);
            for (index, (cook, url)) in cooks.iter().zip(urls).enumerate() {
                assert_eq!(cook["cook_id"], format!("{instance}-cook-i1-n{index}-a1"));
                assert_eq!(cook["task_url"], url);
                assert_eq!(cook["state"], "pending_admission");
                assert_eq!(cook["phase"], "pending_admission");
                assert!(cook["next_action"].is_string(), "{cook}");
                assert!(cook.get("candidate").is_some() && cook.get("pr_url").is_some());
            }
        });
    }

    #[test]
    fn workflow_help_names_the_status_command() {
        use clap::CommandFactory;
        let mut root = crate::cli_surface::Cli::command();
        let workflow = root.find_subcommand_mut("workflow").unwrap();
        assert!(workflow.find_subcommand("status").is_some());
        let help = workflow.render_help().to_string();
        assert!(
            help.contains("homeboy workflow status <instance>"),
            "{help}"
        );
    }

    #[test]
    fn workflow_status_lists_cook_steps_of_a_general_workflow() {
        let status = status_view(&json!({
            "instance": "wf-x", "workflow": "x", "status": "failed",
            "steps": {
                "triage": {"phase": "done", "outcome": "succeeded"},
                "fix": {"phase": "done", "outcome": "failed", "run_id": "wf-x-fix-cook-1"}
            }
        }));
        let cooks = status["cooks"].as_array().unwrap();
        assert_eq!(cooks.len(), 1);
        assert_eq!(cooks[0]["cook_id"], "wf-x-fix-cook-1");
        assert_eq!(cooks[0]["state"], "failed");
        assert_eq!(
            status["next_action"],
            "homeboy agent-task status wf-x-fix-cook-1"
        );
    }
}
