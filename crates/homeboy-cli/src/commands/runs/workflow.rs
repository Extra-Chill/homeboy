//! Controller-local workflow instance readers.
use std::time::{Duration, Instant};

use homeboy::core::daemon::workflow_job::{chain_successor, read_workflow_status};
use homeboy::core::daemon::LocalControllerJobClient;
use homeboy::core::{Error, Result};
use serde_json::{json, Value};

use super::types::{RunsCommand, RunsFieldSelectionOutput, RunsOutput, RunsSelectedField};
use super::{CmdResult, RunsArgs, RunsListArgs};

impl RunsArgs {
    pub(crate) fn workflow_reader_id(&self) -> Option<&str> {
        let id = match &self.command {
            RunsCommand::Show { run_id, .. } => run_id,
            RunsCommand::Watch(args) => &args.run_id,
            _ => return None,
        };
        // A workflow-launched Cook or attempt (`wf-…-cook-i1-n1-a1…`) reads
        // as its durable run record, like `agent-task status` (#17758).
        crate::commands::agent_task::cook_batch::is_workflow_instance(id).then_some(id.as_str())
    }

    pub(crate) fn workflow_show_summary_eligible(&self) -> bool {
        matches!(&self.command, RunsCommand::Show { run_id, json, presentation, field }
            if self.workflow_reader_id().is_some() && !run_id.contains("-cook-i")
                && field.is_empty() && !presentation.json_or_flag(*json))
    }

    pub(crate) fn workflow_discovery(&self) -> bool {
        matches!(&self.command, RunsCommand::List(args) if args.kind.as_deref() == Some("workflow"))
    }
}

pub(crate) fn validate_discovery(args: &RunsListArgs) -> Result<()> {
    if args.runner.is_some()
        || args.component_id.is_some()
        || args.rig.is_some()
        || args.scenario_id.is_some()
        || args.status.is_some()
        || args.running
        || args.since.is_some()
        || args.until.is_some()
        || args.id.is_some()
        || args.command_contains.is_some()
        || args.workspace.is_some()
        || args.correlation.is_some()
        || args.include_mirrors
        || args.include_active_runner_jobs
        || args.limit != super::types::DEFAULT_LIMIT
    {
        return Err(Error::validation_invalid_argument(
            "kind",
            "discovery filters are not supported with --kind workflow",
            args.kind.clone(),
            None,
        ));
    }
    Ok(())
}

pub(crate) fn run(args: RunsArgs) -> CmdResult<RunsOutput> {
    if let RunsCommand::List(list) = &args.command {
        validate_discovery(list)?;
    }
    if matches!(&args.command, RunsCommand::Watch(args) if args.notify) {
        return Err(Error::validation_invalid_argument(
            "notify",
            "--notify is not supported for workflow instances",
            None,
            None,
        ));
    }
    let (view, code) = match args.command {
        RunsCommand::List(_) => (LocalControllerJobClient::connect()?.workflow_list()?, 0),
        RunsCommand::Show { run_id, field, .. } => {
            if run_id.contains("-cook-i") {
                let (view, code) =
                    crate::commands::agent_task::cook_batch::batch_rollup_from_store(
                        &run_id, "show",
                    )?;
                return Ok((RunsOutput::Cook(view), code));
            }
            let mut view = crate::commands::agent_task::cook_batch::batch_status_view(
                &read_workflow_status(&run_id)?,
            );
            let code = exit_code(&view);
            // Step usage lives on the instance's durable run (#18461).
            if let Some(resources) =
                homeboy::core::observation::ObservationStore::open_initialized()
                    .and_then(|store| {
                        homeboy::core::performance_hotspots::run_resources(&store, &run_id)
                    })
                    .ok()
                    .flatten()
                    .and_then(|resources| serde_json::to_value(resources).ok())
            {
                if let Some(object) = view.as_object_mut() {
                    object.insert("resources".to_string(), resources);
                }
            }
            if !field.is_empty() {
                let fields = super::common::select_fields(&view, &field)?
                    .into_iter()
                    .map(|(field, value)| RunsSelectedField { field, value })
                    .collect();
                return Ok((
                    RunsOutput::FieldSelection(RunsFieldSelectionOutput {
                        command: "runs.field",
                        run_id,
                        artifact_id: None,
                        fields,
                    }),
                    code,
                ));
            }
            summarize_inputs(&mut view, &run_id);
            (view, code)
        }
        RunsCommand::Watch(args) => {
            let interval = super::common::parse_duration(&args.interval)?;
            let timeout = (!args.forever)
                .then(|| super::common::parse_duration(&args.timeout))
                .transpose()?;
            watch_instance(&args.run_id, interval, timeout)?
        }
        _ => unreachable!("workflow reader dispatch"),
    };
    Ok((RunsOutput::Cook(view), code))
}

