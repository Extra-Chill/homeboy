//! `agent-task list`: recent agent-task runs, newest first (#18059).
//!
//! This is a domain-scoped spelling of `runs list --kind agent-task`; it
//! reuses that command's validation and discovery owner rather than querying
//! the lifecycle store itself.

use serde_json::Value;

use super::ListArgs;
use crate::commands::runs::RunsListArgs;
use crate::commands::CmdResult;

pub(crate) fn list(args: ListArgs) -> CmdResult<Value> {
    let runs_args = RunsListArgs {
        kind: Some("agent-task".to_string()),
        task_url: args.task_url,
        status: args.status,
        limit: args.limit,
        ..Default::default()
    };
    crate::commands::runs::cook::validate_discovery(&runs_args)?;
    crate::commands::runs::cook::discover(runs_args)
}

/// One line per run: id, state, component, task URL, and submission time.
pub(crate) fn render_summary(payload: &Value) -> Option<String> {
    let runs = payload.get("runs")?.as_array()?;
    let field = |run: &Value, key: &str| {
        run.get(key)
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string()
    };
    let mut lines = vec![format!("Agent task runs: {}", runs.len())];
    lines.extend(runs.iter().map(|run| {
        format!(
            "{}  {}  {}  {}  {}",
            field(run, "run_id"),
            field(run, "state"),
            field(run, "component"),
            field(run, "task_url"),
            field(run, "submitted_at"),
        )
    }));
    if let Some(cursor) = payload.get("next_cursor").and_then(Value::as_str) {
        lines.push(format!(
            "More: homeboy runs list --kind agent-task --cursor {cursor} (repeat the same filters)"
        ));
    }
    let mut output = lines.join("\n");
    output.push('\n');
    Some(output)
}
