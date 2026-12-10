//! The bounded runner-job projection a run record stores (#20498).
//!
//! A run record keeps only the terminal facts of its runner job: the job id,
//! its last `result` and last `error` event, and how many events the job
//! logged. The full event history lives in the control-plane event ledger
//! (replayed at write time from [`AgentTaskRunRecord::observed_runner_job_events`])
//! and in the daemon job store. Every reader asks [`RunnerJobTerminal::of`].

use homeboy_core::api_jobs::{JobEvent, JobEventKind};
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
            error: last(JobEventKind::Error).cloned(),
            event_count: events.len(),
        }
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

    /// Whether this projection observed events of `runner_job_id` only.
    pub(crate) fn belongs_to(&self, runner_job_id: &str) -> bool {
        self.event_count > 0 && self.runner_job_id.as_deref() == Some(runner_job_id)
    }

    /// The `data` of the job's last error event.
    pub(crate) fn error_data(&self) -> Option<&Value> {
        self.error.as_ref()?.data.as_ref()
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

    /// The runner job events the write carrying this record observed. Never
    /// stored; the write replays them into the control-plane event ledger.
    pub(crate) fn observed_runner_job_events(&self) -> &[JobEvent] {
        &self.observed_runner_job_events.0
    }
}
