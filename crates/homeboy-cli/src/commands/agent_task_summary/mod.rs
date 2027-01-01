mod cook_lines;
pub(crate) use cook_lines::{admission_wait_line, status_wait_reason};

use serde_json::Value;

use super::agent_task::candidate::{classify_candidates, CandidateState};
use super::agent_task::{AgentTaskArgs, AgentTaskCommand};
use super::summary_json::{array_len, string_value, u64_value, usize_value, value_at};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentTaskSummaryKind {
    Cook,
    Recover,
    Status,
    StatusLine,
    List,
    Diagnose,
    Logs,
    Review,
    Providers,
    Capacity,
    Steer,
}

pub(crate) fn agent_task_summary_kind(args: &AgentTaskArgs) -> Option<AgentTaskSummaryKind> {
    match &args.command {
        AgentTaskCommand::Cook(_) => Some(AgentTaskSummaryKind::Cook),
        AgentTaskCommand::Steer(_) => Some(AgentTaskSummaryKind::Steer),
        AgentTaskCommand::Recover(_) => Some(AgentTaskSummaryKind::Recover),
        AgentTaskCommand::Status(args) if args.json || args.summary => None,
        AgentTaskCommand::Status(args) if args.full || args.watch => {
            Some(AgentTaskSummaryKind::Status)
        }
        AgentTaskCommand::Status(_) => Some(AgentTaskSummaryKind::StatusLine),
        AgentTaskCommand::List(args) if !args.json => Some(AgentTaskSummaryKind::List),
        AgentTaskCommand::Diagnose(_) => Some(AgentTaskSummaryKind::Diagnose),
        AgentTaskCommand::Review(_) => Some(AgentTaskSummaryKind::Review),
        AgentTaskCommand::Providers(_) => Some(AgentTaskSummaryKind::Providers),
        AgentTaskCommand::Capacity(_) => Some(AgentTaskSummaryKind::Capacity),
        _ => None,
    }
}

pub(crate) fn render_agent_task_summary(
    kind: AgentTaskSummaryKind,
    payload: &Value,
) -> Option<String> {
    let summary = match kind {
        AgentTaskSummaryKind::Cook => render_cook_summary(payload),
        AgentTaskSummaryKind::Recover => Some(render_recover_summary(payload)),
        AgentTaskSummaryKind::Status => render_status_summary(payload),
        AgentTaskSummaryKind::StatusLine => {
            cook_lines::status(payload).or_else(|| render_batch_status_summary(payload))
        }
        AgentTaskSummaryKind::List => cook_lines::list(payload),
        AgentTaskSummaryKind::Diagnose => render_diagnosis(payload),
        AgentTaskSummaryKind::Logs => render_logs_summary(payload),
        AgentTaskSummaryKind::Review => render_review_summary(payload),
        AgentTaskSummaryKind::Providers => render_providers_summary(payload),
        AgentTaskSummaryKind::Capacity => render_capacity_summary(payload),
        AgentTaskSummaryKind::Steer => {
            let effect = match payload["delivery_mode"].as_str()? {
                "amended_prompt" => "prompt amended",
                "live_session" => "queued in live session",
                _ => "queued as continuation input",
            };
            let position = payload["queue_position"]
                .as_u64()
                .map(|n| format!(", position {n}"))
                .unwrap_or_default();
            Some(format!(
                "steered {} ({}): {effect}{position}",
                payload["run_id"].as_str()?,
                payload["state"].as_str()?
            ))
        }
    };
    summary.map(|mut summary| {
        let revision = match kind {
            AgentTaskSummaryKind::Cook => payload.pointer("/completion/published_revision"),
            AgentTaskSummaryKind::Status => payload.get("published_revision"),
            _ => None,
        };
        if let Some(revision) = revision.and_then(|value| {
            serde_json::from_value::<homeboy::agents::agent_task_service::CookPublishedRevision>(
                value.clone(),
            )
            .ok()
        }) {
            summary.truncate(summary.trim_end().len());
            summary.push('\n');
            summary.push_str(&revision.headline());
        }
        if matches!(
            kind,
            AgentTaskSummaryKind::Cook
                | AgentTaskSummaryKind::Status
                | AgentTaskSummaryKind::Recover
        ) && payload["schema"] != homeboy::agents::agent_task_service::COOK_STATUS_BATCH_SCHEMA
            && !summary.starts_with("Cook preview")
            && !summary.contains("Placement:")
        {
            summary.truncate(summary.trim_end().len());
            summary.push('\n');
            summary.push_str(&super::run_placement::line(payload));
            for child in payload["children"].as_array().into_iter().flatten() {
                let id = child["child_id"]
                    .as_str()
                    .or(child["run_id"].as_str())
                    .unwrap_or("child");
                summary.push_str(&format!("\n  {id}: {}", super::run_placement::line(child)));
            }
        }
        if kind == AgentTaskSummaryKind::Status {
            if let (Some(runner), Some(skew)) = (
                payload["placement"]["decided"]
                    .as_str()
                    .and_then(|decided| decided.strip_prefix("lab:")),
                runner_skew(&payload["runner_skew"]).filter(|skew| skew.warrants_warning()),
            ) {
                summary.truncate(summary.trim_end().len());
                summary.push_str(&format!(
                    "\nWarning: Lab/{runner} {}",
                    skew_with_hint(runner, &skew)
                ));
            }
        }
        summary
    })
}

fn runner_skew(value: &Value) -> Option<homeboy::runner::runners::RunnerVersionSkew> {
    serde_json::from_value(value.clone()).ok()
}

fn skew_with_hint(runner: &str, skew: &homeboy::runner::runners::RunnerVersionSkew) -> String {
    let mut label = format!("skew={skew}");
    if let Some(command) = skew.next_action(runner) {
        label.push_str(&format!("; run: {command}"));
    }
    label
}

