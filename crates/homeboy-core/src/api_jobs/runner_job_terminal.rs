//! The typed runner-job projection persisted on an attempt record (#20498).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{JobEvent, JobEventKind, RemoteRunnerPreSpawnFailure};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerJobTerminal {
    /// The job every observed event belongs to; absent when none was observed
    /// or the events disagree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_job_id: Option<String>,
    /// The job's last `result` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<JobEvent>,
    /// A diagnostic tail is not an authoritative result for aggregate replay.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    result_compacted: bool,
    /// The job's last `error` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JobEvent>,
    /// How many events the job logged when it was observed.
    #[serde(default)]
    pub event_count: usize,
}

impl RunnerJobTerminal {
    pub fn from_events(events: &[JobEvent]) -> Self {
        let runner_job_id = events
            .first()
            .map(|first| first.job_id)
            .filter(|job_id| events.iter().all(|event| event.job_id == *job_id));
        let last = |kind: JobEventKind| events.iter().rev().find(|event| event.kind == kind);
        Self {
            runner_job_id: runner_job_id.map(|job_id| job_id.to_string()),
            result: last(JobEventKind::Result).cloned(),
            result_compacted: false,
            error: last(JobEventKind::Error).map(bound_terminal_event),
            event_count: events.len(),
        }
    }

    /// A diagnostic copy that does not own recovery of a run-plan aggregate.
    pub fn compact_from_events(events: &[JobEvent]) -> Self {
        let mut terminal = Self::from_events(events);
        terminal.compact_result();
        terminal
    }

    /// The retained terminal events in log order.
    pub fn events(&self) -> Vec<JobEvent> {
        let mut events: Vec<JobEvent> = self
            .error
            .iter()
            .chain(self.result.iter())
            .cloned()
            .collect();
        events.sort_by_key(|event| event.sequence);
        events
    }

    pub fn compact_result(&mut self) {
        if let Some(result) = self.result.as_mut().filter(|_| !self.result_compacted) {
            *result = bound_terminal_event(result);
            self.result_compacted = true;
        }
    }

    pub fn has_uncompacted_result(&self) -> bool {
        self.result.is_some() && !self.result_compacted
    }

    /// Whether this projection observed events of `runner_job_id` only.
    pub fn belongs_to(&self, runner_job_id: &str) -> bool {
        self.event_count > 0 && self.runner_job_id.as_deref() == Some(runner_job_id)
    }

    /// The `data` of the job's last error event.
    pub fn error_data(&self) -> Option<&Value> {
        self.error.as_ref()?.data.as_ref()
    }

    /// The final remote command's envelope or its retained diagnostic.
    pub fn error_command_envelope(&self) -> Option<Value> {
        let data = self.error_data()?;
        match data.get("command_envelope_diagnostic") {
            Some(diagnostic) => Some(diagnostic.clone()).filter(|value| !value.is_null()),
            None => command_envelope(data["error_details"]["stdout"].as_str()?),
        }
    }

    /// Whether the job's terminal result reports a zero exit code.
    pub fn result_exit_succeeded(&self) -> bool {
        self.result
            .as_ref()
            .and_then(|event| event.data.as_ref())
            .is_some_and(|data| data["exit_code"] == 0)
    }
}

/// Record equality compares the stored projection by value; [`JobEvent`]
/// itself is not comparable.
impl PartialEq for RunnerJobTerminal {
    fn eq(&self, other: &Self) -> bool {
        serde_json::to_value(self).ok() == serde_json::to_value(other).ok()
    }
}

/// Metadata slot of the guard evidence that decides whether a run is retried.
pub const RUNNER_GUARD_METADATA_KEY: &str = "runner_failure_diagnostics";

/// Keep actionable guard evidence in the same metadata slot as runner-exec
/// diagnostics, independently of terminal stdout compaction.
pub fn record_runner_guard_diagnostic(
    metadata: &mut serde_json::Map<String, Value>,
    events: &Value,
) {
    if let Some(stop) = homeboy_runner_contract::find_resource_guard_stop(events) {
        metadata
            .entry(RUNNER_GUARD_METADATA_KEY)
            .or_insert_with(|| {
                json!({
                    "guard_violation": stop.violation,
                    "exit_code": stop.exit_code,
                })
            });
    }
}

