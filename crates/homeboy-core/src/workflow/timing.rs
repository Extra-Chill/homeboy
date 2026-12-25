//! Attempt timing belongs to the checkpoint, not the polling process or the
//! attempt's job: jobs are compacted while their instance can still be shown.
use super::{InstanceState, StepPhase};
use homeboy_engine_primitives::phase_timing::{PhaseSpan, PhaseStatus, PhaseTimingReport};
use homeboy_engine_primitives::resource_usage::ResourceUsage;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Span attribute: how long the attempt waited before its child started.
/// Absent when no child is known to have started.
const QUEUED_MS: &str = "queued_ms";
/// Span attribute: the outcome of an attempt that did not succeed.
const OUTCOME: &str = "outcome";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowTiming {
    #[serde(default)]
    pub active: BTreeMap<String, u64>,
    /// One span per ended attempt, from its submission to its end. The nth span
    /// of a phase is that step's or item's nth attempt.
    #[serde(default)]
    pub completed: PhaseTimingReport,
}

/// How an attempt ended.
#[derive(Default)]
pub(super) struct AttemptEnd {
    pub at_ms: u64,
    /// When the attempt's child started, if it did.
    pub started_at_ms: Option<u64>,
    pub outcome: Option<String>,
    pub usage: Option<ResourceUsage>,
    pub child_run_id: Option<String>,
}

/// One recorded attempt, oldest first in [`WorkflowTiming::attempts`].
#[derive(Debug, Clone, PartialEq)]
pub struct AttemptTiming {
    /// When the attempt was submitted.
    pub queued_at_ms: u64,
    /// When its child started; absent while queued or if it never ran.
    pub started_at_ms: Option<u64>,
    pub finished_at_ms: Option<u64>,
    /// The outcome of an ended attempt.
    pub outcome: Option<String>,
}

/// The phase that times a step, or one item of a `foreach` step.
pub fn phase_id(step: &str, item: Option<usize>) -> String {
    match item {
        Some(index) => format!("workflow.step.{step}.item.{index}"),
        None => format!("workflow.step.{step}"),
    }
}

/// Whether a phase times this step or one of its items.
pub fn phase_of_step(phase: &str, step: &str) -> bool {
    phase
        .strip_prefix(&phase_id(step, None))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(".item."))
}

impl WorkflowTiming {
    /// Every attempt recorded for a phase. `spawned_at_ms` is when the child
    /// of the attempt still in flight started.
    pub fn attempts(&self, phase: &str, spawned_at_ms: Option<u64>) -> Vec<AttemptTiming> {
        let ended = self
            .completed
            .spans
            .iter()
            .filter(|span| span.id == phase)
            .filter_map(|span| {
                let queued = u64::try_from(
                    chrono::DateTime::parse_from_rfc3339(&span.started_at)
                        .ok()?
                        .timestamp_millis(),
                )
                .ok()?;
                let finished = queued + span.duration_ms.unwrap_or_default() as u64;
                let started = span
                    .attributes
                    .get(QUEUED_MS)
                    .and_then(serde_json::Value::as_u64)
                    .map(|wait| queued + wait)
                    // Spans recorded before the wait was kept still carry the
                    // execution time of a child that reported its usage.
                    .or_else(|| {
                        let wall_ms = span.usage.as_ref()?.wall_ms;
                        Some(finished.saturating_sub(wall_ms).max(queued))
                    });
                let outcome = span
                    .attributes
                    .get(OUTCOME)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(match span.status {
                        PhaseStatus::Ok => "succeeded",
                        _ => "failed",
                    });
                Some(AttemptTiming {
                    queued_at_ms: queued,
                    started_at_ms: started,
                    finished_at_ms: Some(finished),
                    outcome: Some(outcome.to_string()),
                })
            });
        let active = self
            .active
            .iter()
            .filter(|(key, _)| phase_of_key(key) == phase)
            .map(|(_, queued)| AttemptTiming {
                queued_at_ms: *queued,
                started_at_ms: spawned_at_ms,
                finished_at_ms: None,
                outcome: None,
            });
        ended.chain(active).collect()
    }