fn render_recover_summary(payload: &Value) -> String {
    if payload
        .pointer("/failure/regate_refused")
        .and_then(Value::as_bool)
        == Some(true)
        || payload
            .pointer("/failure/details/field")
            .and_then(Value::as_str)
            == Some("regate")
    {
        if let (Some(message), Some(next)) = (
            payload.pointer("/failure/message").and_then(Value::as_str),
            payload
                .pointer("/failure/next_command")
                .and_then(Value::as_str),
        ) {
            return format!(
                "Refused: {} Next: {next}",
                message.split_whitespace().collect::<Vec<_>>().join(" ")
            );
        }
    }
    let run_id = string_value(payload, &["run_id"]).unwrap_or("unknown");
    let mut lines = vec![
        format!(
            "Recovery step: {}",
            payload
                .pointer("/step/kind")
                .or_else(|| payload.get("step"))
                .and_then(Value::as_str)
                .unwrap_or("none")
        ),
        format!("Attempt: {run_id}"),
        format!(
            "Status: {}",
            string_value(payload, &["status"]).unwrap_or("unknown")
        ),
    ];
    if let Some(replay) = payload.pointer("/result/runner_result_replay") {
        if let Some(reason) = string_value(replay, &["failure", "message"]) {
            lines.push(format!("Runner result replay unavailable: {reason}"));
        } else if let Some(step) = string_value(replay, &["next_step", "kind"]) {
            lines.push(format!(
                "Runner aggregate recovered; follow-up step: {step}"
            ));
        }
    }
    // A regate's gates run where its recorded or operator-selected gate
    // placement says, not where the step job runs (#19701).
    if let Some(gates) = payload
        .get("gate_placement")
        .filter(|value| value.is_object())
    {
        lines.push(match string_value(gates, &["runner_id"]) {
            Some(runner) => format!("Gate placement: lab (runner {runner})"),
            None => "Gate placement: local (this controller)".to_string(),
        });
    }
    if let Some(summary) = string_value(payload, &["component_gate_summary"]) {
        lines.push(summary.to_string());
    }
    // An admitted step runs as a step job on the local controller daemon; it
    // is not a fresh execution placement awaiting a decision (#18657).
    if let Some(admission) = payload.get("admission").filter(|value| value.is_object()) {
        if let Some(job) = string_value(admission, &["job_id"]) {
            lines.push(format!("Step job: {job}"));
            lines.push("Placement: local (controller daemon step job)".to_string());
        }
        let watch = string_value(admission, &["status_command"])
            .map(str::to_string)
            .unwrap_or_else(|| format!("homeboy agent-task status {run_id} --watch"));
        lines.push(format!("Next: {watch}"));
    }
    // A detached recovery prints the commands that follow it (#20475).
    if let Some(status) = string_value(payload, &["status_command"]) {
        lines.push(format!("Status command: {status}"));
    }
    if let Some(watch) = string_value(payload, &["watch_command"]) {
        lines.push(format!("Watch: {watch}"));
    }
    // A refused or failed recovery names why and what to run next, so the
    // human summary is never silent about a nonzero exit (#18845).
    if let Some(failure) = payload.get("failure").filter(|value| value.is_object()) {
        if let Some(message) =
            string_value(failure, &["message"]).filter(|message| !message.trim().is_empty())
        {
            lines.push(format!("Refused: {message}"));
        }
        if let Some(next) =
            string_value(failure, &["next_command"]).filter(|next| !next.trim().is_empty())
        {
            lines.push(format!("Next: {next}"));
        }
    } else if let Some(reason) = payload
        .pointer("/step/reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
    {
        lines.push(format!("Reason: {reason}"));
    }
    lines.join("\n")
}

#[cfg(test)]
#[test]
fn status_warns_on_incompatible_skew_but_not_compatible_minor_skew() {
    use homeboy::runner::runners::RunnerVersionSkew;

    let mut payload = serde_json::json!({
        "schema": "homeboy/control-plane-run/v1",
        "state": "running",
        "run": "cook-1",
        "placement": {"requested": "auto", "decided": "lab:homeboy-lab", "reason": "test", "decision_id": "d1"},
    });
    let compare = |controller, daemon| RunnerVersionSkew::compare(controller, daemon).unwrap();
    for (skew, warning) in [
        (compare("0.546.0", "0.546.0"), None),
        // Compatible minor skew is info-level: shown by `runner status` and
        // `capacity`, not on every Cook status (#20635).
        (compare("0.546.0", "0.547.0"), None),
        (compare("0.547.0", "0.546.0"), None),
        (
            compare("0.546.0", "0.547.0").with_lab_contract_mismatch(),
            Some("Warning: Lab/homeboy-lab skew=controller_behind (0.546.0 < 0.547.0); run: homeboy upgrade"),
        ),
        (
            compare("0.547.0", "0.546.0").with_lab_contract_mismatch(),
            Some("Warning: Lab/homeboy-lab skew=daemon_behind (0.547.0 > 0.546.0); run: homeboy runner refresh-homeboy homeboy-lab"),
        ),
        (
            compare("0.538.6", "0.546.0"),
            Some("Warning: Lab/homeboy-lab skew=controller_behind (0.538.6 < 0.546.0); run: homeboy upgrade"),
        ),
        (
            compare("1.0.0", "0.546.0"),
            Some("Warning: Lab/homeboy-lab skew=daemon_behind (1.0.0 > 0.546.0); run: homeboy runner refresh-homeboy homeboy-lab"),
        ),
    ] {
        payload["runner_skew"] = serde_json::json!(skew);
        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();
        let warnings: Vec<_> = summary.lines().filter(|line| line.starts_with("Warning: Lab/")).collect();
        assert_eq!(warnings, warning.into_iter().collect::<Vec<_>>(), "{summary}");
    }
}

#[cfg(test)]
#[test]
fn recover_summary_names_the_refusal_and_next_command() {
    let summary = render_agent_task_summary(
        AgentTaskSummaryKind::Recover,
        &serde_json::json!({
            "step": {"kind": "none", "reason": "no admission inputs"},
            "run_id": "cook-1", "status": "failed",
            "failure": {
                "code": "agent_task.recover_no_step",
                "message": "no admission inputs",
                "next_command": "homeboy agent-task diagnose cook-1"
            }
        }),
    )
    .unwrap();
    assert!(
        summary.contains("Refused: no admission inputs"),
        "{summary}"
    );
    assert!(
        summary.contains("Next: homeboy agent-task diagnose cook-1"),
        "{summary}"
    );
}

#[cfg(test)]
#[test]
fn recover_summary_names_the_admitted_step_job_and_how_to_watch_it() {
    let summary = render_agent_task_summary(
        AgentTaskSummaryKind::Recover,
        &serde_json::json!({
            "step": {"kind": "regate"}, "run_id": "cook-attempt-1", "status": "admitted",
            "status_command": "homeboy agent-task status cook-attempt-1",
            "watch_command": "homeboy agent-task status cook-attempt-1 --watch",
            "gate_placement": {"kind": "local"},
            "admission": {
                "status": "admitted", "job_id": "job-1",
                "status_command": "homeboy agent-task status cook-attempt-1 --watch"
            }
        }),
    )
    .unwrap();
    assert!(summary.contains("Recovery step: regate"), "{summary}");
    assert!(summary.contains("Attempt: cook-attempt-1"), "{summary}");
    assert!(summary.contains("Status: admitted"), "{summary}");
    assert!(summary.contains("Step job: job-1"), "{summary}");
    assert!(
        summary.contains("Gate placement: local (this controller)"),
        "{summary}"
    );
    assert!(
        summary.contains("Next: homeboy agent-task status cook-attempt-1 --watch"),
        "{summary}"
    );
    assert!(
        summary.contains("Status command: homeboy agent-task status cook-attempt-1\n"),
        "{summary}"
    );
    assert!(
        summary.contains("Watch: homeboy agent-task status cook-attempt-1 --watch"),
        "{summary}"
    );
    assert!(!summary.contains("Placement: pending"), "{summary}");
}

fn render_providers_summary(payload: &Value) -> Option<String> {
    let summary = payload.get("operator_summary")?;
    let state = summary.get("state")?.as_str()?;
    let provider_count = array_len(payload, &["providers"]).unwrap_or(0);
    let mut lines = vec![
        "Agent task providers".to_string(),
        format!("Status: {state}"),
        format!("Providers shown: {provider_count}"),
    ];
    if state == "selection_required" {
        let choices = summary
            .get("selection_choices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|choice| choice.get("backend").and_then(Value::as_str))
            .collect::<Vec<_>>();
        if !choices.is_empty() {
            lines.push(format!("Choose backend: {}", choices.join(", ")));
        }
    }
    lines.extend(render_provider_capacity_lines(payload));
    if let Some(next_action) = summary.get("next_action").and_then(Value::as_str) {
        lines.push(format!("Next: {next_action}"));
    }
    if let Some(refresh_action) = summary.get("refresh_action").and_then(Value::as_str) {
        lines.push(format!("Refresh: {refresh_action}"));
    }
    Some(lines.join("\n"))
}

/// Live capacity for each provider whose readiness probe published it, with
/// one line per pooled account so every plan's reset instant is visible.
fn render_provider_capacity_lines(payload: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    for provider in payload
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(capacity) = provider.pointer("/dispatchability/capacity") else {
            continue;
        };
        let state = capacity.get("state").and_then(Value::as_str).unwrap_or("");
        if state != "known" && state != "exhausted" {
            continue;
        }
        let label = provider
            .get("id")
            .or_else(|| provider.get("backend"))
            .and_then(Value::as_str)
            .unwrap_or("provider");
        let unit = capacity.get("unit").and_then(Value::as_str);
        let headline = if state == "exhausted" {
            "exhausted".to_string()
        } else {
            capacity
                .get("remaining")
                .map(|remaining| format!("{} remaining", capacity_amount(remaining, unit)))
                .unwrap_or_else(|| "available".to_string())
        };
        lines.push(format!(
            "Capacity {label}: {headline}{}",
            capacity_reset_suffix(capacity)
        ));
        for account in capacity
            .get("accounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = account
                .get("account")
                .and_then(Value::as_str)
                .unwrap_or("account");
            let account_state = account
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let remaining = match (account_state, account.get("remaining")) {
                ("available", Some(remaining)) => {
                    format!(", {} remaining", capacity_amount(remaining, unit))
                }
                _ => String::new(),
            };
            lines.push(format!(
                "  {name}: {account_state}{remaining}{}",
                capacity_reset_suffix(account)
            ));
        }
    }
    lines
}

fn capacity_amount(remaining: &Value, unit: Option<&str>) -> String {
    match unit {
        Some("percent") => format!("{remaining}%"),
        Some(unit) if !unit.is_empty() => format!("{remaining} {unit}"),
        _ => remaining.to_string(),
    }
}

fn capacity_reset_suffix(value: &Value) -> String {
    value
        .get("reset_at")
        .and_then(Value::as_str)
        .map(|reset_at| format!(", resets {reset_at}"))
        .unwrap_or_default()
}

/// Holders of the host-wide local gate queue, one indented line each.
fn render_local_holders(lines: &mut Vec<String>, local: &Value) {
    for holder in local["holders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(cook_lines::local_holder_label)
    {
        lines.push(format!("  holder: {holder}"));
    }
}

/// Host-wide local queue (#18555): pressure, each kind's slots and hold,
/// holders, then waiters in admission order with the Lab step queue's line
/// shape.
fn render_local_capacity(lines: &mut Vec<String>, local: &Value) {
    if local["available"].as_bool() != Some(true) {
        lines.push("Local: capacity unavailable".to_string());
        return;
    }
    let pressure = &local["pressure"];
    let load = pressure["cpu_demand"]
        .as_f64()
        .map(|load| format!("CPU demand {load:.2} of {}", pressure["max_load"]))
        .unwrap_or_else(|| "CPU demand unknown".to_string());
    lines.push(format!("Local: pressure: {load}"));
    for kind in ["agents", "gates"] {
        let slots = &local[kind];
        lines.push(format!(
            "Local {kind}: {} active slots, {} free slots (limit {})",
            slots["active_slots"], slots["free_slots"], slots["slot_limit"]
        ));
        render_admission_hold(lines, &slots["hold"]);
    }
    render_local_holders(lines, local);
    for waiter in local["waiting"].as_array().into_iter().flatten() {
        render_queue_waiters(
            lines,
            &format!("Local {}", waiter["kind"].as_str().unwrap_or("gate")),
            &serde_json::json!({
                "waiting": [waiter],
                "holders": homeboy::core::local_gate_admission::waiter_holders(local, waiter),
            }),
        );
    }
}

/// Why the next admission waits (#19790): the winning constraint with its
/// measured value against the threshold, what clears it, and when it is
/// re-checked. Shared by the Local and Lab capacity lines and Cook status.
fn render_admission_hold(lines: &mut Vec<String>, hold: &Value) {
    if let Some(text) = admission_hold(&serde_json::json!({"hold": hold})) {
        lines.push(format!("  {text}"));
    }
}

fn admission_hold(wait: &Value) -> Option<String> {
    let projected;
    let hold = if wait["hold"]["constraint"].is_string() {
        &wait["hold"]
    } else {
        let local_load = wait["pressure"]["load1"]
            .as_f64()
            .zip(wait["pressure_thresholds"]["load1"].as_f64());
        let reason = homeboy::core::pending_admission::PendingAdmission::reason_of(wait);
        if reason != Some("pressure") && local_load.is_none() {
            return None;
        }
        let detail = local_load
            .map(|(load, limit)| format!("load {load:.2} >= {limit:.2}"))
            .or_else(|| {
                homeboy::core::runner_pressure::RunnerPressure::refusal_from_wait_context(wait)
            })
            .or_else(|| wait["pressure_summary"].as_str().map(str::to_owned))
            .or_else(|| {
                let load = wait["observed_load_per_cpu"].as_f64()?;
                let limit = wait["load_per_cpu_threshold"].as_f64()?;
                Some(format!(
                    "load {load:.2}/CPU against a budget of {limit:.2}/CPU"
                ))
            })
            .unwrap_or_else(|| "host resource pressure".to_string());
        projected = serde_json::json!({
            "constraint": "pressure", "detail": detail,
            "clear_condition": "pressure drops below its admission threshold",
            "eta_seconds": wait["eta_seconds"],
        });
        &projected
    };
    let constraint = hold["constraint"].as_str()?;
    let eta = hold["eta_seconds"]
        .as_u64()
        .map(|seconds| format!(", ETA <= {seconds}s"))
        .unwrap_or_default();
    let recheck = hold["recheck_seconds"]
        .as_f64()
        .map(|seconds| format!("; re-checked every {seconds}s"))
        .unwrap_or_default();
    Some(format!(
        "held by {constraint}: {}; clears when {}{eta}{recheck}",
        hold["detail"].as_str().unwrap_or("unknown"),
        hold["clear_condition"].as_str().unwrap_or("unknown"),
    ))
}

/// `agent-task capacity` summary (#15024): one block per route group, one
/// indented line per pooled account, so an operator reads every connected
/// plan's state and reset instant at a glance. Reuses the same capacity
/// amount/reset rendering as the `providers` summary above.
fn render_capacity_summary(payload: &Value) -> Option<String> {
    if payload.get("schema")?.as_str()? != "homeboy/agent-task-capacity/v1" {
        return None;
    }
    let routes = payload.get("routes").and_then(Value::as_array)?;
    let mut lines = Vec::new();
    if let Some(local) = payload.get("local_capacity") {
        render_local_capacity(&mut lines, local);
    }
    for route in payload
        .get("lab_routes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let runner = route
            .get("runner_id")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let slots = |key| {
            route
                .get(key)
                .and_then(Value::as_u64)
                .map(|n| n.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        };
        let next = route.get("next_admission").unwrap_or(&Value::Null);
        let slot_label = if next["hold"]["constraint"] == "gate_cpu_reserve" {
            "unused job slots"
        } else {
            "free slots"
        };
        let mut line = format!(
            "Lab/{runner}: {} active slots, {} {slot_label}",
            slots("active_slots"),
            slots("free_slots")
        );
        if let Some(budget) = route.get("effective_budget").and_then(Value::as_u64) {
            line.push_str(&format!(" (effective budget {budget})"));
        }
        if next.get("refused").and_then(Value::as_bool) == Some(true) {
            let state = next
                .get("readiness_state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let reasons = next
                .get("reasons")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>();
            line.push_str(&format!("; next admission waits ({state}"));
            if !reasons.is_empty() {
                line.push_str(&format!(": {}", reasons.join(", ")));
            }
            line.push(')');
        }
        if let Some(queued) = route.get("queued_jobs").and_then(Value::as_u64) {
            line.push_str(&format!("; queued jobs: {queued}"));
        }
        if let Some(skew) = runner_skew(&route["skew"]) {
            line.push_str(&format!("; {}", skew_with_hint(runner, &skew)));
        } else {
            line.push_str("; skew=unknown");
        }
        lines.push(line);
        render_admission_hold(&mut lines, &next["hold"]);
    }
    render_lab_step_queue(&mut lines, payload);
    if routes.is_empty() {
        lines.push("Agent task capacity: no configured provider routes".to_string());
    }
    for route in routes {
        let backend = capacity_route_label(route);
        let capacity = route.get("capacity").unwrap_or(&Value::Null);
        let accounts = capacity
            .get("accounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let unit = capacity.get("unit").and_then(Value::as_str);
        let state = capacity.get("state").and_then(Value::as_str);
        let headline = match state {
            Some("exhausted") => match capacity_exhausted_until(capacity) {
                Some(reset_at) => format!("exhausted until {reset_at}"),
                None => "exhausted".to_string(),
            },
            Some("known") => capacity
                .get("remaining")
                .map(|remaining| format!("{} remaining", capacity_amount(remaining, unit)))
                .unwrap_or_else(|| "available".to_string()),
            _ => "capacity not published".to_string(),
        };
        if accounts.is_empty() {
            // An exhausted headline already names its reset instant.
            let suffix = if state == Some("exhausted") {
                String::new()
            } else {
                capacity_reset_suffix(capacity)
            };
            lines.push(format!("{backend}: {headline}{suffix}"));
        } else {
            lines.push(format!("{backend} ({} plans): {headline}", accounts.len()));
        }
        for account in accounts {
            let name = account
                .get("account")
                .and_then(Value::as_str)
                .unwrap_or("account");
            let state = account
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let mut line = format!("  {name}  {state}");
            if state == "available" {
                if let Some(remaining) = account.get("remaining") {
                    line.push_str(&format!("  {}", capacity_amount(remaining, unit)));
                }
            }
            if let Some(reset_at) = account.get("reset_at").and_then(Value::as_str) {
                line.push_str(&format!("  resets {reset_at}"));
            }
            lines.push(line);
        }
    }
    Some(lines.join("\n"))
}

/// One line per Lab step waiter, in admission order, with its upper-bound ETA.
fn render_lab_step_queue(lines: &mut Vec<String>, payload: &Value) {
    for runner in payload
        .get("lab_capacity")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let runner_id = runner["runner_id"].as_str().unwrap_or("unknown");
        render_queue_waiters(
            lines,
            &format!("Lab/{runner_id}"),
            &runner["observation"]["step_queue"],
        );
    }
}

/// One line per waiter of a ranked queue (Lab step queue or local gate
/// queue), in admission order, with its upper-bound ETA.
fn render_queue_waiters(lines: &mut Vec<String>, label: &str, queue: &Value) {
    for waiter in queue["waiting"].as_array().into_iter().flatten() {
        let position = waiter["queue_position"].as_u64().unwrap_or(0);
        let eta = waiter["eta_seconds"]
            .as_u64()
            .map(|seconds| format!(", ETA <= {seconds}s (estimate from declared budgets)"))
            .unwrap_or_else(|| ", ETA unknown".to_string());
        // Remote waiters are Cooks other controllers registered on this Lab.
        let origin = if waiter["remote"] == true {
            ", remote controller"
        } else {
            ""
        };
        lines.push(format!(
            "  {label} queued {position}: {} ({} lane{origin}, {} ahead, {} holders){eta}",
            waiter["owner"].as_str().unwrap_or("unknown"),
            waiter["priority"].as_str().unwrap_or("normal"),
            position.saturating_sub(1),
            queue["holders"].as_array().map_or(0, Vec::len),
        ));
    }
}

/// Name a capacity route by its account pool (`pi:anthropic` reads as
/// `anthropic`), else its models, else its backend, so blocks on one backend
/// stay distinguishable.
fn capacity_route_label(route: &Value) -> String {
    if let Some(scope) = route
        .pointer("/capacity/scope")
        .or_else(|| route.get("scope"))
        .and_then(Value::as_str)
        .filter(|scope| !scope.trim().is_empty())
    {
        return scope.rsplit(':').next().unwrap_or(scope).to_string();
    }
    let models = route
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    if !models.is_empty() {
        return models.join(", ");
    }
    route
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("route")
        .to_string()
}

/// The soonest known reset among a capacity entry's exhausted accounts, so an
/// exhausted pool reads as "exhausted until X" rather than a dead end. Falls
/// back to the route-level reset instant when the accounts name none.
fn capacity_exhausted_until(capacity: &Value) -> Option<String> {
    let account_resets = capacity
        .get("accounts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|account| account.get("state").and_then(Value::as_str) == Some("exhausted"))
        .filter_map(|account| account.get("reset_at").and_then(Value::as_str))
        .collect::<Vec<_>>();
    let soonest = if account_resets.is_empty() {
        capacity
            .get("reset_at")
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        account_resets
            .iter()
            .filter_map(|reset_at| {
                chrono::DateTime::parse_from_rfc3339(reset_at)
                    .ok()
                    .map(|instant| (instant, (*reset_at).to_string()))
            })
            .min_by_key(|(instant, _)| *instant)
            .map(|(_, raw)| raw)
    };
    soonest.filter(|reset_at| !reset_at.trim().is_empty())
}

fn render_cook_summary(payload: &Value) -> Option<String> {
    if payload.get("schema").and_then(Value::as_str) == Some("homeboy/agent-task-cook-preview/v1") {
        return render_cook_preview_summary(payload);
    }
    let run_id =
        string_value(payload, &["run_id"]).or_else(|| string_value(payload, &["latest_run_id"]))?;
    let raw_state = string_value(payload, &["state"])
        .or_else(|| string_value(payload, &["record", "state"]))
        .or_else(|| string_value(payload, &["status"]))
        .unwrap_or("unknown");
    let durable_unavailable =
        string_value(payload, &["durable_candidate", "status"]) == Some("unavailable");
    let tasks_planned = usize_value(payload, &["task_count"])
        .or_else(|| usize_value(payload, &["durable_candidate", "task_count"]))
        .or_else(|| array_len(payload, &["record", "tasks"]));
    let canonical = classify_candidates(payload);
    let tasks_attempted = usize_value(payload, &["durable_candidate", "provider_execution_count"])
        .or(canonical.provider_executions)
        .or_else(|| aggregate_outcome_count(payload));
    let metrics = code_production_metrics(payload);
    let state = effective_run_state(
        raw_state,
        tasks_attempted.unwrap_or(0),
        metrics.candidate_state,
        metrics.candidate_scan_degraded,
    );
    let artifact_count = usize_value(payload, &["durable_candidate", "artifact_count"])
        .or_else(|| Some(aggregate_artifact_count(payload)).filter(|_| !durable_unavailable));
    let first_artifact = string_value(
        payload,
        &["aggregate", "outcomes", "0", "artifacts", "0", "path"],
    )
    .or_else(|| {
        string_value(
            payload,
            &["aggregate", "outcomes", "0", "artifacts", "0", "id"],
        )
    });

    let primary_failure = payload
        .get("primary_failure")
        .filter(|value| value.is_object());
    // The run id leads the report on its own line so a caller can capture the
    // handle it just started with `head -n1` (#18059).
    let mut lines = vec![run_id.to_string(), "Agent task cook".to_string()];
    if let Some(failure) = primary_failure {
        lines.push(format!(
            "Primary failure: provider {} {} failed during {} (exit {})",
            string_value(failure, &["provider_id"]).unwrap_or("unknown"),
            string_value(failure, &["operation"]).unwrap_or("unknown operation"),
            string_value(failure, &["phase"]).unwrap_or("pre-execution"),
            failure
                .get("exit_code")
                .and_then(Value::as_i64)
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        ));
        let stderr = string_value(failure, &["stderr_excerpt"]).unwrap_or("");
        lines.push(format!(
            "Provider stderr: {}",
            if stderr.is_empty() { "(empty)" } else { stderr }
        ));
        if let Some(command) = string_value(failure, &["next_action", "command"]) {
            lines.push(format!("Next: {command}"));
        }
    }
    let unavailable_or_zero = || {
        if durable_unavailable {
            "unavailable".to_string()
        } else {
            "0".to_string()
        }
    };
    lines.extend([
        format!("Run: {run_id}"),
        format!("Status: {state}"),
        format!(
            "Tasks planned: {}",
            tasks_planned
                .map(|count| count.to_string())
                .unwrap_or_else(unavailable_or_zero)
        ),
        format!(
            "Tasks attempted: {}",
            tasks_attempted
                .map(|count| count.to_string())
                .unwrap_or_else(unavailable_or_zero)
        ),
    ]);
    // One bounded line per provider route the run skipped as unready before
    // dispatch (#15881): a credentials-dead primary is operator-visible, not
    // only an event-log line.
    if let Some(notes) = payload
        .get("provider_route_notes")
        .and_then(Value::as_array)
    {
        for note in notes.iter().filter_map(Value::as_str).take(4) {
            lines.push(note.to_string());
        }
    }
    if durable_unavailable {
        let reason = string_value(payload, &["durable_candidate", "reason"])
            .unwrap_or("authoritative candidate evidence could not be read");
        lines.push(format!("Candidate evidence: unavailable ({reason})"));
    } else {
        lines.extend(code_production_lines(&metrics));
    }
    lines.push(format!(
        "Artifacts: {}",
        artifact_count
            .map(|count| count.to_string())
            .unwrap_or_else(unavailable_or_zero)
    ));
    if let Some(artifact) = first_artifact {
        lines.push(format!("First artifact: {artifact}"));
    }
    if string_value(payload, &["selected_candidate", "selected_task_id"]).is_some() {
        if let Some(task) = string_value(payload, &["selected_candidate", "selected_task_id"]) {
            let artifact = string_value(payload, &["selected_candidate", "selected_candidate_sha"])
                .unwrap_or("unknown");
            lines.push(format!(
                "Retained candidate: task {task}, artifact {artifact}"
            ));
        }
    }
    if primary_failure.is_some() {
        // Its exact action already leads the report.
    } else if let Some(command) = string_value(payload, &["promotion_replay", "command"]) {
        lines.push(format!("Next: {command}"));
    } else if payload
        .pointer("/promotion_replay/available")
        .and_then(Value::as_bool)
        == Some(false)
    {
        let reason = string_value(payload, &["promotion_replay", "reason"])
            .unwrap_or("promotion source is unavailable");
        lines.push(format!("Promotion unavailable: {reason}"));
        if let Some(remediation) = string_value(payload, &["promotion_replay", "remediation"]) {
            lines.push(format!("Remediation: {remediation}"));
        }
    } else if metrics.candidate_state.is_available() {
        lines.push(format!("Next: homeboy agent-task review {run_id}"));
    } else {
        lines.push(format!("Next: homeboy runs logs {run_id}"));
    }
    Some(finish(lines))
}

/// The task route a Cook preview resolved (`cook_issue_resolution`).
fn cook_preview_route(resolved: &Value) -> Option<String> {
    let resolution = resolved.get("issue_resolution")?;
    let pr = resolution.get("pr_url").and_then(Value::as_str);
    // A rework names the base it is built and gated on, which a stacked PR's
    // own base sets (#20477).
    if let (Some("pr_rework"), Some(number), Some(base)) = (
        resolution.get("route").and_then(Value::as_str),
        pr.and_then(|pr| pr.rsplit_once("/pull/"))
            .map(|(_, number)| number.trim_end_matches('/')),
        resolved.get("base").and_then(Value::as_str),
    ) {
        return Some(format!("rework PR #{number} on base {base}"));
    }
    let route = match resolution.get("route")?.as_str()? {
        "pr_rework" => "PR rework",
        "fresh_branch" => "fresh branch",
        "fresh_branch_pr_context" => "fresh branch, PR as context",
        other => other,
    };
    Some(match pr {
        Some(pr) => format!("{route} ({pr})"),
        None => route.to_string(),
    })
}

fn render_cook_preview_summary(payload: &Value) -> Option<String> {
    let resolved = payload.get("resolved")?;
    let requested_placement = resolved
        .pointer("/placement/requested")
        .and_then(Value::as_str)?;
    // `selected` is the resolved answer to "where will this actually run";
    // `requested` is only what the operator asked for. Reporting the request
    // as though it were the outcome is how a silent auto -> local degrade went
    // unreported in preview (#14729).
    let selected_placement = resolved
        .pointer("/placement/selected")
        .and_then(Value::as_str)
        .unwrap_or(requested_placement);
    let admission_state = resolved
        .pointer("/placement/admission/state")
        .and_then(Value::as_str);
    let admission_suffix = match admission_state {
        Some("blocked") => " (admission blocked)",
        Some("indeterminate") => " (admission indeterminate)",
        _ => "",
    };
    let placement_line = if selected_placement == requested_placement {
        format!("Placement: {selected_placement}{admission_suffix}")
    } else {
        let reason = resolved
            .pointer("/placement/fallback_reason")
            .and_then(Value::as_str)
            .map(|reason| format!(" — {reason}"))
            .unwrap_or_default();
        format!(
            "Placement: {selected_placement}{admission_suffix}  (requested: {requested_placement}{reason})"
        )
    };
    let placement_line = if let Some(summary) = resolved
        .pointer("/placement/admission/daemon/summary")
        .and_then(Value::as_str)
    {
        format!("{placement_line}\nDaemon: {summary}")
    } else {
        placement_line
    };
    let provider = resolved
        .get("provider")
        .and_then(Value::as_object)
        .and_then(|provider| {
            provider.get("backend").and_then(|backend| {
                backend
                    .as_str()
                    .or_else(|| backend.get("state").and_then(Value::as_str))
            })
        })
        .unwrap_or("unresolved");
    let model = resolved
        .pointer("/provider/model")
        .and_then(Value::as_str)
        .unwrap_or("unresolved");
    let destination = resolved
        .pointer("/workspace/path")
        .and_then(Value::as_str)
        .or_else(|| resolved.get("worktree").and_then(Value::as_str))
        .or_else(|| {
            resolved
                .pointer("/workspace/action")
                .and_then(Value::as_str)
        })
        .unwrap_or("unresolved");
    let public_gates = resolved
        .pointer("/gates/public")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let private_gates = resolved
        .pointer("/gates/private")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let replay = payload
        .get("replay_argv")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut lines = vec![
        "Cook preview".to_string(),
        placement_line,
        format!("Provider: {provider}"),
        format!("Model: {model}"),
        format!("Destination: {destination}"),
    ];
    if let Some(cost) = resolved.pointer("/placement/materialization_estimate") {
        if let (Some(bytes), Some(seconds)) = (
            cost["estimated_bytes"].as_u64(),
            cost["estimated_seconds"].as_u64(),
        ) {
            let runner = cost["runner"].as_str().unwrap_or("unknown");
            let transfer = cost["transfer"].as_str().unwrap_or("unknown");
            let cached = match cost["base_cached"].as_bool() {
                Some(true) => "hit",
                Some(false) => "miss",
                None => "unknown",
            };
            let advertised = match cost["origin_advertises_base"].as_bool() {
                Some(true) => "advertised",
                Some(false) => "not confirmed",
                None => "not checked",
            };
            let rate = cost["bytes_per_second"].as_u64().unwrap_or(0);
            let rate_source = cost["throughput_source"].as_str().unwrap_or("unknown");
            lines.push(format!(
                "Lab materialization ({runner}, {transfer}): about {bytes} bytes, {seconds} s at {rate} B/s ({rate_source}); base cache: {cached}; origin: {advertised}"
            ));
        } else if cost["transfer"] == "unknown" {
            let reason = cost["reason"].as_str().unwrap_or("no reason reported");
            lines.push(format!(
                "Lab materialization: transfer size unknown ({reason})"
            ));
        } else {
            lines.push("Lab materialization: estimate unavailable".to_string());
        }
    }
    if let Some(route) = cook_preview_route(resolved) {
        lines.push(format!("Route: {route}"));
    }
    lines.push(format!(
        "Gates: {public_gates} public, {private_gates} private"
    ));
    if let Some(entries) = resolved.pointer("/gates/entries").and_then(Value::as_array) {
        for gate in entries {
            let Some(source) = gate["source"].as_str() else {
                continue;
            };
            let program = if let Some(path) = gate["path"].as_str() {
                let first_line = gate["first_line"].as_str().unwrap_or_default();
                format!("{path}: {first_line}")
            } else {
                gate["command"].as_str().unwrap_or("<redacted>").to_string()
            };
            lines.push(format!(
                "  {source}: {}",
                program.replace('\r', "\\r").replace('\n', "\\n")
            ));
        }
    }
    if let Some(steps) = resolved
        .pointer("/dependency_setup/steps")
        .and_then(Value::as_array)
        .filter(|steps| !steps.is_empty())
    {
        lines.push("Dependency setup:".to_string());
        for step in steps {
            let argv = step["argv"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let skipped = step["reason"]
                .as_str()
                .map(|reason| format!(" [skipped: {reason}]"))
                .unwrap_or_default();
            let provider = step["provider_id"].as_str().unwrap_or_default();
            let owner = step["component"]
                .as_str()
                .filter(|component| *component != provider)
                .map_or_else(
                    || provider.to_string(),
                    |component| format!("{component}/{provider}"),
                );
            lines.push(
                format!(
                    "  {}: {owner} {} (cwd: {}){skipped}",
                    step["stage"].as_str().unwrap_or_default(),
                    homeboy::core::engine::shell::quote_args(&argv),
                    step["cwd"].as_str().unwrap_or("."),
                )
                .replace('\r', "\\r")
                .replace('\n', "\\n"),
            );
        }
    }
    if let Some(reason) = resolved
        .pointer("/dependency_setup/deferred")
        .and_then(Value::as_str)
    {
        lines.push(format!("Dependency setup: deferred ({reason})"));
    }
    if let Some(warning) = resolved
        .pointer("/gates/missing_gate_warning")
        .and_then(Value::as_str)
    {
        lines.push(format!("Warning: {warning}"));
    }
    if let Some(sources) = resolved
        .pointer("/gates/component_sources")
        .and_then(Value::as_object)
    {
        for (component, source) in sources {
            if let Some(path) = source["path"].as_str() {
                let origin = match source["commit"].as_str() {
                    Some(commit) => format!("{commit}:{path}"),
                    None => format!("registration for {path}"),
                };
                lines.push(format!("Gate contract ({component}): {origin}"));
            }
        }
    }
    if let Some(skipped) = resolved
        .pointer("/gates/skipped_component_defaults")
        .and_then(Value::as_array)
        .filter(|skipped| !skipped.is_empty())
    {
        let skipped = skipped
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "Gate coverage: caller gates skip component default gate(s): {skipped}"
        ));
    }
    if let Some(skipped) = resolved
        .pointer("/gates/skipped_tests")
        .and_then(Value::as_array)
    {
        for reason in skipped.iter().filter_map(Value::as_str) {
            lines.push(format!("Gate coverage: {reason}"));
        }
    }
    if let Some(limit) = resolved
        .pointer("/gates/timeout_seconds")
        .and_then(Value::as_u64)
    {
        let no_progress = resolved
            .pointer("/gates/no_progress_timeout_seconds")
            .and_then(Value::as_u64)
            .map(|seconds| format!(", no-progress limit {seconds}s"))
            .unwrap_or_default();
        lines.push(format!("Gate limits: {limit}s per gate{no_progress}"));
    }
    lines.push(format!(
        "Replay: {}",
        homeboy::core::engine::shell::quote_args(&replay)
    ));
    if let Some(deferred) = resolved
        .pointer("/gate_contract_validation/deferred_public")
        .and_then(Value::as_array)
    {
        for gate in deferred {
            let kind = gate.get("kind").and_then(Value::as_str).unwrap_or("gate");
            let filter = gate
                .get("filter")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>");
            let interpretation = gate
                .get("filter_interpretation")
                .and_then(Value::as_str)
                .unwrap_or("focused");
            let reason = match gate.get("validation").and_then(Value::as_str) {
                Some("test_inventory_unavailable_without_build") => {
                    "test inventory unavailable without building test binaries"
                }
                Some(other) => other,
                None => "selection not verified",
            };
            lines.push(format!(
                "Gate selection deferred: {kind} filter `{filter}` ({interpretation}) — {reason}"
            ));
        }
    }
    let deferred_private = resolved
        .pointer("/gate_contract_validation/deferred_private_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if deferred_private > 0 {
        lines.push(format!(
            "Private gate selections deferred: {deferred_private} (details withheld)"
        ));
    }
    if let Some(failure) = payload.pointer("/failure/message").and_then(Value::as_str) {
        lines.push(format!("Blocked: {failure}"));
    }
    if let Some(next_action) = payload
        .pointer("/failure/next_action")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .pointer("/resolved/placement/admission/next_action")
                .and_then(Value::as_str)
        })
    {
        lines.push(format!("Next: {next_action}"));
    }
    if payload
        .pointer("/resolved/placement/admission/state")
        .and_then(Value::as_str)
        == Some("indeterminate")
        && payload.pointer("/failure/message").is_none()
    {
        lines.push(
            payload
                .pointer("/resolved/placement/admission/reason")
                .and_then(Value::as_str)
                .unwrap_or("static inputs only; admission not checked")
                .to_string(),
        );
    }
    Some(finish(lines))
}

#[test]
fn agent_task_status_truncates_only_at_word_boundaries() {
    for (text, limit, expected) in [
        ("records a concrete remedy", 18, "records a…"),
        ("短い 言葉 長い説明", 7, "短い 言葉…"),
        ("unbrokenword", 5, "…"),
        ("short text", 10, "short text"),
    ] {
        assert_eq!(compact_status_text(text, limit), expected);
    }
    let message = "records a concrete remedy ".repeat(20);
    let payload = serde_json::json!({"schema": "homeboy/control-plane-run/v1", "run": "run", "state": "failed", "blocker": {"message": message}});
    let summary = render_status_summary(&payload).unwrap();
    assert!(summary.contains('…'));
    assert_eq!(payload["blocker"]["message"], message);
}

#[test]
fn agent_task_capacity_names_lab_runner_and_slots() {
    let payload = serde_json::json!({
        "schema": "homeboy/agent-task-capacity/v1",
        "routes": [{"backend": "sample-provider", "model": "subagent"}],
        "lab_routes": [{"runner_id": "lab-a", "active_slots": 2, "free_slots": 3}]
    });
    let summary = render_capacity_summary(&payload).unwrap();
    assert!(summary.contains("Lab/lab-a: 2 active slots, 3 free slots"));
    assert!(summary.contains("capacity not published"));
}

#[test]
fn agent_task_capacity_names_the_admission_refusal_reason() {
    let payload = serde_json::json!({
        "schema": "homeboy/agent-task-capacity/v1",
        "routes": [],
        "lab_routes": [{
            "runner_id": "homeboy-lab", "active_slots": 11, "free_slots": 0,
            "effective_budget": 1,
            "next_admission": {"refused": true, "readiness_state": homeboy::runner::runners::LabRunnerReadinessState::CapacityBlocked.as_str(), "reasons": ["pressure"]}
        }]
    });
    let summary = render_capacity_summary(&payload).unwrap();
    assert!(
        summary.contains("Lab/homeboy-lab: 11 active slots, 0 free slots (effective budget 1); next admission waits (capacity_blocked: pressure)"),
        "{summary}"
    );
}

#[test]
fn agent_task_capacity_lists_lab_step_queue_with_eta() {
    let payload = serde_json::json!({
        "schema": "homeboy/agent-task-capacity/v1",
        "routes": [],
        "lab_capacity": [{"runner_id": "lab-a", "observation": {"step_queue": {
            "holders": [{"owner": "wf-1"}, {"owner": "wf-1"}],
            "waiting": [
                {"queue_position": 1, "owner": "publish", "priority": "high", "eta_seconds": 90},
                {"queue_position": 2, "owner": "wf-1", "priority": "normal", "eta_seconds": null},
                {"queue_position": 3, "owner": "run-b", "priority": "normal", "remote": true, "eta_seconds": 300}
            ]
        }}}]
    });
    let summary = render_capacity_summary(&payload).unwrap();
    assert!(summary.contains(
        "Lab/lab-a queued 1: publish (high lane, 0 ahead, 2 holders), ETA <= 90s (estimate from declared budgets)"
    ), "{summary}");
    assert!(
        summary.contains("Lab/lab-a queued 2: wf-1 (normal lane, 1 ahead, 2 holders), ETA unknown"),
        "{summary}"
    );
    assert!(
        summary.contains("Lab/lab-a queued 3: run-b (normal lane, remote controller, 2 ahead, 2 holders), ETA <= 300s"),
        "{summary}"
    );
}

#[test]
fn local_capacity_admission_summary_exposes_queue_and_holders() {
    let local = serde_json::json!({
        "available": true,
        "agents": {"active_slots": 1, "free_slots": 7, "slot_limit": 8},
        "gates": {"active_slots": 1, "free_slots": 0, "slot_limit": 1},
        "pressure": {"cpu_demand": 2.5, "max_load": 8.0, "blocked": false},
        "holders": [
            {"owner": "cook-a", "cook_id": "cook-a", "kind": "gate", "gate": "gate-1", "elapsed_seconds": 50},
            {"owner": "cook-c", "cook_id": "cook-c", "kind": "agent", "gate": "provider", "elapsed_seconds": 90}],
        "waiting": [{"queue_position": 1, "owner": "wf-import", "cook_id": "cook-b", "kind": "gate", "gate": "gate-2",
            "priority": "normal", "waited_seconds": 20, "eta_seconds": 40}]
    });
    let capacity = serde_json::json!({"schema": "homeboy/agent-task-capacity/v1", "routes": [], "local_capacity": local});
    let summary = render_capacity_summary(&capacity).unwrap();
    for expected in [
        "Local: pressure: CPU demand 2.50 of 8.0",
        "Local agents: 1 active slots, 7 free slots (limit 8)",
        "Local gates: 1 active slots, 0 free slots (limit 1)",
    ] {
        assert!(summary.contains(expected), "{summary}");
    }
    assert!(
        summary.contains("holder: cook-a gate-1 (50s elapsed)"),
        "{summary}"
    );
    assert!(
        summary.contains(
            "Local gate queued 1: wf-import (normal lane, 0 ahead, 1 holders), ETA <= 40s"
        ),
        "{summary}"
    );
    let status = serde_json::json!({"schema": "homeboy/control-plane-run/v1", "run": "cook-b", "state": "running",
        "local_admission": {"kind": "gate", "queue_position": 1, "waiters_ahead": 0, "priority": "normal",
            "eta_seconds": 40, "holders": local["holders"]}});
    let summary = render_status_summary(&status).unwrap();
    assert!(
        summary.contains("Local gate queue position 1 (normal lane, 0 ahead), ETA <= 40s"),
        "{summary}"
    );
    assert!(summary.contains("holder: cook-a gate-1"), "{summary}");
}

/// #19790: a pressure hold names its constraint, value, threshold, and clear
/// condition on both the capacity line and the queued Cook's status.
#[test]
fn local_pressure_hold_summary_names_the_winning_constraint() {
    let hold = serde_json::json!({"constraint": "pressure", "measured": 26.77, "threshold": 18.0,
        "detail": "CPU demand 26.77 >= 18.00",
        "clear_condition": "CPU demand drops below 18.00, or all 1 running local gates finish",
        "eta_seconds": 90, "recheck_seconds": 0.25});
    let local = serde_json::json!({
        "available": true,
        "agents": {"active_slots": 0, "free_slots": 0, "slot_limit": 8, "admissible": false, "hold": hold},
        "gates": {"active_slots": 1, "free_slots": 0, "slot_limit": 10, "admissible": false, "hold": hold},
        "pressure": {"cpu_demand": 26.77, "max_load": 18.0, "blocked": true},
        "holders": [{"cook_id": "cook-a", "gate": "gate-2", "elapsed_seconds": 30, "light": false}],
        "waiting": [{"cook_id": "cook-b", "queue_position": 1, "eta_seconds": 90, "priority": "normal", "light": false, "hold_detail": hold}]
    });
    let capacity = serde_json::json!({"schema": "homeboy/agent-task-capacity/v1", "routes": [], "local_capacity": local});
    let summary = render_capacity_summary(&capacity).unwrap();
    let expected = "held by pressure: CPU demand 26.77 >= 18.00; clears when CPU demand drops below 18.00, or all 1 running local gates finish, ETA <= 90s; re-checked every 0.25s";
    assert!(
        summary.contains("Local gates: 1 active slots, 0 free slots (limit 10)"),
        "{summary}"
    );
    assert!(summary.contains(expected), "{summary}");
    let wait = homeboy::core::local_gate_admission::waiting_cook(&local, &["cook-b"]).unwrap();
    let status = serde_json::json!({"schema": "homeboy/control-plane-run/v1", "run": "cook-b", "state": "running", "local_admission": wait});
    let summary = cook_lines::status(&status).unwrap();
    assert!(summary.contains(&format!("{expected}; position 1; est. <= 90s from declared budgets; holder: cook-a gate-2 (30s elapsed)")), "{summary}");
}

#[test]
fn agent_task_status_names_missing_arguments() {
    let payload = serde_json::json!({"schema": "homeboy/control-plane-run/v1", "run": "run", "state": "failed",
        "blocker": {"message": "Missing required argument: prompt; component", "code": "validation.missing_argument", "details": {"args": ["prompt", "component"]}}});
    assert!(render_status_summary(&payload)
        .unwrap()
        .contains("Missing required argument: prompt; component"));
}

fn compact_status_text(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let prefix: String = text.chars().take(limit.saturating_sub(1)).collect();
    let boundary = prefix.rfind(char::is_whitespace).unwrap_or(0);
    format!("{}…", prefix[..boundary].trim_end())
}

#[test]
fn status_headline_names_the_candidate_outcome() {
    for (candidate, publication, headline) in [
        (None, "succeeded_partial", "succeeded_partial"),
        (
            Some("gate_failed"),
            "draft_published",
            "finished: gates failed (draft published)",
        ),
        (
            Some("gate_failed"),
            "not_published",
            "finished: gates failed",
        ),
        (Some("apply_ready"), "published", "succeeded"),
    ] {
        let payload = serde_json::json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "cook",
            "state": "succeeded",
            "candidate": candidate.map(|state| serde_json::json!({"state": state})),
            "publication": {"state": publication, "id": "https://github.com/o/r/pull/1"}
        });
        let summary = render_status_summary(&payload).unwrap();
        assert!(
            summary.starts_with(&format!("Agent task {headline}\n")),
            "{summary}"
        );
    }
}