const OUTPUT_TAIL_BYTES: usize = 2048;

fn bound_terminal_event(event: &JobEvent) -> JobEvent {
    let data = event.data.as_ref().map(|data| {
        if event.kind == JobEventKind::Result {
            // Check the original typed shape before dropping unknown fields;
            // a malformed payload must not become a retryable failure.
            if let Ok(failure) = RemoteRunnerPreSpawnFailure::deserialize(data) {
                return serde_json::to_value(failure).expect("serializable pre-spawn failure");
            }
            let mut result = serde_json::Map::new();
            if let Some(exit_code) = data["exit_code"].as_i64() {
                result.insert("exit_code".into(), exit_code.into());
            }
            for key in ["status", "stdout"] {
                if let Some(text) = data[key].as_str() {
                    result.insert(key.into(), tail(text, OUTPUT_TAIL_BYTES).into());
                }
            }
            Value::Object(result)
        } else {
            let mut error = serde_json::Map::new();
            for key in [
                "phase",
                "error",
                "error_code",
                "code",
                "proven_dead_lease_id",
            ] {
                if let Some(text) = data[key].as_str() {
                    error.insert(key.into(), tail(text, OUTPUT_TAIL_BYTES).into());
                }
            }
            if let Some(details) = data.get("error_details") {
                // Parse before truncating: even the final envelope itself
                // can exceed the tail budget. Null means the original had no
                // envelope; don't reinterpret a fragment of it as one.
                if let Some(stdout) = details["stdout"]
                    .as_str()
                    .filter(|s| s.len() > OUTPUT_TAIL_BYTES)
                {
                    error.insert(
                        "command_envelope_diagnostic".into(),
                        bounded_command_diagnostic(stdout),
                    );
                }
                let mut details = details.clone();
                bound_detail_output(&mut details);
                error.insert("error_details".into(), details);
            }
            Value::Object(error)
        }
    });
    JobEvent {
        sequence: event.sequence,
        job_id: event.job_id,
        kind: event.kind,
        timestamp_ms: event.timestamp_ms,
        message: event
            .message
            .as_deref()
            .map(diagnostic_text)
            .map(str::to_owned),
        data,
    }
}

fn bounded_command_diagnostic(stdout: &str) -> Value {
    let Some(envelope) = command_envelope(stdout) else {
        return Value::Null;
    };
    let diagnostics = &envelope["diagnostics"];
    let cause_stderr = diagnostics
        .pointer("/details/cause/stderr")
        .and_then(Value::as_str);
    serde_json::json!({
        "summary": envelope["summary"].as_str().map(diagnostic_text),
        "diagnostics": {
            "code": diagnostics["code"].as_str().map(diagnostic_text),
            "message": diagnostics["message"].as_str().map(diagnostic_text),
            "details": {"cause": {"stderr": cause_stderr.map(|text| tail(text, OUTPUT_TAIL_BYTES))}},
        },
    })
}

fn bound_detail_output(details: &mut Value) {
    match details {
        Value::Object(fields) => {
            for (key, value) in fields {
                if let Some(text) = value
                    .as_str()
                    .filter(|_| matches!(key.as_str(), "stdout" | "stderr"))
                {
                    *value = tail(text, OUTPUT_TAIL_BYTES).into();
                } else {
                    bound_detail_output(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(bound_detail_output),
        _ => {}
    }
}

fn tail(text: &str, bytes: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(bytes))..]
}

fn diagnostic_text(text: &str) -> &str {
    &text[..text.floor_char_boundary(text.len().min(OUTPUT_TAIL_BYTES))]
}

fn command_envelope(stdout: &str) -> Option<Value> {
    let start = stdout
        .rfind("\n{\n")
        .map(|index| index + 1)
        .unwrap_or_else(|| stdout.find('{').unwrap_or(0));
    serde_json::from_str(&stdout[start..]).ok()
}
