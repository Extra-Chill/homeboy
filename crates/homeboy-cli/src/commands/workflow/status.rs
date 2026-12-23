//! `homeboy workflow status <instance>`: a compact view of one instance.
//!
//! This reads the same durable snapshot and cook-batch rollup `homeboy runs
//! show <instance>` reads; it only selects the fields an operator needs to
//! find each child Cook: the instance state, every Cook id with its state and
//! phase, its candidate or pull request, and the next action.

use homeboy::core::daemon::workflow_job::read_workflow_status;
use serde_json::{json, Value};

use super::super::runs::workflow::exit_code;
use super::CmdResult;
use crate::commands::agent_task::cook_batch::{batch_status_view, child_run};

pub const WORKFLOW_STATUS_SCHEMA: &str = "homeboy/workflow-status/v1";

pub(super) fn run(instance: &str) -> CmdResult<Value> {
    let view = status_view(&batch_status_view(&read_workflow_status(instance)?));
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
    let mut result = json!({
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
    });
    if let Some(command) = view.get("ship_command") {
        result["ship_command"] = command.clone();
    }
    result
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
        // Workflow steps expose status; foreach items still expose their phase.
        let status = record["status"]
            .as_str()
            .or_else(|| record["phase"].as_str());
        let state = record["outcome"]
            .as_str()
            .filter(|_| !matches!(status, Some("running" | "pending")))
            .or_else(|| record["run"]["state"].as_str())
            .or(status);
        let mut cook = json!({
            "cook_id": run_id,
            "run_id": run_id,
            "step": step,
            "state": state,
            "phase": record["run"]["phase"].as_str().or(status),
            "candidate": Value::Null,
            "pr_url": Value::Null,
            "next_action": format!("homeboy agent-task status {run_id}"),
        });
        // The Cook, when it has a run, speaks for its own state and pull
        // request, exactly as for a cook-batch child (#19703).
        for (key, value) in child_run(run_id).unwrap_or_default() {
            match key {
                "run_id" | "state" | "candidate" | "pr_url" | "reason" | "next_action" => {
                    cook[key] = value;
                }
                "execution_phase" => cook["phase"] = value,
                _ => {}
            }
        }
        Some(cook)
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
                    blocker_code: None,
                    recovery: None,
                    outcome: None,
                    output: Some(json!({
                        "children": urls.iter().map(|url| json!({"issue_url": url})).collect::<Vec<_>>()
                    })),
                    run_id: None,
                    failure_fingerprint: None,
                    usage: None,
                    started_at_ms: None,
                    finished_at_ms: None,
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

    /// #19703: an item the workflow settled `succeeded` reports its Cook's
    /// own state, and never `succeeded` when its Cook cannot be read.
    #[test]
    fn workflow_status_reads_each_items_state_from_its_cook() {
        crate::test_support::with_isolated_home(|_| {
            let instance = "wf-cook-batch-derived";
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
            let (mut state, _) = advance(&definition, &initial, &Event::Start, 0);
            let finish = |state: &InstanceState,
                          key: String,
                          output: Option<Value>,
                          run_id: Option<String>,
                          at: u64| {
                advance(
                    &definition,
                    state,
                    &Event::StepFinished(StepResult {
                        key,
                        error: None,
                        status: FinishedStatus::Succeeded,
                        blocker_code: None,
                        recovery: None,
                        outcome: run_id.as_ref().map(|_| "succeeded".to_string()),
                        output,
                        run_id,
                        failure_fingerprint: None,
                        usage: None,
                        started_at_ms: None,
                        finished_at_ms: None,
                    }),
                    at,
                )
                .0
            };
            let prepare = state.steps["prepare"].key.clone().unwrap();
            state = finish(
                &state,
                prepare,
                Some(json!({"children": [
                    {"issue_url": "https://github.com/o/r/issues/1"},
                    {"issue_url": "https://github.com/o/r/issues/2"}
                ]})),
                None,
                1,
            );
            let items = state.steps["cook"].items.clone();
            for (index, item) in items.iter().enumerate() {
                state = finish(
                    &state,
                    item.key.clone().unwrap(),
                    None,
                    item.run_id.clone(),
                    2 + index as u64,
                );
            }
            // Only the first child's Cook wrote a run, and it has not published.
            let recorded = items[0].run_id.clone().unwrap();
            let unreadable = items[1].run_id.clone().unwrap();
            let plan =
                homeboy::agents::agent_task_schedule::AgentTaskPlan::new("child-0", Vec::new());
            homeboy::agents::agent_task_lifecycle::submit_plan(&plan, Some(&recorded))
                .expect("persist the first child's Cook run");
            let mut snapshot = homeboy::core::daemon::workflow_job::projection(&state, None);
            snapshot["workflow"] = json!("cook-batch");

            let status = status_view(&batch_status_view(&snapshot));
            let cooks = status["cooks"].as_array().unwrap();
            assert_eq!(cooks.len(), 2, "{status}");
            for cook in cooks {
                assert_ne!(cook["state"], "succeeded", "{cook}");
                assert!(cook.get("pr_url").is_some(), "{cook}");
            }
            assert_eq!(cooks[0]["run_id"], recorded);
            assert_eq!(cooks[0]["state"], "queued", "{}", cooks[0]);
            assert_eq!(cooks[1]["state"], "unknown", "{}", cooks[1]);
            assert_eq!(
                cooks[1]["next_action"],
                format!("homeboy agent-task status {unreadable}")
            );
            assert_eq!(status["counts"]["succeeded"], 0);
            assert_eq!(status["counts"]["unknown"], 1);
            assert!(status.get("ship_command").is_none());

            homeboy::agents::agent_task_lifecycle::submit_plan(&plan, Some(&unreadable))
                .expect("persist the second child's Cook run");
            for (index, run) in [recorded, unreadable].into_iter().enumerate() {
                homeboy::agents::agent_task_lifecycle::rewrite_record_for_test(&run, |record| {
                    homeboy_agents::agent_task_service::set_cook_delivery_artifact_for_test(
                        record.cook_delivery_for_test(),
                        "/finalization",
                        json!({"status": "draft_published", "pr_url": format!("https://github.com/o/r/pull/{}", index + 1)}),
                    );
                }).expect("record PR publication");
            }
            let published = status_view(&batch_status_view(&snapshot));
            assert_eq!(
                published["ship_command"],
                format!("homeboy agent-task ship --batch {instance}")
            );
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
                "triage": {"status": "succeeded", "outcome": "succeeded"},
                "fix": {"status": "failed", "outcome": "failed", "run_id": "wf-x-fix-cook-1"}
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