fn render_batch_status_summary(payload: &Value) -> Option<String> {
    use std::fmt::Write;

    let rows = payload["rows"].as_array()?;
    let mut summary =
        String::from("COOK ID\tSTATE\tPR URL\tGATES (passed/failed/pending)\tELAPSED");
    for row in rows {
        let gates = &row["gates"];
        let gates = if gates.is_null() {
            "-".to_string()
        } else {
            format!(
                "{}/{}/{}",
                gates["passed"], gates["failed"], gates["pending"]
            )
        };
        let elapsed = row["elapsed_ms"]
            .as_u64()
            .map(|ms| format!("{:.3}s", ms as f64 / 1000.0))
            .unwrap_or_else(|| "-".to_string());
        let _ = write!(
            summary,
            "\n{}\t{}\t{}\t{gates}\t{elapsed}",
            row["cook_id"].as_str().unwrap_or("-"),
            row["state"].as_str().unwrap_or("unknown"),
            row["pr_url"].as_str().unwrap_or("-"),
        );
    }
    Some(summary)
}

fn render_status_summary(payload: &Value) -> Option<String> {
    let schema = string_value(payload, &["schema"])?;
    if schema == homeboy::agents::agent_task_service::COOK_STATUS_BATCH_SCHEMA {
        return render_batch_status_summary(payload);
    }
    if schema != "homeboy/control-plane-run/v1" {
        return None;
    }
    let run_id = string_value(payload, &["run"])?;
    let state = string_value(payload, &["state"]).unwrap_or("unknown");
    // The headline and the JSON envelope's `status` both name the task's own
    // state from this one projection, so they cannot disagree (#18638).
    // A run that published a gate-failed candidate finished its work, but the
    // candidate did not pass: say so instead of "succeeded".
    let publication = string_value(payload, &["publication", "state"]);
    let headline = match (
        state,
        string_value(payload, &["candidate", "state"]),
        publication,
    ) {
        ("succeeded", Some("gate_failed"), Some("draft_published")) => {
            "finished: gates failed (draft published)"
        }
        ("succeeded", Some("gate_failed"), _) => "finished: gates failed",
        ("succeeded", _, Some("succeeded_partial")) => "succeeded_partial",
        _ => state,
    };
    let mut lines = vec![format!("Agent task {headline}"), format!("Run: {run_id}")];
    lines.extend(feedback_refusal_lines(payload));
    if let Some(state) = payload["ship"]["state"].as_str() {
        let reason = payload["ship"]["reason"]
            .as_str()
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default();
        lines.push(format!("Ship: {}{reason}", state.replace('_', " ")));
    }
    if let Some(cook_id) = string_value(payload, &["cook_id"]) {
        lines.push(format!("Cook ID: {cook_id}"));
    }
    if let Some(phase) = string_value(payload, &["phase"]) {
        let qualifier = if payload["provisional"] == true {
            " (provisional)"
        } else {
            ""
        };
        // The phase the timeline shows running, with how long it has run,
        // instead of a superseded lifecycle phase (#20632).
        let phase = payload
            .get("current_phase")
            .and_then(homeboy::agents::agent_task_service::cook_timeline_phase_line)
            .unwrap_or_else(|| phase.to_string());
        lines.push(format!("Phase: {phase}{qualifier}"));
    }
    lines.extend(provider_activity_line(payload));
    if string_value(payload, &["owner", "kind"]) == Some("cook_continuation") {
        if let Some(pid) = payload["live_phase"]["owner_pid"].as_u64() {
            lines.push(format!("Terminal continuation worker: PID {pid}"));
        }
        if let Some(job) = string_value(payload, &["live_phase", "runner_job_id"]) {
            lines.push(format!("Lab gate job: {job}"));
        }
        let phase = &payload["live_phase"];
        if let (Some(retry), Some(limit)) = (
            phase["continuation_retry"].as_u64(),
            phase["continuation_retry_limit"].as_u64(),
        ) {
            lines.push(format!("Continuation retry: {retry} of {limit}"));
        }
    }
    lines.extend(continuation_deadline_line(payload));
    lines.extend(gate_admission_line(payload));
    // What the Cook is waiting on before its provider starts (#19554).
    if let Some(line) = payload
        .get("wait")
        .and_then(homeboy::agents::agent_task_service::cook_pre_provider_wait_line)
    {
        lines.push(line);
    }
    if let Some(line) = payload
        .get("runner_heartbeat")
        .and_then(homeboy::agents::agent_task_service::cook_runner_heartbeat_line)
    {
        lines.push(line);
    }
    if let Some(waiting) = payload.get("local_admission") {
        if let Some(position) = waiting["queue_position"].as_u64() {
            let eta = waiting["eta_seconds"]
                .as_u64()
                .map(|seconds| format!(", ETA <= {seconds}s (estimate from declared budgets)"))
                .unwrap_or_else(|| ", ETA unavailable (missing or exhausted budgets)".to_string());
            lines.push(format!(
                "Local {} queue position {position} ({} lane, {} ahead){eta}",
                waiting["kind"].as_str().unwrap_or("gate"),
                waiting["priority"].as_str().unwrap_or("normal"),
                position.saturating_sub(1),
            ));
        }
        render_admission_hold(&mut lines, &waiting["hold"]);
        render_local_holders(&mut lines, waiting);
    }
    if let Some(mission) = string_value(payload, &["mission"]) {
        lines.push(format!("Mission: {mission}"));
    }
    if let Some(reference) = string_value(payload, &["candidate_ref"]) {
        lines.push(format!("Candidate ref: {reference}"));
    }
    if payload.get("published_revision").is_none() {
        if let Some(sha) = string_value(payload, &["gated_sha"]) {
            lines.push(format!("gated_sha: {sha}"));
        }
    }
    if let Some(tree) = string_value(payload, &["tree"]) {
        lines.push(format!("tree: {tree}"));
    }
    if let Some(path) = string_value(payload, &["candidate_repo_path"]) {
        lines.push(format!("Candidate repo: {path}"));
    }
    if let Some(command) = string_value(payload, &["candidate_inspect_command"]) {
        lines.push(format!("Inspect candidate: {command}"));
    }
    let placement = &payload["candidate_branch_status"];
    if let (Some(reference), Some(sha), Some(branch), Some(command)) = (
        placement["reference"].as_str(),
        placement["sha"].as_str(),
        placement["branch"].as_str(),
        placement["apply_command"].as_str(),
    ) {
        lines.push(format!(
            "Candidate: detached ref {reference} ({sha}), not on {branch}"
        ));
        lines.push(format!("Apply candidate: {command}"));
    } else if let Some(candidate) = string_value(payload, &["candidate", "state"]) {
        lines.push(format!("Candidate: {candidate}"));
    }
    if payload["local_delivery"]["status"] == "refused" {
        lines.push(format!(
            "Local fast-forward refused: {}",
            payload["local_delivery"]["reason"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| payload["local_delivery"]["reason"].to_string())
        ));
    }
    if let Some(gates) = payload.get("gates").and_then(Value::as_array) {
        let rendered = gates
            .iter()
            .filter_map(|gate| string_value(gate, &["state"]))
            .collect::<Vec<_>>()
            .join(", ");
        if !rendered.is_empty() {
            lines.push(format!("Gates: {rendered}"));
        }
    }
    lines.extend(recorded_gate_and_hydration_lines(payload));
    lines.extend(attempt_timing_lines(payload));
    if let Some(progress) = string_value(payload, &["progress"]) {
        lines.push(format!("Progress: {progress}"));
    }
    if let Some(publication) = string_value(payload, &["publication", "state"]) {
        lines.push(format!("Publication: {publication}"));
        if let Some(identity) = string_value(payload, &["publication", "id"]) {
            lines.push(format!("PR: {identity}"));
        }
    }
    if let Some(warning) = string_value(payload, &["worktree_warning"]) {
        lines.push(format!(
            "Publication worktree warning: {}",
            compact_status_text(warning, 240)
        ));
    }
    if let Some(blocker) = string_value(payload, &["blocker", "message"]) {
        let blocker = compact_status_text(blocker, 240);
        if let Some(code) = string_value(payload, &["blocker", "code"])
            .filter(|code| code.starts_with("resource_guard."))
        {
            lines.push(format!("Blocker: {code} ({blocker})"));
        } else {
            lines.push(format!("Blocker: {blocker}"));
        }
        if let Some(output) = string_value(payload, &["blocker", "output"])
            .filter(|output| !output.trim().is_empty())
            .filter(|_| {
                payload["gate_failures"]
                    .as_array()
                    .is_none_or(Vec::is_empty)
            })
        {
            lines.push("Output:".to_string());
            lines.extend(output.lines().map(|line| format!("  {line}")));
        }
    }
    if let Some(details) = payload.pointer("/blocker/details") {
        if let Some(position) = details["queue_position"].as_u64() {
            lines.push(format!("Queue position: {position}"));
        }
        if let Some(time) = details["next_attempt_at"].as_str() {
            lines.push(format!("Next attempt: {time}"));
        }
    }
    if let Some(wait) =
        cook_lines::waiting(payload).filter(|_| payload["local_admission"].is_null())
    {
        lines.push(wait);
    }
    lines.extend(recovery_step_lines(payload));
    if payload.get("blocker").is_none_or(Value::is_null) {
        if let Some(reason) = string_value(payload, &["reason"]) {
            lines.push(format!("Reason: {reason}"));
        }
    }
    if string_value(payload, &["blocker", "retry", "disposition"])
        == Some("automatic_reconciliation_scheduled")
    {
        let retry = string_value(payload, &["blocker", "retry", "next_attempt_at"])
            .map(|time| format!("automatic reconciliation scheduled for {time}"))
            .unwrap_or_else(|| "waiting for runner eligibility; no fixed retry time".to_string());
        // Waiting is only recommended when a live daemon will actually pick
        // the work up; a dead daemon is the blocker and gets its recovery
        // command below (#16181).
        if payload.pointer("/blocker/daemon/admits_work") == Some(&Value::Bool(false)) {
            lines.push(format!(
                "Retry: {retry}; the local controller daemon is not admitting work"
            ));
            if let Some(summary) = string_value(payload, &["blocker", "daemon", "summary"]) {
                lines.push(format!("Daemon: {summary}"));
            }
        } else {
            lines.push(format!("Retry: {retry}; waiting is recommended"));
        }
    }
    let artifact_scope = string_value(payload, &["cook_id"]).unwrap_or(run_id);
    let separator = if artifact_scope.starts_with('-') {
        "-- "
    } else {
        ""
    };
    lines.push(format!(
        "Artifacts: homeboy runs artifact list --human {separator}{}",
        homeboy::core::error::posix_quote_arg(artifact_scope)
    ));
    if let Some(replay) = payload.get("replay_argv").and_then(Value::as_array) {
        let replay = replay
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        lines.push(format!(
            "Replay: {}",
            homeboy::core::engine::shell::quote_args(&replay)
        ));
    }
    let next = control_plane_next_action(payload, run_id);
    if recovery_step_in_flight(payload) || !append_gate_environment_repair(&mut lines, payload) {
        lines.push(format!("Next: {next}"));
    }
    if let Some(summary) = string_value(payload, &["component_gate_summary"]) {
        lines.push(summary.to_string());
    }
    if matches!(
        string_value(payload, &["recovery", "step"]),
        Some("repair" | "regate")
    ) {
        let id = string_value(payload, &["recovery", "cook_id"]).unwrap_or(run_id);
        let (regate, external) =
            homeboy::agents::agent_task_service::CookRecoveryStep::candidate_regate_actions(id);
        if regate.as_deref() == Some(next.as_str()) {
            lines.push(format!("  Or record candidate-bound proof: {external}"));
        }
    }
    Some(finish(lines))
}

