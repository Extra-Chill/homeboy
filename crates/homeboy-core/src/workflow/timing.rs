//! Attempt timing belongs to the checkpoint, not the polling process.
use super::{InstanceState, StepPhase};
use homeboy_engine_primitives::phase_timing::{PhaseSpan, PhaseStatus, PhaseTimingReport};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowTiming {
    #[serde(default)]
    pub active: BTreeMap<String, u64>,
    #[serde(default)]
    pub completed: PhaseTimingReport,
    /// A retry may replace the current run ID before the prior span closes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub child_runs: BTreeMap<String, String>,
}

pub fn capture(next: &mut InstanceState, now: u64) {
    let mut live = BTreeMap::new();
    for (id, step) in &next.steps {
        if step.reused {
            continue;
        }
        let phase = format!("workflow.step.{id}");
        if step.phase != StepPhase::Pending || step.attempt > 0 {
            live.insert(
                phase.clone(),
                (
                    step.attempt,
                    step.phase == StepPhase::Done,
                    step.outcome.clone(),
                    step.usage.clone(),
                    step.run_id.as_deref(),
                ),
            );
        }
        for (index, item) in step.items.iter().enumerate() {
            if item.attempt > 0 {
                live.insert(
                    format!("{phase}.item.{index}"),
                    (
                        item.attempt,
                        item.phase == StepPhase::Done,
                        item.outcome.clone(),
                        item.usage.clone(),
                        item.run_id.as_deref(),
                    ),
                );
            }
        }
    }
    for (phase, (attempt, done, outcome, usage, child_run)) in live {
        // Approval has no submitted attempt; retain its waiting origin when approved.
        let key = format!("{phase}/{}", attempt.max(1));
        let old: Vec<_> = next
            .timing
            .active
            .keys()
            .filter(|k| k.starts_with(&format!("{phase}/")) && **k != key)
            .cloned()
            .collect();
        // A superseded attempt finished with the usage last recorded.
        for key in old {
            finish(&mut next.timing, &key, &phase, now, true, usage.clone());
        }
        let already = next
            .timing
            .completed
            .spans
            .iter()
            .filter(|s| s.id == phase)
            .count();
        if already >= attempt.max(1) as usize {
            continue;
        }
        next.timing.active.entry(key.clone()).or_insert(now);
        if let Some(child_run) = child_run {
            next.timing
                .child_runs
                .entry(key.clone())
                .or_insert_with(|| child_run.to_owned());
        }
        if done || next.status.is_terminal() {
            finish(
                &mut next.timing,
                &key,
                &phase,
                now,
                outcome.as_deref() != Some("succeeded"),
                done.then_some(usage).flatten(),
            );
        }
    }
    if next.status.is_terminal() {
        for key in next.timing.active.keys().cloned().collect::<Vec<_>>() {
            let phase = key
                .rsplit_once('/')
                .map(|(phase, _)| phase)
                .unwrap_or(&key)
                .to_string();
            finish(&mut next.timing, &key, &phase, now, true, None);
        }
    }
}

fn finish(
    timing: &mut WorkflowTiming,
    key: &str,
    phase: &str,
    now: u64,
    failed: bool,
    usage: Option<homeboy_engine_primitives::resource_usage::ResourceUsage>,
) {
    let child_run_id = timing.child_runs.remove(key);
    let Some(start) = timing.active.remove(key) else {
        return;
    };
    let Some(date) = chrono::DateTime::from_timestamp_millis(start as i64) else {
        return;
    };
    timing.completed.spans.push(PhaseSpan {
        id: phase.into(),
        attempt_id: None,
        status: if failed {
            PhaseStatus::Failed
        } else {
            PhaseStatus::Ok
        },
        duration_ms: Some(now.saturating_sub(start) as f64),
        started_at: date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        homeboy_version: crate::build_identity::current().version,
        usage,
        blocking_reason: None,
        child_run_id,
        attributes: Default::default(),
    });
}