    /// Record an attempt, and its end once it has one. Replays are ignored.
    fn observe(&mut self, phase: String, attempt: u32, now: u64, end: Option<AttemptEnd>) {
        let recorded = self
            .completed
            .spans
            .iter()
            .filter(|span| span.id == phase)
            .count();
        if recorded >= attempt as usize {
            return;
        }
        self.active
            .entry(format!("{phase}/{attempt}"))
            .or_insert(now);
        if let Some(end) = end {
            self.close(&phase, attempt, end);
        }
    }

    /// Move an attempt in flight to the completed record.
    pub(super) fn close(&mut self, phase: &str, attempt: u32, end: AttemptEnd) {
        let Some(queued) = self.active.remove(&format!("{phase}/{attempt}")) else {
            return;
        };
        let Some(date) = chrono::DateTime::from_timestamp_millis(queued as i64) else {
            return;
        };
        let succeeded = end.outcome.as_deref() == Some("succeeded");
        let mut attributes = BTreeMap::new();
        if let Some(started) = end.started_at_ms {
            attributes.insert(QUEUED_MS.into(), started.saturating_sub(queued).into());
        }
        if let Some(outcome) = end.outcome.filter(|_| !succeeded) {
            attributes.insert(OUTCOME.into(), outcome.into());
        }
        self.completed.spans.push(PhaseSpan {
            id: phase.into(),
            attempt_id: None,
            status: if succeeded {
                PhaseStatus::Ok
            } else {
                PhaseStatus::Failed
            },
            duration_ms: Some(end.at_ms.saturating_sub(queued) as f64),
            started_at: date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            homeboy_version: crate::build_identity::current().version,
            usage: end.usage,
            blocking_reason: None,
            child_run_id: end.child_run_id,
            attributes,
        });
    }
}

fn phase_of_key(key: &str) -> &str {
    key.rsplit_once('/').map_or(key, |(phase, _)| phase)
}

/// Record the attempts a decision started, and the ones it ended without a
/// step result: approvals, `foreach` joins, and cancelled work. An attempt that
/// reported a result was closed with it.
pub fn capture(next: &mut InstanceState, now: u64) {
    let terminal = next.status.is_terminal();
    let timing = &mut next.timing;
    let end = |at_ms, phase, outcome: &Option<String>, spawned, run_id: &Option<String>| {
        (phase == StepPhase::Done || terminal).then(|| AttemptEnd {
            at_ms,
            started_at_ms: spawned,
            outcome: outcome.clone(),
            usage: None,
            child_run_id: run_id.clone(),
        })
    };
    for (id, step) in next.steps.iter().filter(|(_, step)| !step.reused) {
        if step.phase != StepPhase::Pending || step.attempt > 0 {
            // An item closes at its job's own end, which can fall after `now`
            // was read; the step that joins it ends no earlier.
            let ended_at = (0..step.items.len())
                .flat_map(|index| timing.attempts(&phase_id(id, Some(index)), None))
                .filter_map(|attempt| attempt.finished_at_ms)
                .fold(now, u64::max);
            timing.observe(
                phase_id(id, None),
                // Approval and `foreach` steps submit no attempt of their own.
                step.attempt.max(1),
                now,
                end(
                    ended_at,
                    step.phase,
                    &step.outcome,
                    step.spawned_at_ms,
                    &step.run_id,
                ),
            );
        }
        for (index, item) in step.items.iter().enumerate() {
            if item.attempt > 0 {
                timing.observe(
                    phase_id(id, Some(index)),
                    item.attempt,
                    now,
                    end(
                        now,
                        item.phase,
                        &item.outcome,
                        item.spawned_at_ms,
                        &item.run_id,
                    ),
                );
            }
        }
    }
    if terminal {
        for key in timing.active.keys().cloned().collect::<Vec<_>>() {
            let Some((phase, attempt)) = key.rsplit_once('/') else {
                continue;
            };
            timing.close(
                phase,
                attempt.parse().unwrap_or(1),
                AttemptEnd {
                    at_ms: now,
                    ..Default::default()
                },
            );
        }
    }
}
