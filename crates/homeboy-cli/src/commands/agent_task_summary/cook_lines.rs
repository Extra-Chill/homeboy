use serde_json::Value;

pub(super) fn status(payload: &Value) -> Option<String> {
    let id = payload["cook_id"]
        .as_str()
        .or_else(|| payload["run"].as_str())?;
    let mut line = row(id, payload);
    if let Some(activity) = super::provider_activity_line(payload) {
        line.push_str(&format!("; {}", plain(&activity)));
    }
    if let Some(gate) = super::gate_admission_line(payload) {
        line.push_str(&format!("; {gate}"));
    }
    if let Some(reason) = status_wait_reason(payload) {
        line.push_str(&format!("\nwaiting: {reason}"));
    }
    for timing in super::attempt_timing_lines(payload) {
        line.push('\n');
        line.push_str(&timing);
    }
    Some(format!("{line}\n"))
}

/// Why a Cook's status is waiting, as one plain sentence. The human status
/// line prints it after `waiting:` and the JSON status envelope carries it as
/// `wait_reason`, so both outputs give the same reason.
pub(crate) fn status_wait_reason(payload: &Value) -> Option<String> {
    wait_reason(payload).or_else(|| {
        payload
            .pointer("/wait/detail")
            .and_then(Value::as_str)
            .filter(|_| {
                payload.pointer("/wait/state").and_then(Value::as_str) == Some("waiting_for_lock")
            })
            .map(plain)
    })
}

pub(super) fn list(payload: &Value) -> Option<String> {
    let mut text = String::new();
    for cook in payload["entities"].as_array()? {
        text.push_str(&row(cook["cook_id"].as_str()?, cook));
        if let Some(wait) = waiting(cook) {
            text.push_str("; ");
            text.push_str(&wait);
        }
        text.push('\n');
    }
    Some(text)
}

fn row(id: &str, payload: &Value) -> String {
    let placement = &payload["placement"];
    let location = placement["ran"]
        .as_str()
        .or_else(|| placement["decided"].as_str())
        .map(|decided| decided.strip_prefix("lab:").unwrap_or(decided))
        .unwrap_or("pending");
    let pr = payload["pr_url"]
        .as_str()
        .or_else(|| {
            payload
                .pointer("/cook_summary/pr_url")
                .and_then(Value::as_str)
        })
        .or_else(|| payload.pointer("/publication/id").and_then(Value::as_str))
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"));
    format!(
        "{id} {} {} {location} {} {}",
        payload["state"].as_str().unwrap_or("unknown"),
        payload["phase"]
            .as_str()
            .or_else(|| payload["state"].as_str())
            .unwrap_or("-"),
        duration(payload["elapsed_seconds"].as_u64()),
        pr.unwrap_or("-"),
    )
}

fn duration(seconds: Option<u64>) -> String {
    match seconds {
        None => "-".into(),
        Some(s) if s < 60 => format!("{s}s"),
        Some(s) if s < 3600 => format!("{}m", s / 60),
        Some(s) if s < 86_400 => format!("{}h{}m", s / 3600, (s % 3600) / 60),
        Some(s) => format!("{}d{}h", s / 86_400, (s % 86_400) / 3600),
    }
}

fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn waiting(payload: &Value) -> Option<String> {
    wait_reason(payload).map(|reason| format!("waiting: {reason}"))
}

fn wait_reason(payload: &Value) -> Option<String> {
    for wait in [
        &payload["local_admission"],
        &payload["admission_wait"],
        &payload["execution_step_wait"],
        &payload["local_dispatch_wait"],
        &payload["lab_admission_wait"],
        &payload["recovery_step"]["blocker"],
        &payload["blocker"]["details"],
    ] {
        if !wait.is_object() {
            continue;
        }
        if let Some(reason) = admission_wait_reason(wait) {
            return Some(reason);
        }
        if let Some(message) = wait["message"].as_str() {
            return Some(plain(message));
        }
    }
    None
}

pub(crate) fn admission_wait_line(wait: &Value) -> Option<String> {
    admission_wait_reason(wait).map(|reason| format!("waiting: {reason}"))
}

fn admission_wait_reason(wait: &Value) -> Option<String> {
    let hold = super::admission_hold(wait)?;
    let position = wait["queue_position"]
        .as_u64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "unknown".into());
    let eta = wait["eta_seconds"]
        .as_u64()
        .or_else(|| wait["hold"]["eta_seconds"].as_u64());
    let holder = wait["holders"][0]["cook_id"]
        .as_str()
        .or_else(|| {
            wait["pressure_holders"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|entry| {
                    entry["run_id"]
                        .as_str()
                        .or_else(|| entry["holder_run_ids"][0].as_str())
                })
        })
        .unwrap_or("unknown");
    Some(format!(
        "{hold}; position {position}; est. {}; holder: {holder}",
        eta.map(|s| duration(Some(s)))
            .unwrap_or_else(|| "unknown".into())
    ))
}