/// Each red gate's exit code, output tail and artifact handle, and the Lab
/// dependency installs that ran, as `status` records them (#19838).
fn recorded_gate_and_hydration_lines(payload: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let setup = &payload["failure"]["dependency_setup"];
    if let Some(message) = string_value(setup, &["message"]) {
        lines.push(message.to_string());
        if let Some(tail) = string_value(setup, &["stderr_tail"]).filter(|tail| !tail.is_empty()) {
            lines.push("Stderr tail:".to_string());
            lines.extend(tail.lines().map(|line| format!("  {line}")));
        }
    }
    for failure in payload["gate_failures"].as_array().into_iter().flatten() {
        let exit = failure["exit_code"]
            .as_i64()
            .map(|code| format!(" (exit {code})"))
            .unwrap_or_default();
        let message = string_value(failure, &["message"])
            .map(|message| format!(": {message}"))
            .unwrap_or_default();
        lines.push(format!(
            "Gate {}: {}{exit}{message}",
            string_value(failure, &["gate"]).unwrap_or("gate"),
            string_value(failure, &["reason"]).unwrap_or("failed"),
        ));
        lines.extend(gate_output_lines(failure));
    }
    // A rejecting gate that never ran can still have a diagnostic artifact.
    if payload["gate_failures"].as_array().is_none_or(|failures| {
        !failures
            .iter()
            .any(|gate| gate["gate"] == payload["failure"]["gate"])
    }) {
        if let Some(command) = gate_output_command(&payload["failure"]) {
            lines.push(format!(
                "Gate {} output: {command}",
                payload["failure"]["gate"].as_str().unwrap_or("verify")
            ));
        }
    }
    for step in payload
        .get("dependency_hydration_steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let root = string_value(step, &["package_root"])
            .map(|root| format!(" in {root}"))
            .unwrap_or_default();
        let cache = string_value(step, &["cache"])
            .map(|cache| format!(", cache {cache}"))
            .unwrap_or_default();
        lines.push(format!(
            "Dependency hydration: {} `{}`{root} (exit {}{cache})",
            string_value(step, &["provider"]).unwrap_or("unknown"),
            string_value(step, &["command"]).unwrap_or_default(),
            step["exit_code"].as_i64().unwrap_or_default(),
        ));
    }
    lines
}

fn feedback_refusal_lines(payload: &Value) -> impl Iterator<Item = String> + '_ {
    let undelivered = payload["cook_feedback"]["undelivered"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|finding| {
            let key = finding["idempotency_key"].as_str()?;
            let run = finding["run_id"].as_str()?;
            let diagnostic = finding["diagnostic"].as_str()?;
            Some(format!(
                "Undelivered feedback {key} — attempt {run}: {diagnostic}"
            ))
        });
    undelivered.chain(
        payload["cook_feedback"]["feedback"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|finding| {
                let state = match finding["state"].as_str()? {
                    "stale" => "Stale",
                    "pending" => "Pending",
                    _ => return None,
                };
                let key = finding["idempotency_key"].as_str()?;
                let refusal = &finding["continuation_refusal"];
                let time = refusal["refused_at"].as_str()?;
                let reason = refusal["reason"].as_str()?;
                Some(format!(
                    "{state} feedback {key} — continuation refused at {time}: {reason}"
                ))
            }),
    )
}

fn continuation_deadline_line(payload: &Value) -> Option<String> {
    let phase = &payload["live_phase"];
    let deadline = phase["continuation_deadline_seconds"].as_u64()?;
    Some(format!("Continuation execution deadline: {deadline}s"))
}

fn provider_activity_line(payload: &Value) -> Option<String> {
    let activity = payload.get("provider_activity")?.as_object()?;
    let text = |key| activity.get(key).and_then(Value::as_str);
    let count = |key| activity.get(key).and_then(Value::as_u64);
    let mut line = format!("Provider: {}", text("sub_phase").unwrap_or("running"));
    if let Some(tool) = text("last_tool_call") {
        line.push_str(&format!(" · last tool: {tool}"));
    }
    if let Some(files) = count("files_changed") {
        line.push_str(&format!(" · {files} files changed"));
    }
    if let (Some(calls), Some(turns)) = (count("tool_call_count"), count("turn_count")) {
        line.push_str(&format!(" · {calls} tool calls, {turns} turns"));
    }
    if let Some(elapsed) = count("elapsed_ms") {
        line.push_str(&format!(" · {}s elapsed", elapsed / 1000));
    }
    // A call still running outranks the last event, which may be the finish of
    // another call that the same turn started.
    let running = activity.get("tool_in_flight").and_then(|running| {
        Some((
            running["call"].as_str()?,
            running["running_ms"].as_u64()? / 1000,
        ))
    });
    if let Some((call, seconds)) = running {
        line.push_str(&format!(" · tool running {seconds}s: {call}"));
    } else if let (Some(activity), Some(age)) =
        (text("last_activity"), count("last_activity_age_ms"))
    {
        line.push_str(&format!(" · {activity} {}s ago", age / 1000));
    }
    Some(line)
}

/// The recorded hold on this Cook's gate, shared by status and diagnose.
fn gate_admission_line(payload: &Value) -> Option<String> {
    string_value(payload, &["live_phase", "admission_wait_summary"])
        .map(|wait| format!("Gate admission: {wait}"))
        .or_else(|| {
            string_value(payload, &["live_phase", "last_progress"])
                .filter(|detail| detail.starts_with("gate queued="))
                .map(|detail| format!("Gate: {detail}"))
        })
}

fn attempt_timing_lines(payload: &Value) -> impl Iterator<Item = String> + '_ {
    payload["attempts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|attempt| {
            let timing: homeboy::agents::agent_task_service::CookAttemptTiming =
                serde_json::from_value(attempt.clone()).ok()?;
            timing.summary_line()
        })
}

fn render_diagnosis(payload: &Value) -> Option<String> {
    let summary = string_value(payload, &["summary"])?;
    let mut lines = vec![summary.to_string()];
    if payload["diagnosis_outcome"] == "cook_in_flight" {
        if let Some(phase) = string_value(payload, &["phase"]) {
            lines.push(format!("Phase: {phase}"));
        }
    }
    lines.extend(provider_activity_line(payload));
    lines.extend(continuation_deadline_line(payload));
    lines.extend(gate_admission_line(payload));
    lines.extend(attempt_timing_lines(payload));
    lines.extend(feedback_refusal_lines(payload));
    if let Some(class) = string_value(payload, &["root_cause", "class"]) {
        if !summary.contains(class) {
            lines.push(format!("Root cause: {class}"));
        }
    }
    if let Some(chain) = payload["causal_chain"]
        .as_array()
        .filter(|chain| !chain.is_empty())
    {
        const VISIBLE_STEPS: usize = 3;
        lines.push("Causal chain:".to_string());
        for step in chain.iter().take(VISIBLE_STEPS) {
            let task = step["task_id"].as_str().unwrap_or("unknown");
            let status = step["status"].as_str().unwrap_or("unknown");
            let detail = step["phase"]
                .as_str()
                .or(step["failure_classification"].as_str());
            lines.push(match detail {
                Some(detail) => format!("  {task}: {status} ({detail})"),
                None => format!("  {task}: {status}"),
            });
        }
        if chain.len() > VISIBLE_STEPS {
            lines.push(format!("  … {} more", chain.len() - VISIBLE_STEPS));
        }
    }
    if append_gate_environment_repair(&mut lines, payload) {
        return Some(lines.join("\n"));
    }
    // The agent's own next action is prose, not a command.
    if payload["next_action"]["command"].is_null() {
        if let Some(action) = string_value(payload, &["next_action", "description"])
            .filter(|action| !summary.contains(action))
        {
            lines.push(format!("Next: {action}"));
        }
    }
    for command in payload["next_commands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        lines.push(format!("Next: {command}"));
    }
    Some(lines.join("\n"))
}

fn append_gate_environment_repair(lines: &mut Vec<String>, payload: &Value) -> bool {
    let repair = &payload["gate_environment_repair"];
    let (Some(description), Some(after)) = (
        string_value(repair, &["description"]),
        string_value(repair, &["after_repair"]),
    ) else {
        return false;
    };
    lines.push(format!("Next: {description}"));
    lines.push(format!("After repair: {after}"));
    true
}

#[test]
fn repeated_gate_environment_repair_renders_before_regate() {
    let payload = serde_json::json!({
        "schema": "homeboy/control-plane-run/v1",
        "run": "cook-1",
        "state": "blocked",
        "summary": "Gate failed",
        "gate_environment_repair": {
            "description": "Repair the gate environment first: extension missing\nInstall it on Lab.",
            "after_repair": "homeboy agent-task recover cook-1 --regate",
        },
    });
    for kind in [
        AgentTaskSummaryKind::StatusLine,
        AgentTaskSummaryKind::Status,
        AgentTaskSummaryKind::Diagnose,
    ] {
        let summary = render_agent_task_summary(kind, &payload).unwrap();
        assert!(summary.contains("Next: Repair the gate environment first: extension missing\nInstall it on Lab.\nAfter repair: homeboy agent-task recover cook-1 --regate"), "{summary}");
    }
}

/// Render the excerpt and a full output retrieval command, when recorded.
pub(crate) fn gate_output_lines(gate: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(tail) = string_value(gate, &["output_tail"]) {
        lines.extend(tail.lines().map(|line| format!("    {line}")));
    }
    if let Some(command) = gate_output_command(gate) {
        lines.push(format!("    Full output: {command}"));
    }
    lines
}

/// The local gate log when Cook kept one, else the gate's artifact handle.
fn gate_output_command(gate: &Value) -> Option<String> {
    if let Some((run, id)) = string_value(gate, &["log_artifact"])
        .and_then(homeboy::core::artifact_ref::parse_artifact_uri)
    {
        return Some(super::runs::artifact_list::show_command(&run, &id));
    }
    let artifact = string_value(gate, &["artifact"])
        .filter(|artifact| homeboy::core::artifact_ref::parse_artifact_uri(artifact).is_some())?;
    Some(format!(
        "homeboy runs artifact get-handle {}",
        homeboy::core::error::posix_quote_arg(artifact)
    ))
}