const MAX_INLINE_INPUT_BYTES: usize = 8 * 1024;

fn summarize_inputs(view: &mut Value, instance: &str) {
    let Some(inputs) = view.get_mut("inputs") else {
        return;
    };
    let instance = homeboy_engine_primitives::shell::shell_arg(instance);
    let summarize = |value: &mut Value, field: &str, pointer: &str| {
        let bytes = value.to_string().len();
        if bytes > MAX_INLINE_INPUT_BYTES {
            *value = json!({
                "omitted": true,
                "bytes": bytes,
                "pointer": pointer,
                "command": format!("homeboy runs show {instance} -q '{field}'"),
            });
        }
    };
    if let Some(previous) = inputs.get_mut("previous") {
        summarize(previous, "$.inputs.previous", "/inputs/previous");
    }
    summarize(inputs, "$.inputs", "/inputs");
}

/// Render the controller snapshot without printing step outputs or item payloads.
pub(crate) fn render_show(view: &Value) -> Option<String> {
    use std::fmt::Write as _;

    let instance = view["instance"].as_str()?;
    let status = view["status"].as_str()?;
    let iteration = view["iteration"].as_u64().unwrap_or_default();
    let mut text = format!("{instance}  {status}  iteration {iteration}");
    let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
    for (id, step) in view["steps"].as_object().into_iter().flatten() {
        let status = step["status"].as_str().unwrap_or("unknown");
        let items = step["items"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let elapsed = step_elapsed(step, items, now)
            .map(|ms| format!("{:.1}s", Duration::from_millis(ms).as_secs_f64()))
            .unwrap_or_else(|| "—".to_string());
        let _ = write!(text, "\n  {id}  {status}  {elapsed}");
        if !items.is_empty() {
            let settled = items.iter().filter(|item| item["phase"] == "done");
            let finished = settled.clone().count();
            let failed = settled
                .filter(|item| {
                    item["outcome"].as_str().is_some_and(|outcome| {
                        homeboy::core::workflow::advance::FAILURE_OUTCOMES.contains(&outcome)
                    }) && item["recovery"].is_null()
                })
                .count();
            let _ = write!(
                text,
                "  {finished}/{} items, {} done, {failed} failed",
                items.len(),
                finished - failed
            );
        }
        let active = std::iter::once(step)
            .filter(|_| status == "running")
            .chain(items.iter().filter(|item| item["phase"] == "running"));
        let children = active
            .filter_map(|entry| {
                entry["run_id"]
                    .as_str()
                    .or_else(|| entry["job"]["job_id"].as_str())
            })
            .collect::<Vec<_>>();
        if !children.is_empty() {
            let _ = write!(text, "  children: {}", children.join(", "));
        }
    }
    Some(text)
}

fn step_elapsed(step: &Value, items: &[Value], now: u64) -> Option<u64> {
    if let Some(ms) = step["elapsed_ms"].as_u64() {
        return Some(ms);
    }
    let start = timing_ms(step, "started_at")
        .or_else(|| step["started_at_ms"].as_u64())
        .or_else(|| {
            items
                .iter()
                .filter_map(|item| item["started_at_ms"].as_u64())
                .min()
        })?;
    if step["status"] == "running" {
        return Some(now.saturating_sub(start));
    }
    let end = items
        .iter()
        .filter_map(|item| timing_ms(item, "finished_at"))
        .max()?;
    Some(end.saturating_sub(start))
}

fn timing_ms(entry: &Value, field: &str) -> Option<u64> {
    let time = chrono::DateTime::parse_from_rfc3339(entry[field].as_str()?).ok()?;
    u64::try_from(time.timestamp_millis()).ok()
}

/// Shared by `runs watch` and `workflow run --wait`. A chain shares one
/// deadline. Each poll reads the durable projection, never the daemon.
pub(crate) fn watch_instance(
    instance: &str,
    interval: Duration,
    timeout: Option<Duration>,
) -> Result<(Value, i32)> {
    poll_instance(instance, interval, timeout, read_workflow_status)
}

fn poll_instance(
    instance: &str,
    interval: Duration,
    timeout: Option<Duration>,
    mut poll: impl FnMut(&str) -> Result<Value>,
) -> Result<(Value, i32)> {
    let started = Instant::now();
    let mut last = String::new();
    let mut watched = instance.to_string();
    loop {
        let view = crate::commands::agent_task::cook_batch::batch_status_view(&poll(&watched)?);
        let line = progress_line(&view);
        if line != last {
            eprintln!("{line}");
            last = line;
        }
        let child = if view["workflow_children"].is_array() {
            let mut chain_view = view.clone();
            chain_view["children"] = view["workflow_children"].clone();
            chain_successor(&chain_view)
        } else {
            chain_successor(&view)
        };
        if child.is_none() && is_terminal(&view) {
            let code = exit_code(&view);
            return Ok((view, code));
        }
        if timeout.is_some_and(|timeout| started.elapsed() >= timeout) {
            return Ok((view, crate::commands::utils::watch::TIMEOUT_EXIT_CODE));
        }
        if let Some(child) = child {
            watched = child;
            last.clear();
            continue;
        }
        let delay = timeout
            .map(|timeout| interval.min(timeout.saturating_sub(started.elapsed())))
            .unwrap_or(interval);
        std::thread::sleep(delay);
    }
}

fn progress_line(view: &Value) -> String {
    if view["counts"].is_object() {
        let children = view["children"]
            .as_array()
            .map(|children| {
                children
                    .iter()
                    .map(|child| {
                        let mut label = format!("{}:{}", child["issue_ref"], child["phase"]);
                        if let Some(wait) = child["admission_wait"].as_str() {
                            label.push_str(&format!(" ({wait})"));
                        }
                        label
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        return format!(
            "{} counts={} all-terminal={} {children}",
            view["instance"].as_str().unwrap_or_default(),
            view["counts"],
            view["all_terminal"]
        );
    }
    let steps = view["steps"]
        .as_object()
        .map(|steps| {
            steps
                .iter()
                .map(|(id, step)| {
                    let state = step["status"].as_str().unwrap_or("?");
                    let items = step["items"].as_array().filter(|items| !items.is_empty());
                    match items {
                        Some(items) => format!(
                            "{id}={state}[{}]",
                            items
                                .iter()
                                .map(|item| {
                                    item["outcome"]
                                        .as_str()
                                        .filter(|_| item["phase"] == "done")
                                        .or_else(|| item["run"]["phase"].as_str())
                                        .unwrap_or_else(|| item["phase"].as_str().unwrap_or("?"))
                                        .to_string()
                                })
                                .collect::<Vec<_>>()
                                .join(",")
                        ),
                        None => format!("{id}={state}"),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    format!(
        "{} {} ({} step runs): {steps}",
        view["instance"].as_str().unwrap_or_default(),
        view["status"].as_str().unwrap_or_default(),
        view["step_runs"]
    )
}

fn is_terminal(view: &Value) -> bool {
    if let Some(terminal) = view["all_terminal"].as_bool() {
        return terminal;
    }
    !matches!(view["status"].as_str(), Some("running" | "queued"))
}

/// Exit code of a `recoverable` instance: nothing failed terminally, and each
/// unsuccessful member names the command that recovers it.
pub(crate) const RECOVERABLE_EXIT_CODE: i32 = 3;

pub(crate) fn exit_code(view: &Value) -> i32 {
    match view["status"].as_str() {
        Some("succeeded" | "running" | "queued") => 0,
        Some(homeboy::core::workflow::advance::RECOVERABLE) => RECOVERABLE_EXIT_CODE,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_surface::{Cli, Commands};
    use clap::Parser;
    use serde_json::json;

    #[test]
    fn large_previous_does_not_hide_small_inputs() {
        let mut view = json!({"inputs": {
            "iteration": 2,
            "previous": {"outputs": {"collect": "x".repeat(MAX_INLINE_INPUT_BYTES)}}
        }});
        summarize_inputs(&mut view, "wf-chain");
        assert_eq!(view["inputs"]["iteration"], 2);
        assert_eq!(view["inputs"]["previous"]["pointer"], "/inputs/previous");
        assert_eq!(
            view["inputs"]["previous"]["command"],
            "homeboy runs show wf-chain -q '$.inputs.previous'"
        );
        assert!(view.to_string().len() < MAX_INLINE_INPUT_BYTES);
    }

    #[test]
    fn cook_watch_line_shows_admission_wait() {
        let line = progress_line(&json!({
            "instance": "wf-cook-batch-watch", "counts": {"queued": 1}, "all_terminal": false,
            "children": [{"issue_ref": "repo#1", "phase": "queued", "admission_wait":
                "waiting for homeboy-lab: io pressure 19.05% > 10%, 8m12s"}]
        }));
        assert!(line.ends_with(
            "\"repo#1\":\"queued\" (waiting for homeboy-lab: io pressure 19.05% > 10%, 8m12s)"
        ));
    }

    #[test]
    fn three_child_batch_watch_reaches_all_terminal() {
        let mut polls = 0;
        let (view, code) = poll_instance("wf-cook-batch-watch", Duration::ZERO, None, |_| {
            polls += 1;
            let done = polls == 2;
            let snapshot = json!({
                "instance": "wf-cook-batch-watch", "workflow": "cook-batch",
                "status": if done { "succeeded" } else { "running" },
                "steps": {"cook": {"items": (0..3).map(|index| json!({
                    "index": index, "item": {"issue_ref": format!("repo#{index}")},
                    "phase": if done || index < 2 { "done" } else { "pending" },
                    "outcome": if done || index < 2 { Some("succeeded") } else { None }
                })).collect::<Vec<_>>()}}
            });
            let enriched = crate::commands::agent_task::cook_batch::batch_status_view(&snapshot);
            assert_eq!(
                enriched["counts"]["pending_admission"],
                if done { 0 } else { 1 }
            );
            // The items carry no Cook run, so their workflow `succeeded`
            // stays unconfirmed (#19703); a settled batch still ends the watch.
            assert_eq!(enriched["counts"]["succeeded"], 0);
            assert_eq!(enriched["counts"]["unknown"], if done { 3 } else { 2 });
            Ok(snapshot)
        })
        .unwrap();
        assert_eq!(polls, 2);
        assert_eq!(code, 0);
        assert_eq!(view["all_terminal"], true);
        assert_eq!(view["counts"]["unknown"], 3);
    }

    #[test]
    fn workflow_discovery_rejects_filters() {
        for flags in [
            vec!["--status", "running"],
            vec!["--since", "1h"],
            vec!["--workspace", "x"],
            vec!["--limit", "1"],
            vec!["--runner", "lab"],
            vec!["--include-mirrors"],
        ] {
            let mut argv = vec!["homeboy", "runs", "list", "--kind", "workflow"];
            argv.extend(flags);
            let Commands::Runs(args) = Cli::try_parse_from(argv).unwrap().command else {
                unreachable!()
            };
            let RunsCommand::List(list) = args.command else {
                unreachable!()
            };
            assert!(validate_discovery(&list).is_err());
        }
        let Commands::Runs(args) =
            Cli::try_parse_from(["homeboy", "runs", "list", "--kind", "workflow"])
                .unwrap()
                .command
        else {
            unreachable!()
        };
        let RunsCommand::List(list) = args.command else {
            unreachable!()
        };
        validate_discovery(&list).unwrap();
    }

    #[test]
    fn notify_is_rejected_before_connecting() {
        let Commands::Runs(args) =
            Cli::try_parse_from(["homeboy", "runs", "watch", "wf-x", "--notify"])
                .unwrap()
                .command
        else {
            unreachable!()
        };
        let error = run(args).err().expect("notify must fail validation");
        assert!(error.message.contains("--notify"));
    }

    #[test]
    fn terminal_views_and_exit_codes_are_preserved() {
        for (status, code) in [
            ("succeeded", 0),
            ("failed", 1),
            ("recoverable", RECOVERABLE_EXIT_CODE),
            ("cancelled", 1),
            ("budget_exhausted", 1),
        ] {
            let view = json!({"instance": "wf-x", "status": status});
            let result = poll_instance("wf-x", Duration::ZERO, None, |_| Ok(view.clone())).unwrap();
            assert_eq!(result, (view, code));
        }
        assert_eq!(exit_code(&json!({"status":"running"})), 0);
        assert_eq!(exit_code(&json!({"status":"queued"})), 0);
    }

    #[test]
    fn poll_follows_chain_and_timeout_returns_last_view() {
        let result = poll_instance("wf-parent", Duration::ZERO, None, |id| {
            Ok(if id == "wf-parent" {
                json!({"instance":id,"status":"succeeded","children":["wf-child"]})
            } else {
                json!({"instance":id,"status":"failed"})
            })
        })
        .unwrap();
        assert_eq!(result.0["instance"], "wf-child");
        assert_eq!(result.1, 1);
        let view = json!({"instance":"wf-x", "status":"running"});
        let result = poll_instance("wf-x", Duration::ZERO, Some(Duration::ZERO), |_| {
            Ok(view.clone())
        })
        .unwrap();
        assert_eq!(result.0, view);
        assert_eq!(result.1, crate::commands::utils::watch::TIMEOUT_EXIT_CODE);
    }
}
