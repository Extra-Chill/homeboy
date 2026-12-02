//! `agent-task list --active`: in-flight Cooks across repos (#19802). The rows
//! come from [`list_in_flight_cooks`]; this module adds only the `--human`
//! table, carried as the envelope `summary`.

use serde_json::Value;

use super::ListArgs;
use crate::commands::CmdResult;
use homeboy::agents::agent_task_service::{
    list_in_flight_cooks, InFlightCook, InFlightCookListOptions,
};

pub(crate) fn list(args: ListArgs) -> CmdResult<Value> {
    let report = list_in_flight_cooks(InFlightCookListOptions {
        repo: args.repo,
        task_url: args.task_url,
    })?;
    let summary = render_table(&report.cooks);
    let mut value = serde_json::to_value(report).unwrap_or(Value::Null);
    value["summary"] = Value::String(summary);
    Ok((value, 0))
}

fn render_table(cooks: &[InFlightCook]) -> String {
    if cooks.is_empty() {
        return "No in-flight Cooks.".to_string();
    }
    let rows = cooks
        .iter()
        .map(|cook| {
            let phase = match &cook.waiting_for {
                Some(waiting_for) => format!("{} (waiting: {waiting_for})", cook.phase),
                None => cook.phase.clone(),
            };
            [
                cook.cook_id.clone(),
                cook.repo.clone().unwrap_or_else(|| "-".to_string()),
                phase,
                age(cook.age_seconds),
                age(cook.last_update_age_seconds),
                cook.task_url.clone().unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect::<Vec<_>>();
    let header = ["COOK", "REPO", "PHASE", "AGE", "UPDATED", "TASK"];
    let mut widths = header.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        cells
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let mut lines = vec![line(header.to_vec())];
    lines.extend(
        rows.iter()
            .map(|row| line(row.iter().map(String::as_str).collect())),
    );
    lines.push(format!("{} in-flight Cook(s).", cooks.len()));
    lines.join("\n")
}

fn age(seconds: Option<u64>) -> String {
    match seconds {
        None => "-".to_string(),
        Some(s) if s < 60 => format!("{s}s"),
        Some(s) if s < 3600 => format!("{}m", s / 60),
        Some(s) if s < 86_400 => format!("{}h{}m", s / 3600, (s % 3600) / 60),
        Some(s) => format!("{}d{}h", s / 86_400, (s % 86_400) / 3600),
    }
}