/// The latest admitted recovery step and its recorded outcome (#18657): an
/// admitted `recover --regate` that already failed names its cause instead of
/// leaving the source attempt's original gate verdict as the only evidence.
fn recovery_step_lines(payload: &Value) -> Vec<String> {
    let Some(step) = payload.get("recovery_step").filter(|step| step.is_object()) else {
        return Vec::new();
    };
    let kind = string_value(step, &["step"]).unwrap_or("recovery");
    let state = string_value(step, &["state"]).unwrap_or("unknown");
    let job = string_value(step, &["job_id"])
        .map(|job| format!(" (job {job})"))
        .unwrap_or_default();
    let mut lines = vec![format!("Recovery step: {kind} {state}{job}")];
    // A queued step names the admission wait recorded for it (#20206).
    if let Some(message) = string_value(step, &["blocker", "message"]) {
        lines.push(format!("Recovery step {kind} {message}"));
    }
    if let Some(message) = string_value(step, &["failure", "message"]) {
        lines.push(format!(
            "Recovery step failure: {}",
            compact_status_text(message, 240)
        ));
    }
    lines
}

/// An admitted step that has not finished: running, or queued in admission.
fn recovery_step_in_flight(payload: &Value) -> bool {
    matches!(
        string_value(payload, &["recovery_step", "state"]),
        Some("in_flight" | "queued")
    )
}

/// The typed command the last failed recovery step named as its way forward
/// (an interrupted gate's `--reason` rerun, a base-red regate), which outranks
/// a re-derived next action (#20291).
pub(crate) fn failed_recovery_step_next_command(payload: &Value) -> Option<&str> {
    let step = payload.get("recovery_step")?;
    (string_value(step, &["state"]) == Some("failed"))
        .then(|| string_value(step, &["failure", "details", "next_command"]))
        .flatten()
        .filter(|command| !command.trim().is_empty())
}

/// #20291: a failed recovery step's typed next command (an interrupted
/// gate's `--reason` rerun) outranks the planner's bare `recover`.
#[test]
fn failed_recovery_step_next_command_outranks_projected_recovery() {
    let command = "homeboy agent-task recover cook --regate --reason '<TEXT>'";
    let mut payload = serde_json::json!({
        "state": "candidate_recoverable",
        "recovery": { "step": "regate", "command": "homeboy agent-task recover cook" },
        "recovery_step": {
            "step": "regate", "state": "failed",
            "failure": {
                "message": "rerunning interrupted gate execution requires --reason",
                "details": { "next_command": command }
            }
        }
    });
    assert_eq!(control_plane_next_action(&payload, "cook"), command);
    payload["recovery_step"]["state"] = serde_json::json!("superseded");
    assert_eq!(
        control_plane_next_action(&payload, "cook"),
        "homeboy agent-task recover cook"
    );
}

#[test]
fn status_summary_names_a_failed_recovery_step_and_its_cause() {
    let lines = recovery_step_lines(&serde_json::json!({
        "recovery_step": {
            "step": "regate", "state": "failed", "job_id": "job-1", "exit_code": 2,
            "failure": { "message": "target filesystem is below the configured free-space reserve" }
        }
    }));
    assert_eq!(lines[0], "Recovery step: regate failed (job job-1)");
    assert!(lines[1].contains("free-space reserve"), "{lines:?}");
}

#[test]
fn in_flight_recovery_step_points_next_at_watching_status() {
    let payload = serde_json::json!({
        "state": "candidate_recoverable",
        "recovery": { "step": "regate", "command": "homeboy agent-task recover run" },
        "recovery_step": { "step": "regate", "state": "in_flight", "job_id": "job-1" },
        "action_eligibility": { "actions": [{ "action": "recover", "availability": "available" }] }
    });
    assert_eq!(
        control_plane_next_action(&payload, "run"),
        "homeboy agent-task status run --watch"
    );
    assert_eq!(
        recovery_step_lines(&payload),
        vec!["Recovery step: regate in_flight (job job-1)".to_string()]
    );
}

/// #20206: a recovery step held by controller pressure reports `queued` with
/// its recorded admission wait, never "in flight", and next watches status.
#[test]
fn queued_recovery_step_held_by_pressure_reports_its_admission_wait() {
    let message = "queued: held by controller pressure (observed load 1.44/CPU ≥ budget 1.00/CPU)";
    let payload = serde_json::json!({
        "state": "candidate_recoverable",
        "recovery": { "step": "regate", "command": "homeboy agent-task recover run" },
        "recovery_step": {
            "step": "regate", "state": "queued", "job_id": "job-1",
            "blocker": { "reason": "pressure", "host": "controller", "message": message }
        },
    });
    let lines = recovery_step_lines(&payload);
    assert_eq!(
        lines,
        vec![
            "Recovery step: regate queued (job job-1)".to_string(),
            format!("Recovery step regate {message}"),
        ]
    );
    assert!(lines.iter().all(|line| !line.contains("in flight")));
    assert_eq!(
        control_plane_next_action(&payload, "run"),
        "homeboy agent-task status run --watch"
    );
}

/// The control-plane run projects a live driver verifying its candidate.
pub(crate) fn live_gate_verifying(payload: &Value) -> bool {
    string_value(payload, &["state"]) == Some("running")
        && string_value(payload, &["phase"])
            == Some(homeboy::agents::orchestration::LIVE_GATE_VERIFYING_PHASE)
}

#[cfg(test)]
mod status_run_fixtures;

#[cfg(test)]
#[test]
fn control_plane_next_action_follows_owner_recovery_and_eligibility() {
    let cases = [
        // A live publication watches the continuation owner's Cook.
        (
            serde_json::json!({
                "state": "running", "phase": "publishing", "mission": "cook-1",
                "owner": {"kind": "cook_continuation", "id": "123"},
                "candidate": {"state": "verification_pending"}
            }),
            "homeboy agent-task status cook-1 --watch",
        ),
        // Recovery guidance cannot override empty eligibility.
        (
            serde_json::json!({
                "state": "candidate_recoverable",
                "recovery": { "step": "regate", "command": "homeboy agent-task recover run" },
                "action_eligibility": { "actions": [] }
            }),
            "homeboy runs evidence run",
        ),
        // `recover` is not a control-plane action: with only indeterminate
        // actions the projected recovery step wins.
        (
            serde_json::json!({
                "state": "candidate_recoverable",
                "recovery": { "step": "regate", "command": "homeboy agent-task recover run" },
                "action_eligibility": { "actions": [
                    { "action": "promote", "availability": "indeterminate" },
                    { "action": "cancel", "availability": "unavailable" }
                ] }
            }),
            "homeboy agent-task recover run",
        ),
    ];
    for (payload, expected) in cases {
        assert_eq!(
            control_plane_next_action(&payload, "run"),
            expected,
            "{payload}"
        );
    }
}

pub(crate) fn control_plane_next_action(payload: &Value, run_id: &str) -> String {
    // Render the canonical projection's live-owner phase, never infer it from artifacts.
    if recovery_step_in_flight(payload) {
        return format!("homeboy agent-task status {run_id} --watch");
    }
    if let Some(command) = failed_recovery_step_next_command(payload) {
        return command.to_string();
    }
    if live_gate_verifying(payload)
        || (string_value(payload, &["state"]) == Some("running")
            && string_value(payload, &["owner", "kind"]) == Some("cook_continuation"))
    {
        let cook_id = string_value(payload, &["mission"]).unwrap_or(run_id);
        return format!("homeboy agent-task status {cook_id} --watch");
    }
    if string_value(payload, &["publication", "state"]).is_some_and(|state| {
        matches!(
            state,
            "review_ready" | "draft_published" | "succeeded_partial"
        )
    }) && string_value(payload, &["state"]) == Some("succeeded")
    {
        return string_value(payload, &["publication", "id"])
            .map(|identity| format!("review the published PR: {identity}"))
            .unwrap_or_else(|| format!("homeboy runs evidence {run_id}"));
    }
    if string_value(payload, &["blocker", "code"])
        .is_some_and(|code| code.starts_with("resource_guard.") || code.starts_with("outcome."))
    {
        if let Some(remedy) = string_value(payload, &["blocker", "reason"]) {
            return remedy.to_string();
        }
    }
    if string_value(payload, &["blocker", "retry", "disposition"])
        == Some("automatic_reconciliation_scheduled")
    {
        // The scheduled reconciliation runs on the local controller daemon.
        // When that daemon is down the wait can never be scheduled, so name
        // its recovery instead of recommending waiting (#16181).
        if payload.pointer("/blocker/daemon/admits_work") == Some(&Value::Bool(false)) {
            return "homeboy daemon recover".to_string();
        }
        return format!("homeboy agent-task status {run_id} --watch");
    }
    // A Cook's next step is the one `agent-task recover` performs, projected
    // from its durable state (#15925). A Cook with no step names `diagnose`,
    // which explains what is required; it is never re-decided here.
    // An incomplete agent review form names its operator remedy only when
    // the planner has no step of its own; the planner's step otherwise wins.
    if string_value(payload, &["blocker", "code"]) == Some("review_form.incomplete")
        && payload
            .get("recovery")
            .and_then(|recovery| string_value(recovery, &["step"]))
            .is_none_or(|step| step == "none")
    {
        if let Some(remedy) = string_value(payload, &["blocker", "reason"]) {
            return remedy.to_string();
        }
    }
    if let Some(recovery) = payload
        .get("recovery")
        .filter(|recovery| !recovery.is_null())
    {
        let command = string_value(recovery, &["command"]).unwrap_or_default();
        // The projection empties the eligibility report exactly when the
        // Cook's state makes no action legal, and then also projects step
        // `none`. A report with entries (available or indeterminate) never
        // overrides the planner's step: `recover` is not a control-plane
        // action, so "no action is available" does not mean "recover refuses".
        let legal_actions = payload
            .pointer("/action_eligibility/actions")
            .and_then(Value::as_array)
            .is_none_or(|actions| !actions.is_empty());
        if string_value(recovery, &["step"]) != Some("none") && legal_actions {
            return command.to_string();
        }
        if !legal_actions && command.contains("agent-task recover ") {
            return format!("homeboy runs evidence {run_id}");
        }
        let watching = matches!(
            string_value(payload, &["state"]),
            Some("running" | "queued")
        );
        return if watching {
            format!("homeboy agent-task status {run_id} --watch")
        } else {
            command.to_string()
        };
    }
    if string_value(payload, &["owner", "kind"]) == Some("runner") {
        let runner_id = string_value(payload, &["owner", "id"]);
        if string_value(payload, &["state"]) == Some("running") {
            return format!("homeboy agent-task status {run_id} --watch");
        }
        if string_value(payload, &["state"]) == Some("queued")
            && string_value(payload, &["phase"]) == Some("retry")
        {
            if let Some(runner_id) = runner_id {
                return format!("homeboy --runner {runner_id} agent-task run {run_id}");
            }
        }
    }
    const PREFERRED: [&str; 4] = ["reconcile", "resume", "retry", "review"];
    let Some(actions) = payload
        .pointer("/action_eligibility/actions")
        .and_then(Value::as_array)
    else {
        return format!("homeboy runs evidence {run_id}");
    };
    for name in PREFERRED {
        if actions.iter().any(|action| {
            action.get("action").and_then(Value::as_str) == Some(name)
                && action.get("availability").and_then(Value::as_str) == Some("available")
                && !action
                    .get("required_inputs")
                    .and_then(Value::as_array)
                    .is_some_and(|inputs| !inputs.is_empty())
        }) {
            let command = if name == "resume" { "recover" } else { name };
            return format!("homeboy agent-task {command} {run_id}");
        }
    }
    format!("homeboy runs evidence {run_id}")
}

fn render_logs_summary(payload: &Value) -> Option<String> {
    if string_value(payload, &["schema"])? != "homeboy/control-plane-event-page/v1" {
        return None;
    }
    let run_id = string_value(payload, &["run"])?;
    let event_count = array_len(payload, &["events"]).unwrap_or(0);
    let mut lines = vec![
        "Agent task logs".to_string(),
        format!("Run: {run_id}"),
        format!("Events: {event_count}"),
    ];
    if let Some(diagnostic) = first_actionable_diagnostic(payload) {
        lines.push(format!("Diagnostic: {diagnostic}"));
    }
    if let Some(cursor) = string_value(payload, &["next_cursor"]) {
        use homeboy::core::error::posix_quote_arg;
        lines.push(format!(
            "{}: homeboy runs logs {} --cursor {}",
            if payload["has_more"] == true {
                "Next page"
            } else {
                "Resume"
            },
            posix_quote_arg(run_id),
            posix_quote_arg(cursor),
        ));
    }
    lines.push("Use --from-start for the oldest retained events and --include-heartbeats to see heartbeats.".to_string());
    Some(finish(lines))
}

fn render_review_summary(payload: &Value) -> Option<String> {
    let run_id = string_value(payload, &["run_id"]).or_else(|| string_value(payload, &["run"]))?;
    let state = string_value(payload, &["state"])
        .or_else(|| string_value(payload, &["resource", "state"]))
        .unwrap_or("unknown");
    let summary = value_at(payload, &["aggregate_review", "summary"]);
    let raw_apply_candidates = summary
        .and_then(|_| {
            usize_value(
                payload,
                &["aggregate_review", "summary", "apply_candidates"],
            )
        })
        .unwrap_or(0);
    let failed = summary
        .and_then(|_| usize_value(payload, &["aggregate_review", "summary", "failed"]))
        .unwrap_or(0);
    let mut metrics = code_production_metrics(payload);
    let candidate_diff = payload
        .get("candidate_diff")
        .filter(|diff| diff.is_object());
    if let Some(diff) = candidate_diff {
        metrics.diff_bytes = diff["diff_bytes"].as_u64().unwrap_or_default();
        metrics.changed_files = usize_value(diff, &["changed_files"]).unwrap_or_default();
        metrics.changed_files_unknown_patches = usize::from(diff["changed_files"].is_null());
    }
    let promotable = matches!(
        metrics.candidate_state,
        CandidateState::ApplyReady | CandidateState::PatchAvailable
    );
    let patch = promotable
        .then(|| string_value(payload, &["promotion_candidates", "0", "artifact_id"]))
        .flatten();
    let patch_path = patch.and_then(|artifact_id| artifact_path(payload, artifact_id));
    let next = first_string(payload, &["next_actions"]);
    let command = promotable
        .then(|| command_line(payload, &["promotion_candidates", "0", "command"]))
        .flatten();

    let target_applied = payload
        .pointer("/execution_states/promotion/patch_promoted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verified = payload
        .pointer("/execution_states/promotion/verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let outcome = if metrics.candidate_state == CandidateState::Finalized {
        "pull request finalized"
    } else if target_applied && verified {
        "patch promoted and verified"
    } else if target_applied {
        "patch promoted"
    } else if promotable || metrics.non_empty_patches > 0 {
        "patch produced, not promoted"
    } else if raw_apply_candidates > 0 {
        "no-op: patch artifacts produced but empty"
    } else if failed > 0 || state == "failed" || state == "partial_failure" {
        "failed or partial failure"
    } else {
        "no patch candidates"
    };

    let mut lines = vec![
        "Agent task review".to_string(),
        format!("Run: {run_id}"),
        format!("Status: {state}"),
        format!("Outcome: {outcome}"),
    ];
    let mut production = code_production_lines(&metrics);
    if candidate_diff.is_some_and(|diff| diff["diff_bytes"].is_null()) {
        production[3] = "Diff bytes: unknown".to_string();
    }
    lines.extend(production);
    if let Some(line) = target_application_line(payload) {
        lines.push(line);
    }
    if let Some(diagnostic) = first_actionable_diagnostic(payload) {
        lines.push(format!("Diagnostic: {diagnostic}"));
    }
    lines.extend(recorded_gate_and_hydration_lines(payload));
    lines.extend(review_form_lines(payload));
    if let Some(patch_path) = patch_path {
        lines.push(format!("Patch: {patch_path}"));
    } else if let Some(patch) = patch {
        lines.push(format!("Patch: {patch}"));
    }
    if let Some(command) = command {
        lines.push(format!("Next: {command}"));
    } else if let Some(next) = next {
        lines.push(format!("Next: {next}"));
    }
    Some(finish(lines))
}

/// The agent's verdict from the latest attempt's review form. The incomplete
/// reason is the agent's own account of the run, so it is shown in full.
fn review_form_lines(payload: &Value) -> Vec<String> {
    let Some(form) = value_at(payload, &["review_form"])
        .or_else(|| value_at(payload, &["evidence", "review_form"]))
    else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if let Some(completion) = string_value(form, &["completion"]) {
        lines.push(format!("Agent verdict: {completion}"));
    }
    if let Some(reason) =
        string_value(form, &["incomplete_reason"]).filter(|reason| !reason.trim().is_empty())
    {
        lines.push(format!("Incomplete reason: {reason}"));
    }
    lines
}

fn target_application_line(payload: &Value) -> Option<String> {
    let promotion = value_at(payload, &["execution_states", "promotion"])?;
    let target = string_value(promotion, &["target", "worktree"]).unwrap_or("not declared");
    let target_state = string_value(promotion, &["target", "state"]).unwrap_or("not_applied");
    let fingerprint = promotion
        .pointer("/target/candidate_fingerprint_matches")
        .and_then(Value::as_bool)
        .map(|matches| if matches { "matches" } else { "does not match" })
        .unwrap_or("unknown");
    let verification = promotion
        .get("verified")
        .and_then(Value::as_bool)
        .or_else(|| {
            (string_value(promotion, &["verification_phase"]) == Some("pre_apply")).then_some(false)
        })
        .map(|verified| if verified { "verified" } else { "not verified" })
        .unwrap_or("unknown");
    Some(format!(
        "Target application: {target_state} (worktree: {target}; candidate fingerprint: {fingerprint}; verification: {verification})"
    ))
}

fn first_actionable_diagnostic(payload: &Value) -> Option<&str> {
    string_value(payload, &["diagnostic_summary", "message"])
        .or_else(|| first_diagnostic_message(payload, &["aggregate", "outcomes"]))
        .or_else(|| first_diagnostic_message(payload, &["aggregate_review", "tasks"]))
}

fn first_diagnostic_message<'a>(payload: &'a Value, path: &[&str]) -> Option<&'a str> {
    value_at(payload, path)?
        .as_array()?
        .iter()
        .find_map(|item| {
            value_at(item, &["diagnostics"])?
                .as_array()?
                .iter()
                .find_map(|diagnostic| string_value(diagnostic, &["message"]))
        })
}

