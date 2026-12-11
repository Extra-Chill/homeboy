//! The bounded runner-job projection a run record stores (#20498).
//!
//! A run record keeps its runner job's identity, event count, and last `result`
//! and `error` events. The result retains its full payload until projection;
//! the error is bounded at observation. The event history lives in the
//! control-plane event ledger (replayed at write time from
//! [`AgentTaskRunRecord::observed_runner_job_events`])
//! and in the daemon job store. Every reader asks [`RunnerJobTerminal::of`].

use homeboy_core::api_jobs::{JobEvent, JobEventKind, RemoteRunnerPreSpawnFailure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AgentTaskRunRecord;

/// Key naming a [`RunnerJobTerminal`] nested in cancellation and retry
/// evidence. The run record itself holds its projection in a typed field.
pub(crate) const RUNNER_JOB_TERMINAL_KEY: &str = "runner_job_terminal";
/// The unbounded event array records stored before the projection existed.
const LEGACY_RUNNER_JOB_EVENTS_KEY: &str = "runner_job_events";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RunnerJobTerminal {
    /// The job every observed event belongs to; absent when none was observed
    /// or the events disagree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) runner_job_id: Option<String>,
    /// The job's last `result` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<JobEvent>,
    /// A diagnostic tail is not an authoritative result for aggregate replay.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    result_compacted: bool,
    /// The job's last `error` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<JobEvent>,
    /// How many events the job logged when it was observed.
    #[serde(default)]
    pub(crate) event_count: usize,
}

impl RunnerJobTerminal {
    pub(crate) fn from_events(events: &[JobEvent]) -> Self {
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
    pub(crate) fn compact_from_events(events: &[JobEvent]) -> Self {
        let mut terminal = Self::from_events(events);
        terminal.compact_result();
        terminal
    }

    /// The projection `record` stores. A record written before the projection
    /// existed derives it from its legacy event array.
    pub(crate) fn of(record: &AgentTaskRunRecord) -> Option<Self> {
        if let Some(stored) = &record.runner_job_terminal {
            return Some(stored.clone());
        }
        let legacy = record.metadata.get(LEGACY_RUNNER_JOB_EVENTS_KEY)?;
        if let Ok(events) = serde_json::from_value::<Vec<JobEvent>>(legacy.clone()) {
            return Some(Self::from_events(&events));
        }
        // Untyped legacy entries still answer terminal facts, but prove no
        // job identity.
        let raw = legacy.as_array()?;
        let lenient: Vec<JobEvent> = raw.iter().filter_map(lenient_event).collect();
        Some(Self {
            runner_job_id: None,
            event_count: raw.len(),
            ..Self::from_events(&lenient)
        })
    }

    /// The retained terminal events in log order.
    pub(crate) fn events(&self) -> Vec<JobEvent> {
        let mut events: Vec<JobEvent> = self
            .error
            .iter()
            .chain(self.result.iter())
            .cloned()
            .collect();
        events.sort_by_key(|event| event.sequence);
        events
    }

    pub(crate) fn compact_result(&mut self) {
        if let Some(result) = self.result.as_mut().filter(|_| !self.result_compacted) {
            *result = bound_terminal_event(result);
            self.result_compacted = true;
        }
    }

    pub(crate) fn has_uncompacted_result(&self) -> bool {
        self.result.is_some() && !self.result_compacted
    }

    /// Whether this projection observed events of `runner_job_id` only.
    pub(crate) fn belongs_to(&self, runner_job_id: &str) -> bool {
        self.event_count > 0 && self.runner_job_id.as_deref() == Some(runner_job_id)
    }

    /// The `data` of the job's last error event.
    pub(crate) fn error_data(&self) -> Option<&Value> {
        self.error.as_ref()?.data.as_ref()
    }

    /// The final remote command's envelope or its retained diagnostic.
    pub(crate) fn error_command_envelope(&self) -> Option<Value> {
        let data = self.error_data()?;
        match data.get("command_envelope_diagnostic") {
            Some(diagnostic) => Some(diagnostic.clone()).filter(|value| !value.is_null()),
            None => command_envelope(data["error_details"]["stdout"].as_str()?),
        }
    }

    /// Whether the job's terminal result reports a zero exit code.
    pub(crate) fn result_exit_succeeded(&self) -> bool {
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

fn lenient_event(raw: &Value) -> Option<JobEvent> {
    Some(JobEvent {
        sequence: raw["sequence"].as_u64().unwrap_or(0),
        job_id: raw["job_id"]
            .as_str()
            .and_then(|job_id| uuid::Uuid::parse_str(job_id).ok())
            .unwrap_or_else(uuid::Uuid::nil),
        kind: serde_json::from_value(raw.get("kind")?.clone()).ok()?,
        timestamp_ms: raw["timestamp_ms"].as_u64().unwrap_or(0),
        message: raw["message"].as_str().map(str::to_string),
        data: raw.get("data").cloned(),
    })
}

impl AgentTaskRunRecord {
    /// Store `terminal` on this record, retire the legacy event array, and
    /// hand `observed` (the events this write saw) to its ledger replay.
    pub(crate) fn record_runner_job_terminal(
        &mut self,
        terminal: &RunnerJobTerminal,
        observed: &[JobEvent],
    ) {
        self.ensure_metadata_object()
            .remove(LEGACY_RUNNER_JOB_EVENTS_KEY);
        self.runner_job_terminal = Some(terminal.clone());
        self.observed_runner_job_events =
            super::records::ObservedRunnerJobEvents(observed.to_vec());
    }

    /// Store the projection of a freshly observed runner job event log.
    pub(crate) fn observe_runner_job_events(&mut self, events: &[JobEvent]) {
        self.record_runner_job_terminal(&RunnerJobTerminal::from_events(events), events);
    }

    /// Compact the result without replaying events already observed. Also
    /// retire the legacy event array if this record still uses that shape.
    pub(crate) fn compact_runner_job_result(&mut self) {
        if let Some(mut terminal) = self
            .runner_job_terminal
            .take()
            .or_else(|| RunnerJobTerminal::of(self))
        {
            terminal.compact_result();
            self.runner_job_terminal = Some(terminal);
            self.ensure_metadata_object()
                .remove(LEGACY_RUNNER_JOB_EVENTS_KEY);
        }
    }

    /// The runner job events the write carrying this record observed. Never
    /// stored; the write replays them into the control-plane event ledger.
    pub(crate) fn observed_runner_job_events(&self) -> &[JobEvent] {
        &self.observed_runner_job_events.0
    }
}