fn aggregate_outcome_count(payload: &Value) -> Option<usize> {
    array_len(payload, &["aggregate", "outcomes"])
        .or_else(|| usize_value(payload, &["durable_candidate", "outcome_count"]))
}

fn aggregate_artifact_count(payload: &Value) -> usize {
    value_at(payload, &["aggregate", "outcomes"])
        .and_then(Value::as_array)
        .map(|outcomes| {
            outcomes
                .iter()
                .map(|outcome| array_len(outcome, &["artifacts"]).unwrap_or(0))
                .sum()
        })
        .unwrap_or_else(|| array_len(payload, &["artifact_refs"]).unwrap_or(0))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CodeProductionMetrics {
    non_empty_patches: usize,
    empty_patches: usize,
    unknown_size_patches: usize,
    diff_bytes: u64,
    changed_files: usize,
    /// Number of non-empty patches whose changed-file count could not be
    /// determined (no metadata and the patch content was unavailable or
    /// unparseable). Used to render `unknown` instead of a misleading verified
    /// zero (#9742).
    changed_files_unknown_patches: usize,
    candidate_state: CandidateState,
    candidate_scan_degraded: bool,
}

fn code_production_lines(metrics: &CodeProductionMetrics) -> Vec<String> {
    let patch_candidates = if metrics.unknown_size_patches > 0 {
        format!(
            "Patch candidates: {} non-empty / {} empty / {} unknown",
            metrics.non_empty_patches, metrics.empty_patches, metrics.unknown_size_patches
        )
    } else {
        format!(
            "Patch candidates: {} non-empty / {} empty",
            metrics.non_empty_patches, metrics.empty_patches
        )
    };
    // Distinguish an authoritative zero from an unknown count: if any non-empty
    // patch's change set could not be parsed, mark the total unknown rather than
    // claiming zero changed files for a substantive patch.
    let changed_files = if metrics.changed_files_unknown_patches > 0 {
        if metrics.changed_files > 0 {
            format!("Changed files: {} (+unknown)", metrics.changed_files)
        } else {
            "Changed files: unknown".to_string()
        }
    } else {
        format!("Changed files: {}", metrics.changed_files)
    };
    vec![
        patch_candidates,
        format!("Candidate state: {}", metrics.candidate_state.as_str()),
        changed_files,
        format!("Diff bytes: {}", metrics.diff_bytes),
    ]
}

fn code_production_metrics(payload: &Value) -> CodeProductionMetrics {
    let mut metrics = CodeProductionMetrics::default();
    let canonical = classify_candidates(payload);
    if let Some(patch) = selected_candidate_patch(payload) {
        match patch.size_bytes {
            Some(size) if size > 0 => {
                metrics.non_empty_patches = 1;
                metrics.diff_bytes = size;
                match patch.changed_files {
                    Some(count) => metrics.changed_files = count,
                    None => metrics.changed_files_unknown_patches = 1,
                }
            }
            Some(_) => metrics.empty_patches = 1,
            None => metrics.unknown_size_patches = 1,
        }
        metrics.candidate_state = canonical.state();
        metrics.candidate_scan_degraded = canonical.is_degraded();
        return metrics;
    }
    metrics.non_empty_patches = canonical.available;
    metrics.empty_patches = canonical.empty;
    metrics.diff_bytes = canonical.diff_bytes;
    metrics.changed_files = canonical.changed_files;
    metrics.changed_files_unknown_patches = canonical.changed_files_unknown_patches;
    metrics.unknown_size_patches = canonical.unknown
        + canonical.missing
        + canonical.unreadable
        + canonical.conflicting
        + canonical.retained_only;
    metrics.candidate_state = canonical.state();
    metrics.candidate_scan_degraded = canonical.is_degraded();
    metrics
}

struct PatchArtifact {
    size_bytes: Option<u64>,
    /// `Some(n)` when the changed-file count is known (from metadata or by
    /// parsing the patch content); `None` when it could not be determined.
    changed_files: Option<usize>,
}

fn selected_candidate_patch(payload: &Value) -> Option<PatchArtifact> {
    let candidate = payload.get("selected_candidate")?;
    let artifact = candidate.get("artifact")?;
    let changed_files = candidate
        .get("changed_files")
        .and_then(Value::as_array)
        .map(Vec::len)
        .or_else(|| {
            artifact
                .pointer("/metadata/changed_files")
                .and_then(Value::as_array)
                .map(Vec::len)
        })
        .or_else(|| {
            artifact
                .pointer("/metadata/changed_file_count")
                .and_then(Value::as_u64)
                .and_then(|count| usize::try_from(count).ok())
        });
    Some(PatchArtifact {
        size_bytes: candidate
            .get("size_bytes")
            .and_then(Value::as_u64)
            .or_else(|| u64_value(artifact, &["size_bytes"])),
        changed_files,
    })
}

/// A run whose lifecycle state is `succeeded` but that produced zero promotion
/// candidates did not actually patch anything. Surface that honestly as
/// `no_patch_produced` instead of advertising success (#4610).
fn effective_run_state(
    raw_state: &str,
    tasks_attempted: usize,
    candidate_state: CandidateState,
    candidate_scan_degraded: bool,
) -> &str {
    if raw_state == "succeeded"
        && candidate_state == CandidateState::Unknown
        && candidate_scan_degraded
    {
        "unknown"
    } else if raw_state == "succeeded" && tasks_attempted > 0 && !candidate_state.is_available() {
        "no_patch_produced"
    } else {
        raw_state
    }
}

fn first_string<'a>(payload: &'a Value, path: &[&str]) -> Option<&'a str> {
    value_at(payload, path)?.as_array()?.first()?.as_str()
}

fn command_line(payload: &Value, path: &[&str]) -> Option<String> {
    let command = value_at(payload, path)?.as_array()?;
    let parts: Vec<_> = command.iter().filter_map(Value::as_str).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn artifact_path<'a>(payload: &'a Value, artifact_id: &str) -> Option<&'a str> {
    value_at(payload, &["aggregate_review", "artifact_inventory"])?
        .as_array()?
        .iter()
        .find(|artifact| string_value(artifact, &["artifact_id"]) == Some(artifact_id))
        .and_then(|artifact| string_value(artifact, &["path"]))
}

fn finish(lines: Vec<String>) -> String {
    let mut output = lines.join("\n");
    output.push('\n');
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An admission-pending Cook renders the same state and phase in
    /// the human summary and the JSON envelope; neither reports `succeeded`.
    #[test]
    fn admission_pending_cook_renders_the_same_state_in_human_and_json() {
        use crate::commands::utils::response::{
            cli_response_for_json_result_for_identity, CommandIdentity,
        };
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "agent-task-1",
            "state": "running",
            "phase": "admission",
            "gates": [],
            "blocker": {
                "code": "pressure",
                "state": "waiting",
                "message": "runner homeboy-lab: pressure; waiting since 2026-11-20T00:00:00Z",
            },
        });

        let human = render_status_summary(&payload).expect("human summary");
        assert!(human.starts_with("Agent task running\n"), "{human}");
        assert!(human.contains("Phase: admission"), "{human}");
        assert!(
            human.contains("Blocker: runner homeboy-lab: pressure"),
            "{human}"
        );

        let envelope = serde_json::to_value(cli_response_for_json_result_for_identity(
            &Ok(payload),
            0,
            &CommandIdentity::with_operation("agent-task", "status"),
            None,
        ))
        .expect("serialize envelope");
        assert_eq!(envelope["status"], "running");
        assert_eq!(envelope["subject_state"], "running");
        assert_eq!(envelope["data"]["phase"], "admission");
        assert_ne!(envelope["status"], "succeeded");
    }

    fn queued_status(daemon: Option<Value>) -> Value {
        let mut blocker = json!({
            "reason": "queued: admitted to homeboy-lab; waiting for execution scheduling",
            "retry": {
                "disposition": "automatic_reconciliation_scheduled",
                "next_attempt_at": "2026-10-19T22:40:00Z"
            }
        });
        if let Some(daemon) = daemon {
            blocker["daemon"] = daemon;
        }
        json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "agent-task-1",
            "state": "running",
            "blocker": blocker,
        })
    }

    #[test]
    fn queued_status_waits_unless_the_daemon_cannot_admit_work() {
        let dead = queued_status(Some(json!({
            "admits_work": false,
            "summary": "no daemon lease is recorded and the daemon API is unreachable"
        })));
        let summary =
            render_agent_task_summary(AgentTaskSummaryKind::Status, &dead).expect("status summary");
        assert!(!summary.contains("waiting is recommended"), "{summary}");
        assert!(
            summary.contains("Daemon: no daemon lease is recorded"),
            "{summary}"
        );
        assert!(
            summary.contains("Next: homeboy daemon recover"),
            "{summary}"
        );

        for daemon in [
            None,
            Some(json!({ "admits_work": true, "summary": "live" })),
        ] {
            let payload = queued_status(daemon);
            let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload)
                .expect("status summary");
            assert!(summary.contains("waiting is recommended"), "{summary}");
            assert!(
                summary.contains("Next: homeboy agent-task status agent-task-1 --watch"),
                "{summary}"
            );
        }
    }

    #[test]
    fn projected_adopt_recovery_is_the_next_action() {
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "agent-task-1-attempt-3",
            "mission": "agent-task-1",
            "state": "partial_failure",
            "candidate": { "state": "no_changes" },
            "recovery": {
                "cook_id": "agent-task-1",
                "run": "agent-task-1-attempt-3",
                "step": "adopt",
                "candidate_ref": "abc123",
                "command": "homeboy agent-task recover agent-task-1 --candidate-ref abc123"
            }
        });
        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload)
            .expect("status summary");
        assert!(
            summary
                .contains("Next: homeboy agent-task recover agent-task-1 --candidate-ref abc123"),
            "{summary}"
        );
    }

    #[test]
    fn cook_preview_summary_renders_the_terminal_preview_payload() {
        let mut payload = json!({
            "schema": "homeboy/agent-task-cook-preview/v1",
            "resolved": {
                "placement": { "requested": "local" },
                "provider": { "backend": "fixture", "model": "test-model" },
                "workspace": { "path": "/tmp/worktree" },
                "gates": { "public": 1, "private": 2 },
            },
            "replay_argv": ["homeboy", "agent-task", "cook", "--backend", "fixture"],
        });

        assert_eq!(
            render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload),
            Some("Cook preview\nPlacement: local\nProvider: fixture\nModel: test-model\nDestination: /tmp/worktree\nGates: 1 public, 2 private\nReplay: homeboy agent-task cook --backend fixture\n".to_string())
        );

        payload["resolved"]["placement"]["materialization_estimate"] = json!({
            "transfer": "unknown",
            "estimated_bytes": null,
            "estimated_seconds": null,
            "reason": "runner_inventory_unavailable: fixture probe failed",
        });
        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();
        assert!(summary.contains(
            "Lab materialization: transfer size unknown (runner_inventory_unavailable: fixture probe failed)"
        ));
    }

    #[test]
    fn cook_preview_summary_names_a_fresh_branch_with_pr_context_route() {
        let payload = json!({
            "schema": "homeboy/agent-task-cook-preview/v1",
            "resolved": {
                "placement": { "requested": "local" },
                "workspace": { "path": "/tmp/worktree" },
                "issue_resolution": {
                    "route": "fresh_branch_pr_context",
                    "pr_url": "https://github.com/example/repo/pull/7",
                },
            },
            "replay_argv": ["homeboy"],
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload)
            .expect("cook preview summary");
        assert!(
            summary.contains(
                "Destination: /tmp/worktree\nRoute: fresh branch, PR as context (https://github.com/example/repo/pull/7)\n"
            ),
            "{summary}"
        );
    }

    #[test]
    fn cook_preview_summary_names_the_effective_gate_limits() {
        let payload = json!({
            "schema": "homeboy/agent-task-cook-preview/v1",
            "resolved": {
                "placement": { "requested": "lab" },
                "provider": { "backend": "fixture", "model": "test-model" },
                "workspace": { "path": "/tmp/worktree" },
                "gates": {
                    "public": 1,
                    "private": 0,
                    "timeout_seconds": 900,
                    "no_progress_timeout_seconds": 300,
                },
            },
            "replay_argv": ["homeboy", "agent-task", "cook"],
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(
            summary.contains("Gates: 1 public, 0 private\nGate limits: 900s per gate, no-progress limit 300s\nReplay:"),
            "{summary}"
        );
    }

    #[test]
    fn cook_preview_summary_exposes_deferred_exact_gate_without_private_details() {
        let payload = json!({
            "schema": "homeboy/agent-task-cook-preview/v1",
            "resolved": {
                "placement": { "requested": "local" },
                "provider": { "backend": "fixture", "model": "test-model" },
                "workspace": { "path": "/tmp/worktree" },
                "gates": { "public": 1, "private": 1 },
                "gate_contract_validation": {
                    "schema": "homeboy/cook-preview-gate-validation/v1",
                    "deferred_public": [{
                        "kind": "cargo",
                        "status": "selection_deferred",
                        "filter_interpretation": "exact",
                        "filter": "commands::agent_task::gate_contract::tests::preview_validates_cargo_shape_without_compiling_the_workspace",
                        "validation": "test_inventory_unavailable_without_build"
                    }],
                    "deferred_private_count": 1
                }
            },
            "replay_argv": ["homeboy", "agent-task", "cook", "--backend", "fixture"],
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload)
            .expect("cook preview summary");
        assert!(summary.contains(
            "Gate selection deferred: cargo filter `commands::agent_task::gate_contract::tests::preview_validates_cargo_shape_without_compiling_the_workspace` (exact) — test inventory unavailable without building test binaries"
        ));
        assert!(summary.contains("Private gate selections deferred: 1 (details withheld)"));
        assert!(!summary.contains("private-command-secret"));
    }

    /// Preview must report the *resolved* placement, not the
    /// operator's request, and must name why they diverge when a Lab-desiring
    /// request degrades to local execution.
    #[test]
    fn cook_preview_summary_reports_resolved_placement_and_fallback_reason() {
        let payload = json!({
            "schema": "homeboy/agent-task-cook-preview/v1",
            "resolved": {
                "placement": {
                    "requested": "auto",
                    "selected": "local",
                    "fallback_reason": "no Lab runner is configured",
                },
                "provider": { "backend": "fixture", "model": "test-model" },
                "workspace": { "path": "/tmp/worktree" },
                "gates": { "public": 1, "private": 2 },
            },
            "replay_argv": ["homeboy", "agent-task", "cook", "--backend", "fixture"],
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload)
            .expect("cook preview summary");

        assert!(
            summary.starts_with(
                "Cook preview\nPlacement: local  (requested: auto — no Lab runner is configured)\n"
            ),
            "summary did not report the resolved placement and fallback reason: {summary}"
        );
    }

    #[test]
    fn cook_preview_summary_names_unchecked_admission_instead_of_an_unqualified_plan() {
        let payload = json!({
            "schema": "homeboy/agent-task-cook-preview/v1",
            "resolved": {
                "placement": {
                    "requested": "auto",
                    "selected": "lab",
                    "selected_runner": "homeboy-lab",
                    "admission": {
                        "schema": "homeboy/cook-preview-placement-admission/v1",
                        "state": "indeterminate",
                        "reason": "static inputs only; admission not checked",
                    },
                },
                "provider": { "backend": "fixture", "model": "test-model" },
                "workspace": { "path": "/tmp/worktree" },
                "gates": { "public": 1, "private": 0 },
            },
            "replay_argv": ["homeboy", "agent-task", "cook", "--backend", "fixture"],
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload)
            .expect("cook preview summary");
        assert!(
            summary.contains("static inputs only; admission not checked"),
            "unchecked admission must be explicit in stdout: {summary}"
        );
        assert!(!summary.contains("Blocked:"), "{summary}");
    }

    #[test]
    fn cook_preview_summary_reports_admission_blocker_and_recovery_action() {
        let payload = json!({
            "schema": "homeboy/agent-task-cook-preview/v1",
            "resolved": {
                "placement": {
                    "requested": "auto",
                    "selected": "lab",
                    "selected_runner": "homeboy-lab",
                    "admission": {
                        "schema": "homeboy/cook-preview-placement-admission/v1",
                        "state": "blocked",
                        "remaining_blocker": "daemon_compatibility",
                        "next_action": "homeboy runner status homeboy-lab --full",
                    },
                },
                "provider": { "backend": "fixture", "model": "test-model" },
                "workspace": { "path": "/tmp/worktree" },
                "gates": { "public": 1, "private": 0 },
            },
            "failure": {
                "message": "daemon_compatibility",
                "next_action": "homeboy runner status homeboy-lab --full",
            },
            "replay_argv": ["homeboy", "agent-task", "cook", "--backend", "fixture"],
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload)
            .expect("cook preview summary");
        assert!(
            summary.contains("Blocked: daemon_compatibility"),
            "blocked admission must lead the operator-facing plan: {summary}"
        );
        assert!(
            summary.contains("Next: homeboy runner status homeboy-lab --full"),
            "recovery action must match runner status: {summary}"
        );
    }

    #[test]
    fn providers_summary_presents_selection_without_calling_it_blocked() {
        let payload = json!({
            "providers": [{ "backend": "alpha" }, { "backend": "zeta" }],
            "operator_summary": {
                "state": "selection_required",
                "selection_choices": [
                    { "backend": "alpha", "command": "homeboy agent-task providers --backend alpha --validate-readiness" },
                    { "backend": "zeta", "command": "homeboy agent-task providers --backend zeta --validate-readiness" }
                ],
                "next_action": "homeboy agent-task providers --backend alpha --validate-readiness"
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Providers, &payload)
            .expect("providers summary");

        assert_eq!(
            summary,
            "Agent task providers\nStatus: selection_required\nProviders shown: 2\nChoose backend: alpha, zeta\nNext: homeboy agent-task providers --backend alpha --validate-readiness"
        );
    }

    #[test]
    fn providers_summary_lists_route_and_pooled_account_capacity() {
        let payload = json!({
            "providers": [
                {
                    "id": "pi.agent-task-executor",
                    "dispatchability": { "capacity": {
                        "state": "known", "remaining": 91, "limit": 100, "unit": "percent",
                        "reset_at": "2026-09-24T15:50:00+00:00",
                        "accounts": [
                            { "account": "plan-a", "state": "exhausted", "remaining": 0, "reset_at": "2026-09-25T03:00:00+00:00" },
                            { "account": "plan-b", "state": "available", "remaining": 91, "reset_at": "2026-09-24T15:50:00+00:00" },
                            { "account": "old-login", "state": "credential_expired" }
                        ]
                    } }
                },
                { "id": "silent", "dispatchability": { "capacity": { "state": "unknown", "reason": "not reported" } } }
            ],
            "operator_summary": { "state": "ready" }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Providers, &payload)
            .expect("providers summary");

        assert_eq!(
            summary,
            [
                "Agent task providers",
                "Status: ready",
                "Providers shown: 2",
                "Capacity pi.agent-task-executor: 91% remaining, resets 2026-09-24T15:50:00+00:00",
                "  plan-a: exhausted, resets 2026-09-25T03:00:00+00:00",
                "  plan-b: available, 91% remaining, resets 2026-09-24T15:50:00+00:00",
                "  old-login: credential_expired",
            ]
            .join("\n")
        );
    }

    #[test]
    fn cook_summary_leads_with_run_status_and_review_next_step() {
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "patch_available", "counts": {"patch_available": 1}, "diff_bytes": 128, "changed_files": 0, "changed_files_unknown_patches": 1},
            "run_id": "homeboy-4345",
            "state": "succeeded",
            "task_count": 1,
            "aggregate": {
                "outcomes": [{
                    "task_id": "homeboy-4345",
                    "artifacts": [{ "id": "patch", "kind": "patch", "path": "/tmp/patch.diff", "size_bytes": 128 }]
                }]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert_eq!(summary.lines().next(), Some("homeboy-4345"));
        assert!(summary
            .starts_with("homeboy-4345\nAgent task cook\nRun: homeboy-4345\nStatus: succeeded"));
        assert!(summary.contains("Tasks planned: 1\n"));
        assert!(summary.contains("Tasks attempted: 1\n"));
        assert!(summary.contains("Patch candidates: 1 non-empty / 0 empty\n"));
        assert!(summary.contains("Diff bytes: 128\n"));
        assert!(summary.contains("First artifact: /tmp/patch.diff\n"));
        assert!(summary.contains("Next: homeboy agent-task review homeboy-4345\n"));
        assert!(!summary.contains("{\n"));
    }

    /// One bounded line per provider route the run skipped as unready
    /// before dispatch, so a credentials-dead primary is operator-visible.
    #[test]
    fn cook_summary_names_each_skipped_provider_route() {
        let payload = json!({
            "run_id": "skipped-route-run",
            "state": "succeeded",
            "task_count": 1,
            "provider_route_notes": [
                "Ran on openai/gpt-6-luna; anthropic/claude-sonnet-5-5 skipped: credentials_unusable (Refresh the configured provider credentials, then retry.)",
                "xai/grok-4.7 skipped: usage_capped (Wait for the provider usage cap to reset.)"
            ]
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload);

        let summary = summary.expect("cook summary renders");
        assert!(
            summary.contains("Ran on openai/gpt-6-luna; anthropic/claude-sonnet-5-5 skipped: credentials_unusable (Refresh the configured provider credentials, then retry.)\n"),
            "{summary}"
        );
        assert!(
            summary.contains("xai/grok-4.7 skipped: usage_capped"),
            "{summary}"
        );

        // A report without route notes renders unchanged (no empty block).
        let plain = render_agent_task_summary(
            AgentTaskSummaryKind::Cook,
            &json!({
                "run_id": "plain-run",
                "state": "succeeded",
                "task_count": 1,
            }),
        )
        .expect("plain summary");
        assert!(
            !plain.contains("skipped:"),
            "no route notes must not invent a skip line: {plain}"
        );
    }

    #[test]
    fn cook_summary_marks_authoritative_candidate_counts_unavailable() {
        let payload = json!({
            "run_id": "candidate-read-unavailable",
            "status": "candidate_recoverable",
            "durable_candidate": {
                "status": "unavailable",
                "reason": "the authoritative observation has no aggregate"
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(
            summary.contains("Tasks planned: unavailable\n"),
            "{summary}"
        );
        assert!(
            summary.contains("Tasks attempted: unavailable\n"),
            "{summary}"
        );
        assert!(summary.contains("Artifacts: unavailable\n"), "{summary}");
        assert!(summary.contains(
            "Candidate evidence: unavailable (the authoritative observation has no aggregate)\n"
        ));
        assert!(!summary.contains("Candidate state: unknown"), "{summary}");
    }

    #[test]
    fn cook_summary_prefers_durable_provider_executions_over_outcomes() {
        let payload = json!({
            "run_id": "candidate-after-retries",
            "status": "candidate_recoverable",
            "durable_candidate": {
                "status": "available",
                "outcome_count": 1,
                "provider_execution_count": 3,
                "canonical_candidate": {
                    "schema": "homeboy/agent-task-candidate/v1",
                    "state": "patch_available",
                    "provider_executions": 3,
                    "counts": { "patch_available": 1 },
                    "scan": {}
                }
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(summary.contains("Tasks attempted: 3\n"), "{summary}");
    }

    #[test]
    fn cook_summary_leads_with_provider_primary_failure_and_one_exact_action() {
        let payload = json!({
            "run_id": "agent-task-provider-failure",
            "state": "failed",
            "task_count": 1,
            "primary_failure": {
                "schema": "homeboy/agent-task-cook-primary-failure/v1",
                "provider_id": "dmc",
                "operation": "resolve",
                "phase": "transport_dispatcher_prepare",
                "exit_code": 1,
                "stderr_excerpt": "DMC standalone identity does not provide tracker ownership.",
                "evidence_ref": "homeboy://agent-task/run/agent-task-provider-failure/status",
                "next_action": {
                    "action": "diagnose",
                    "command": "homeboy agent-task diagnose agent-task-provider-failure --full"
                }
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(summary.starts_with(
            "agent-task-provider-failure\nAgent task cook\nPrimary failure: provider dmc resolve failed during transport_dispatcher_prepare (exit 1)\nProvider stderr: DMC standalone identity does not provide tracker ownership.\nNext: homeboy agent-task diagnose agent-task-provider-failure --full\nRun: agent-task-provider-failure"
        ));
        assert_eq!(summary.matches("Next:").count(), 1);

        let mut empty_stderr = payload;
        empty_stderr["primary_failure"]["stderr_excerpt"] = json!("");
        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &empty_stderr).unwrap();
        assert!(summary.contains("Provider stderr: (empty)\n"), "{summary}");
    }

    #[test]
    fn cook_summary_reports_no_patch_produced_when_all_cells_are_empty() {
        // Three succeeded cells, but every patch artifact is 0 bytes. The
        // summary must not advertise success.
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "empty", "counts": {"empty": 3}, "diff_bytes": 0, "changed_files": 0, "changed_files_unknown_patches": 0},
            "run_id": "agent-task-abe47e4d",
            "state": "succeeded",
            "task_count": 3,
            "aggregate_review": {
                "summary": { "apply_candidates": 0 }
            },
            "aggregate": {
                "outcomes": [
                    { "task_id": "cell-1", "artifacts": [{ "id": "patch", "kind": "patch", "path": "/tmp/patch.diff", "size_bytes": 0 }] },
                    { "task_id": "cell-2", "artifacts": [{ "id": "patch", "kind": "patch", "path": "/tmp/patch.diff", "size_bytes": 0 }] },
                    { "task_id": "cell-3", "artifacts": [{ "id": "patch", "kind": "patch", "path": "/tmp/patch.diff", "size_bytes": 0 }] }
                ]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(summary.contains("Status: no_patch_produced\n"));
        assert!(summary.contains("Patch candidates: 0 non-empty / 3 empty\n"));
        assert!(summary.contains("Next: homeboy runs logs agent-task-abe47e4d\n"));
        assert!(!summary.contains("Next: homeboy agent-task review"));
    }

    #[test]
    fn cook_summary_renders_replayable_promotion_and_unavailable_remediation() {
        let replayable = json!({
            "run_id": "cook-timeout-attempt-1",
            "state": "candidate_recoverable",
            "promotion_replay": {
                "available": true,
                "command": "homeboy agent-task promote cook-timeout-attempt-1 --dry-run"
            }
        });
        let replayable = render_agent_task_summary(AgentTaskSummaryKind::Cook, &replayable)
            .expect("replayable Cook summary");
        assert!(replayable
            .contains("Next: homeboy agent-task promote cook-timeout-attempt-1 --dry-run\n"));

        let unavailable = json!({
            "run_id": "cook-timeout-attempt-1",
            "state": "candidate_recoverable",
            "promotion_replay": {
                "available": false,
                "reason": "aggregate key agent_task_aggregate is missing",
                "remediation": "restore the run aggregate or executor evidence"
            }
        });
        let unavailable = render_agent_task_summary(AgentTaskSummaryKind::Cook, &unavailable)
            .expect("unavailable Cook summary");
        assert!(unavailable
            .contains("Promotion unavailable: aggregate key agent_task_aggregate is missing\n"));
        assert!(
            unavailable.contains("Remediation: restore the run aggregate or executor evidence\n")
        );
        assert!(!unavailable.contains("Next: homeboy runs logs"));
    }

    #[test]
    fn cook_summary_keeps_a_canonical_candidate_after_an_empty_retry() {
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "patch_available", "counts": {"patch_available": 1}, "diff_bytes": 32318, "changed_files": 0, "changed_files_unknown_patches": 1},
            "run_id": "agent-task-canonical",
            "state": "succeeded",
            "task_count": 2,
            "attempts": [
                {
                    "aggregate": {
                        "outcomes": [{
                            "artifacts": [{
                                "id": "canonical-patch",
                                "kind": "patch",
                                "size_bytes": 32318,
                                "url": "homeboy://agent-task/run/agent-task-canonical/artifacts#task=cook&artifact=canonical-patch",
                                "metadata": { "executor_artifact_finalized": true }
                            }]
                        }]
                    }
                },
                {
                    "aggregate": {
                        "outcomes": [{
                            "artifacts": [{ "id": "empty-retry", "kind": "patch", "size_bytes": 0 }]
                        }]
                    }
                }
            ]
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(summary.contains("Status: succeeded\n"));
        assert!(summary.contains("Patch candidates: 1 non-empty / 0 empty\n"));
        assert!(summary.contains("Candidate state: patch_available\n"));
        assert!(summary.contains("Next: homeboy agent-task review agent-task-canonical\n"));
        assert!(!summary.contains("no_patch_produced"));
    }

    #[test]
    fn finalized_pr_summary_is_not_reported_as_an_unpromoted_empty_patch() {
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "finalized", "counts": {}, "diff_bytes": 0, "changed_files": 0, "changed_files_unknown_patches": 0},
            "run_id": "agent-task-finalized",
            "state": "succeeded",
            "task_count": 1,
            "aggregate": { "outcomes": [{ "artifacts": [{ "id": "empty", "kind": "patch", "size_bytes": 0 }] }] },
            "finalization": { "status": "review_ready", "pr_url": "https://example.test/pull/1" }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(summary.contains("Status: succeeded\n"));
        assert!(summary.contains("Candidate state: finalized\n"));
        assert!(summary.contains("Next: homeboy agent-task review agent-task-finalized\n"));
        assert!(!summary.contains("no_patch_produced"));
    }

    #[test]
    fn degraded_candidate_scan_keeps_the_terminal_summary_unknown() {
        // An omitted-artifact scan must not be read as an all-empty run.
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "unknown", "scan": {"artifacts_omitted": 1}},
            "run_id": "agent-task-truncated",
            "state": "succeeded",
            "task_count": 1,
            "aggregate": { "outcomes": [{ "artifacts": [{ "id": "empty", "kind": "patch", "size_bytes": 0 }] }] }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(summary.contains("Status: unknown\n"));
        assert!(summary.contains("Candidate state: unknown\n"));
        assert!(!summary.contains("Status: no_patch_produced\n"));
    }

    #[test]
    fn cook_summary_treats_unknown_size_patch_as_zero_candidates() {
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "unknown", "counts": {"unknown": 1}, "diff_bytes": 0, "changed_files": 0, "changed_files_unknown_patches": 0},
            "run_id": "homeboy-4345",
            "state": "succeeded",
            "task_count": 1,
            "aggregate": {
                "outcomes": [{
                    "task_id": "homeboy-4345",
                    "artifacts": [{ "id": "patch", "kind": "patch", "path": "/tmp/patch.diff" }]
                }]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(summary.contains("Status: no_patch_produced\n"));
        assert!(summary.contains("Patch candidates: 0 non-empty / 0 empty / 1 unknown\n"));
        assert!(summary.contains("Next: homeboy runs logs homeboy-4345\n"));
    }

    #[test]
    fn cook_summary_reports_known_or_unknown_changed_files() {
        // (changed_files, changed_files_unknown_patches, expected line)
        for (changed, unknown, expected) in [
            (2, 0, "Changed files: 2\n"),
            (0, 1, "Changed files: unknown\n"),
        ] {
            let payload = json!({
                "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "patch_available", "counts": {"patch_available": 1}, "diff_bytes": 256, "changed_files": changed, "changed_files_unknown_patches": unknown},
                "run_id": "homeboy-4345",
                "state": "succeeded",
                "task_count": 1
            });

            let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

            assert!(
                summary.contains("Patch candidates: 1 non-empty / 0 empty\n"),
                "{summary}"
            );
            assert!(summary.contains(expected), "{summary}");
            assert!(summary.contains("Diff bytes: 256\n"), "{summary}");
        }
    }

    #[test]
    fn review_summary_uses_a_target_applied_candidate_fingerprint() {
        // Target application is independent from retained candidate selection.
        let payload = json!({
            "run_id": "agent-task-11805",
            "state": "succeeded",
            "canonical_candidate": {
                "schema": "homeboy/agent-task-candidate/v1",
                "state": "apply_ready",
                "diff_bytes": 0,
                "counts": { "patch_available": 1 },
                "scan": { "degraded": false }
            },
            "selected_candidate": {
                "status": "applied",
                "artifact": { "id": "candidate", "kind": "patch" },
                "size_bytes": 7635,
                "changed_files": ["a.rs", "b.rs", "c.rs"]
            },
            "execution_states": {
                "promotion": {
                    "patch_promoted": true,
                    "verified": true,
                    "target": { "state": "applied", "worktree": "fixture@target", "candidate_fingerprint_matches": true }
                }
            },
            "aggregate_review": { "summary": { "apply_candidates": 0, "failed": 0 } },
            "next_actions": ["finalize the pull request"]
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Review, &payload).unwrap();

        assert!(summary.contains("Outcome: patch promoted and verified\n"));
        assert!(summary.contains("Target application: applied (worktree: fixture@target; candidate fingerprint: matches; verification: verified)\n"));
        assert!(summary.contains("Changed files: 3\n"));
        assert!(summary.contains("Diff bytes: 7635\n"));
    }

    #[test]
    fn review_summary_keeps_a_pre_apply_candidate_out_of_the_promoted_outcome() {
        let payload = json!({
            "run_id": "retained-candidate",
            "state": "candidate_recoverable",
            "canonical_candidate": {
                "schema": "homeboy/agent-task-candidate/v1",
                "state": "apply_ready",
                "counts": { "patch_available": 1 }, "scan": { "degraded": false }
            },
            "selected_candidate": {
                "status": "verification_pending",
                "artifact": { "id": "candidate", "kind": "patch" },
                "size_bytes": 7635,
                "changed_files": ["a.rs", "b.rs", "c.rs"]
            },
            "execution_states": {
                "promotion": {
                    "state": "verification_pending",
                    "patch_promoted": false,
                    "verified": false,
                    "verification_phase": "pre_apply",
                    "target": { "state": "not_applied", "worktree": "fixture@clean-target", "candidate_fingerprint_matches": false }
                }
            },
            "aggregate_review": { "summary": { "apply_candidates": 1, "failed": 0 } }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Review, &payload).unwrap();

        assert!(
            summary.contains("Outcome: patch produced, not promoted\n"),
            "{summary}"
        );
        assert!(!summary.contains("Outcome: patch promoted\n"), "{summary}");
        assert!(summary.contains("Target application: not_applied (worktree: fixture@clean-target; candidate fingerprint: does not match; verification: not verified)\n"), "{summary}");
    }

    #[test]
    fn selection_required_timeout_recovery_keeps_review_inventory() {
        let candidates = [
            ("timeout-recovered-1", 32_318, 2),
            ("timeout-recovered-2", 32_318, 3),
            ("timeout-recovered-3", 32_412, 4),
        ]
        .into_iter()
        .map(|(id, size_bytes, changed_file_count)| {
            json!({
                "id": id,
                "kind": "patch",
                "size_bytes": size_bytes,
                "url": format!("homeboy://agent-task/run/selection-required/artifacts#{id}"),
                "metadata": {
                    "executor_artifact_finalized": true,
                    "changed_file_count": changed_file_count,
                    "recovered_from": "scheduler_timeout",
                },
            })
        })
        .collect::<Vec<_>>();
        let review = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "patch_available", "counts": {"patch_available": 3}, "diff_bytes": 97048, "changed_files": 9, "changed_files_unknown_patches": 0},

            "run_id": "selection-required",
            "state": "candidate_recoverable",
            "record": { "metadata": { "provider_executions_consumed": 3 } },
            "aggregate": { "outcomes": [{ "task_id": "cook", "artifacts": candidates }] },
            "aggregate_review": { "summary": { "apply_candidates": 3, "failed": 0 } },
        });

        let review_summary =
            render_agent_task_summary(AgentTaskSummaryKind::Review, &review).expect("review");
        assert!(
            review_summary.contains("Patch candidates: 3 non-empty / 0 empty\n"),
            "{review_summary}"
        );
        assert!(
            review_summary.contains("Candidate state: patch_available\n"),
            "{review_summary}"
        );
        assert!(
            review_summary.contains("Changed files: 9\n"),
            "{review_summary}"
        );
        assert!(
            review_summary.contains("Diff bytes: 97048\n"),
            "{review_summary}"
        );
    }

    #[test]
    fn cook_summary_does_not_count_provider_failures_as_patch_candidates() {
        let payload = json!({
            "run_id": "agent-task-22bb7835",
            "state": "failed",
            "task_count": 4,
            "aggregate": {
                "outcomes": [
                    { "task_id": "cell-1", "status": "provider_error", "summary": "no extension agent-task provider found for backend wordpress", "artifacts": [] },
                    { "task_id": "cell-2", "status": "provider_error", "summary": "no extension agent-task provider found for backend wordpress", "artifacts": [] },
                    { "task_id": "cell-3", "status": "provider_error", "summary": "no extension agent-task provider found for backend wordpress", "artifacts": [] },
                    { "task_id": "cell-4", "status": "provider_error", "summary": "no extension agent-task provider found for backend wordpress", "artifacts": [] }
                ]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Cook, &payload).unwrap();

        assert!(summary.contains("Tasks planned: 4\n"));
        assert!(summary.contains("Tasks attempted: 4\n"));
        assert!(summary.contains("Patch candidates: 0 non-empty / 0 empty\n"));
        assert!(summary.contains("Artifacts: 0\n"));
        assert!(summary.contains("Next: homeboy runs logs agent-task-22bb7835\n"));
        assert!(!summary.contains("Next: homeboy agent-task review"));
    }

    #[test]
    fn review_summary_surfaces_patch_candidate_before_next_command() {
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "patch_available", "counts": {"patch_available": 1}, "diff_bytes": 128, "changed_files": 0, "changed_files_unknown_patches": 1},
            "run_id": "homeboy-4345",
            "state": "succeeded",
            "aggregate_review": {
                "summary": {
                    "apply_candidates": 1,
                    "failed": 0
                },
                "apply_candidates": [{
                    "task_id": "homeboy-4345",
                    "decision": "apply_candidate",
                    "reason": "succeeded with reviewable patch/artifact output",
                    "artifact_ids": ["patch.diff"]
                }],
                "artifact_inventory": [{
                    "task_id": "homeboy-4345",
                    "artifact_id": "patch.diff",
                    "kind": "patch",
                    "path": "/tmp/patch.diff",
                    "size_bytes": 128
                }]
            },
            "promotion_candidates": [{
                "artifact_id": "patch.diff",
                "command": ["homeboy", "agent-task", "promote", "homeboy-4345", "--artifact-id", "patch.diff"]
            }]
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Review, &payload).unwrap();

        assert!(summary.starts_with("Agent task review\nRun: homeboy-4345\nStatus: succeeded"));
        assert!(summary.contains("Outcome: patch produced, not promoted\n"));
        assert!(summary.contains("Patch candidates: 1 non-empty / 0 empty\n"));
        assert!(summary.contains("Diff bytes: 128\n"));
        assert!(summary.contains("Patch: /tmp/patch.diff\n"));
        assert!(summary
            .contains("Next: homeboy agent-task promote homeboy-4345 --artifact-id patch.diff\n"));
        assert!(!summary.contains("promotion_candidates"));
    }

    #[test]
    fn review_summary_keeps_the_default_compact_apply_candidate() {
        // Default review must preserve the same substantive candidate
        // selected for promotion even though full artifact inventories are omitted.
        let payload = json!({
            "run_id": "agent-task-11982",
            "state": "succeeded",
            "aggregate_review": { "summary": { "apply_candidates": 1, "failed": 0 } },
            "canonical_candidate": {
                "schema": "homeboy/agent-task-candidate/v1",
                "state": "patch_available",
                "diff_bytes": 17394,
                "counts": { "patch_available": 1 },
                "scan": { "degraded": false }
            },
            "selected_candidate": {
                "status": "available",
                "task_id": "task-a",
                "artifact": {
                    "artifact_id": "patch-a",
                    "kind": "patch",
                    "path": "/tmp/patch-a.diff",
                    "metadata": { "changed_files": ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs"] }
                },
                "size_bytes": 17394,
                "changed_files": ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs", "f.rs"]
            },
            "promotion_candidates": [{
                "artifact_id": "patch-a",
                "command": null,
                "destination_required": true
            }],
            "next_actions": ["rerun review with `homeboy agent-task review agent-task-11982 --to-worktree <managed-worktree>` to generate executable promotion commands for apply candidates"]
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Review, &payload).unwrap();

        assert!(summary.contains("Outcome: patch produced, not promoted\n"));
        assert!(summary.contains("Patch candidates: 1 non-empty / 0 empty\n"));
        assert!(summary.contains("Candidate state: patch_available\n"));
        assert!(summary.contains("Changed files: 6\n"));
        assert!(summary.contains("Diff bytes: 17394\n"));
        assert!(summary.contains("Next: rerun review with `homeboy agent-task review agent-task-11982 --to-worktree <managed-worktree>` to generate executable promotion commands for apply candidates\n"));
        assert!(!summary.contains("Next: homeboy agent-task promote"));
    }

    #[test]
    fn review_summary_does_not_treat_stale_promotion_candidates_as_patches() {
        let payload = json!({
            "run_id": "homeboy-4345",
            "state": "failed",
            "aggregate_review": {
                "summary": {
                    "apply_candidates": 0,
                    "failed": 1
                },
                "artifact_inventory": [{
                    "task_id": "homeboy-4345",
                    "artifact_id": "empty-patch",
                    "kind": "patch",
                    "path": "/tmp/patch.diff",
                    "size_bytes": 0
                }]
            },
            "promotion_candidates": [{
                "artifact_id": "empty-patch",
                "command": ["homeboy", "agent-task", "promote", "homeboy-4345", "--artifact-id", "empty-patch"]
            }]
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Review, &payload).unwrap();

        assert!(summary.contains("Outcome: failed or partial failure\n"));
        assert!(summary.contains("Patch candidates: 0 non-empty / 0 empty\n"));
        assert!(!summary.contains("patch produced"));
        assert!(!summary.contains("Next: homeboy agent-task promote"));
    }

    #[test]
    fn review_summary_marks_no_op_when_apply_candidates_are_empty_patches() {
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "empty", "counts": {"empty": 3}, "diff_bytes": 0, "changed_files": 0, "changed_files_unknown_patches": 0},
            "run_id": "homeboy-4345",
            "state": "succeeded",
            "aggregate_review": {
                "summary": {
                    "apply_candidates": 3,
                    "failed": 0
                },
                "apply_candidates": [
                    { "task_id": "cell-1", "decision": "apply_candidate", "reason": "succeeded with reviewable patch/artifact output", "artifact_ids": ["sample-patch-1"] },
                    { "task_id": "cell-2", "decision": "apply_candidate", "reason": "succeeded with reviewable patch/artifact output", "artifact_ids": ["sample-patch-2"] },
                    { "task_id": "cell-3", "decision": "apply_candidate", "reason": "succeeded with reviewable patch/artifact output", "artifact_ids": ["sample-patch-3"] }
                ],
                "artifact_inventory": [
                    { "task_id": "cell-1", "artifact_id": "sample-patch-1", "kind": "patch", "path": "/tmp/patch-1.diff", "size_bytes": 0 },
                    { "task_id": "cell-2", "artifact_id": "sample-patch-2", "kind": "patch", "path": "/tmp/patch-2.diff", "size_bytes": 0 },
                    { "task_id": "cell-3", "artifact_id": "sample-patch-3", "kind": "patch", "path": "/tmp/patch-3.diff", "size_bytes": 0 }
                ]
            },
            "promotion_candidates": [{
                "artifact_id": "sample-patch-1",
                "command": ["homeboy", "agent-task", "promote", "homeboy-4345", "--artifact-id", "sample-patch-1"]
            }],
            "next_actions": ["inspect task summaries before retrying or reporting"]
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Review, &payload).unwrap();

        assert!(summary.contains("Outcome: no-op: patch artifacts produced but empty\n"));
        assert!(summary.contains("Patch candidates: 0 non-empty / 3 empty\n"));
        assert!(summary.contains("Diff bytes: 0\n"));
        assert!(!summary.contains("Patch: "));
        assert!(!summary.contains("Next: homeboy agent-task promote"));
        assert!(summary.contains("Next: inspect task summaries before retrying or reporting"));
    }

    #[test]
    fn review_summary_treats_unknown_size_patch_as_not_promotable() {
        let payload = json!({
            "canonical_candidate": {"schema": "homeboy/agent-task-candidate/v1", "state": "unknown", "counts": {"unknown": 1}, "diff_bytes": 0, "changed_files": 0, "changed_files_unknown_patches": 0},
            "run_id": "homeboy-4345",
            "state": "succeeded",
            "aggregate_review": {
                "summary": { "apply_candidates": 1, "failed": 0 },
                "apply_candidates": [{
                    "task_id": "homeboy-4345",
                    "decision": "apply_candidate",
                    "reason": "succeeded with reviewable patch/artifact output",
                    "artifact_ids": ["unmeasured-patch"]
                }],
                "artifact_inventory": [{
                    "task_id": "homeboy-4345",
                    "artifact_id": "unmeasured-patch",
                    "kind": "patch",
                    "path": "/tmp/patch.diff"
                }]
            },
            "promotion_candidates": [{
                "artifact_id": "unmeasured-patch",
                "command": ["homeboy", "agent-task", "promote", "homeboy-4345", "--artifact-id", "unmeasured-patch"]
            }]
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Review, &payload).unwrap();
        assert!(summary.contains("Patch candidates: 0 non-empty / 0 empty / 1 unknown\n"));
        assert!(!summary.contains("Next: homeboy agent-task promote"));
    }

    #[test]
    fn review_summary_surfaces_first_outcome_diagnostic() {
        let payload = json!({
            "run_id": "agent-task-d1622a44",
            "state": "failed",
            "aggregate_review": {
                "summary": { "apply_candidates": 0, "failed": 1 },
                "tasks": [{
                    "task_id": "agent-task-d1622a44",
                    "status": "provider_error",
                    "diagnostics": [{
                        "class": "provider_discovery",
                        "message": "Requested provider \"example-oauth\" is not registered. Registered provider plugins: []"
                    }]
                }]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Review, &payload).unwrap();

        assert!(summary.contains(
            "Diagnostic: Requested provider \"example-oauth\" is not registered. Registered provider plugins: []\n"
        ));
    }

    #[test]
    fn status_summary_reads_control_plane_run() {
        for state in ["queued", "running", "failed", "succeeded"] {
            let payload = json!({
                "schema": "homeboy/control-plane-run/v1",
                "run": "homeboy-4345",
                "state": state,
                "artifacts": []
            });

            let summary =
                render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();

            assert!(
                summary.starts_with(&format!("Agent task {state}\nRun: homeboy-4345")),
                "{summary}"
            );
            assert!(
                summary.contains("Artifacts: homeboy runs artifact list --human homeboy-4345\n"),
                "{summary}"
            );
            assert!(
                summary.contains("Next: homeboy runs evidence homeboy-4345\n"),
                "{summary}"
            );
            assert!(!summary.contains("Cook outcome:"), "{summary}");
        }
    }

    #[test]
    fn status_summary_uses_control_plane_action_eligibility() {
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "unmaterialized-cook",
            "state": "queued",
            "artifacts": [],
            "action_eligibility": {
                "schema": "homeboy/control-plane-action-eligibility/v1",
                "run": "unmaterialized-cook",
                "actions": [{
                    "action": "resume",
                    "availability": "available",
                    "reason": "queued run can re-enter execution",
                    "confirmation": "none",
                    "idempotent": true,
                    "requires_revalidation": true,
                    "result_resource_type": "agent_task_run"
                }]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();
        assert!(summary.contains("Next: homeboy agent-task recover unmaterialized-cook\n"));
        assert!(!summary.contains("homeboy agent-task run unmaterialized-cook"));
    }

    #[test]
    fn queued_runner_proxy_status_recommends_runner_scoped_dispatch() {
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "exact-run-id",
            "state": "queued",
            "owner": { "id": "runner-7", "kind": "runner" },
            "phase": "retry",
            "action_eligibility": { "actions": [{
                "action": "resume", "availability": "unavailable",
                "reason": "runner-owned transport proxy must be continued by its owning runner"
            }] },
            "artifacts": []
        });
        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();
        assert!(summary.contains("Next: homeboy --runner runner-7 agent-task run exact-run-id\n"));

        let live = json!({
            "schema": "homeboy/control-plane-run/v1", "run": "exact-run-id",
            "state": "running", "owner": { "id": "runner-7", "kind": "runner" },
            "artifacts": []
        });
        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &live).unwrap();
        assert!(summary.contains("Next: homeboy agent-task status exact-run-id --watch\n"));
    }

    #[test]
    fn status_summary_waits_for_a_scheduled_unmaterialized_admission_retry() {
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "unmaterialized-cook",
            "state": "queued",
            "blocker": {
                "code": "queued",
                "state": "queued",
                "message": "Lab admission is waiting for runner reconciliation",
                "reason": "Lab admission is waiting for runner reconciliation",
                "retry": {
                    "policy": "bounded_exponential",
                    "attempts": 3,
                    "max_attempts": 20,
                    "next_attempt_at": "2099-01-01T00:00:00+00:00",
                    "disposition": "automatic_reconciliation_scheduled"
                }
            },
            "action_eligibility": {
                "actions": [{
                    "action": "resume",
                    "availability": "available",
                    "reason": "resume is legal but explicitly re-arms this admission",
                    "confirmation": "none",
                    "idempotent": true,
                    "requires_revalidation": true,
                    "result_resource_type": "agent_task_run"
                }]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();

        assert!(summary.contains("Retry: automatic reconciliation scheduled"));
        assert!(summary.contains("Next: homeboy agent-task status unmaterialized-cook --watch\n"));
        assert!(!summary.contains("Next: homeboy agent-task recover unmaterialized-cook\n"));
    }

    #[test]
    fn status_summary_names_a_resource_guard_remedy_instead_of_resume() {
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "agent-task-301a2b9a-a63d-446b-a918-e21b2ff6421e-attempt-1-ea6a6751",
            "state": "failed",
            "artifacts": [],
            "blocker": {
                "code": "resource_guard.process_count_limit_exceeded",
                "message": "process_count=296 exceeds limit 256 (top: rustc×32, cc×21)",
                "reason": "process limit 256 is the runner's PROCESS_COUNT; run `homeboy runner set <runner> --json '{\"env\":{\"HOMEBOY_RUNNER_RESOURCE_GUARD_PROCESS_COUNT\":\"384\"}}'` then `homeboy runner service install <runner>`"
            },
            "action_eligibility": {
                "actions": [{
                    "action": "resume",
                    "availability": "available"
                }]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();
        assert!(
            summary.contains("Blocker: resource_guard.process_count_limit_exceeded"),
            "{summary}"
        );
        assert!(
            summary.contains("(process_count=296 exceeds limit 256 (top: rustc×32, cc×21))"),
            "{summary}"
        );
        assert!(
            summary.contains("Next: process limit 256 is the runner's PROCESS_COUNT; run `homeboy runner set <runner> --json"),
            "{summary}"
        );
        assert!(
            summary.contains("then `homeboy runner service install <runner>`"),
            "{summary}"
        );
        assert!(!summary.contains("--runner-env"), "{summary}");
        assert!(
            !summary.contains("Next: homeboy agent-task recover"),
            "{summary}"
        );
    }

    #[test]
    fn status_summary_prioritizes_reconciliation_over_read_only_review() {
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "stale-run",
            "state": "running",
            "action_eligibility": {
                "actions": [
                    { "action": "review", "availability": "available" },
                    { "action": "reconcile", "availability": "available" }
                ]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();
        assert!(summary.contains("Next: homeboy agent-task reconcile stale-run\n"));
    }

    #[test]
    fn status_summary_projects_control_plane_candidate_gates_and_publication() {
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "mission": "agent-task-cook",
            "run": "agent-task-cook-attempt-1",
            "state": "candidate_recoverable",
            "candidate": { "state": "apply_ready" },
            "gates": [{ "id": "acceptance", "state": "passed" }],
            "publication": { "state": "blocked" },
            "worktree_warning": "its ignored file added.txt is in the way",
            "blocker": { "message": "finalization failed" },
            "artifacts": [{ "id": "patch", "kind": "patch", "uri": "homeboy://agent-task/run/agent-task-cook-attempt-1/artifacts#patch" }],
            "action_eligibility": {
                "schema": "homeboy/control-plane-action-eligibility/v1",
                "run": "agent-task-cook-attempt-1",
                "actions": [{
                    "action": "review",
                    "availability": "available",
                    "reason": "review is a non-mutating read available for every durable run",
                    "confirmation": "none",
                    "idempotent": true,
                    "requires_revalidation": true,
                    "result_resource_type": "agent_task_review"
                }]
            }
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();
        assert!(summary.contains("Mission: agent-task-cook\n"), "{summary}");
        assert!(summary.contains("Candidate: apply_ready\n"), "{summary}");
        assert!(summary.contains("Gates: passed\n"), "{summary}");
        assert!(summary.contains("Publication: blocked\n"), "{summary}");
        assert!(
            summary.contains(
                "Publication worktree warning: its ignored file added.txt is in the way\n"
            ),
            "{summary}"
        );
        assert!(
            summary.contains("Blocker: finalization failed\n"),
            "{summary}"
        );
        assert!(
            summary.contains("Artifacts: homeboy runs artifact list --human "),
            "{summary}"
        );
        assert!(
            summary.contains("Next: homeboy agent-task review agent-task-cook-attempt-1\n"),
            "{summary}"
        );
    }

    #[test]
    fn gate_failure_excerpt_renders_as_status_output_block() {
        let payload = json!({
            "schema": "homeboy/control-plane-run/v1",
            "mission": "agent-task-cook",
            "run": "agent-task-cook-attempt-1",
            "state": "candidate_recoverable",
            "candidate": { "state": "gate_failed" },
            "gates": [{ "id": "test", "state": "failed" }],
            "blocker": {
                "code": "gate_failed",
                "message": "deterministic gate `test` failed",
                "output": "gate: test\ncommand: cargo test\nexit code: 101\noutput:\ntest parser::rejects_empty ... FAILED",
            },
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();
        assert!(
            summary.contains("Blocker: deterministic gate `test` failed\nOutput:\n  gate: test\n"),
            "{summary}"
        );
        assert!(summary.contains("  exit code: 101\n"), "{summary}");
        assert!(
            summary.contains("  test parser::rejects_empty ... FAILED\n"),
            "{summary}"
        );
    }

    #[test]
    fn logs_summary_reads_control_plane_event_page() {
        let payload = json!({
            "schema": "homeboy/control-plane-event-page/v1",
            "run": "agent-task-d1622a44",
            "events": [{
                "schema": "homeboy/control-plane-event/v1",
                "event": "agent-task-d1622a44:event:1",
                "sequence": 1,
                "run": "agent-task-d1622a44",
                "kind": "task.state_changed",
                "source": { "component": "agent-task" },
                "data": { "state": "failed", "message": "Embedded agent runtime failed." }
            }],
            "has_more": false
        });

        let summary = render_agent_task_summary(AgentTaskSummaryKind::Logs, &payload).unwrap();
        assert!(summary.starts_with("Agent task logs\nRun: agent-task-d1622a44\nEvents: 1\n"));
        assert!(render_agent_task_summary(
            AgentTaskSummaryKind::Logs,
            &json!({ "run_id": "agent-task-d1622a44", "events": [] })
        )
        .is_none());
    }
}
