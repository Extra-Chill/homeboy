//! The phase a running Cook is actually in, read from its timeline (#20632).
//!
//! A Lab-dispatched Cook keeps its last controller lifecycle phase in
//! `cook_progress` (often `provider_start`) while the runner moves on to its
//! gates. The runner's timeline spans land on the owner run as they are
//! recorded, so the latest span that started after the lifecycle phase began
//! names the phase that is running now. Read-only: status reads it, nothing
//! here writes.

use chrono::{DateTime, Utc};
use serde::Serialize;

use homeboy_engine_primitives::phase_timing::{
    owner_phase, PhaseSpan, PhaseStatus, TransferProgress,
};

use super::cook_activity::format_duration;
use crate::agent_task_lifecycle::{AgentTaskLifecycleStore, AgentTaskRunRecord};

pub const COOK_TIMELINE_PHASE_SCHEMA: &str = "homeboy/cook-timeline-phase/v1";

/// The running phase of a Cook whose timeline outran its lifecycle phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CookTimelinePhase {
    pub schema: &'static str,
    /// Generic owner phase of the latest span (`gate`, `stage`, `provider`).
    pub phase: String,
    /// The latest span on the timeline (`gate.lab.materialize.prepare.delta`).
    pub step: String,
    /// `gate: lab.materialize.prepare.delta`
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transfer: Option<TransferProgress>,
    /// When the current owner phase began on the timeline.
    pub phase_started_at: String,
    pub phase_elapsed_seconds: u64,
    /// Since the run was submitted, when that is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_elapsed_seconds: Option<u64>,
    /// The last recorded lifecycle phase this timeline phase supersedes.
    pub lifecycle_phase: String,
}

/// `gate: lab.materialize.prepare.delta for 12m40s (total 15m02s)`
fn status_line(label: &str, elapsed: u64, total: Option<u64>) -> String {
    let mut line = format!("{label} for {}", format_duration(elapsed));
    if let Some(total) = total {
        line.push_str(&format!(" (total {})", format_duration(total)));
    }
    line
}

/// The `--human` phase text for a serialized [`CookTimelinePhase`].
pub fn cook_timeline_phase_line(phase: &serde_json::Value) -> Option<String> {
    serde_json::from_value::<CookTimelinePhaseLine>(phase.clone())
        .ok()
        .map(|phase| phase.render())
}

#[derive(serde::Deserialize)]
struct CookTimelinePhaseLine {
    label: String,
    phase_elapsed_seconds: u64,
    total_elapsed_seconds: Option<u64>,
}

impl CookTimelinePhaseLine {
    fn render(&self) -> String {
        status_line(
            &self.label,
            self.phase_elapsed_seconds,
            self.total_elapsed_seconds,
        )
    }
}

/// [`cook_timeline_phase_at`] against `record`'s recorded timeline. An
/// unreadable timeline is an absent observation.
pub fn cook_timeline_phase_in_store(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    now: DateTime<Utc>,
) -> Option<CookTimelinePhase> {
    if record.state().is_terminal() {
        return None;
    }
    let spans = store
        .open_observation_readonly()
        .ok()?
        .phase_spans(&record.run_id)
        .ok()?
        .spans;
    cook_timeline_phase_at(record, &spans, now)
}

/// The phase `spans` show running after `record`'s last lifecycle phase
/// began, or `None` when the timeline recorded nothing since then.
pub fn cook_timeline_phase_at(
    record: &AgentTaskRunRecord,
    spans: &[PhaseSpan],
    now: DateTime<Utc>,
) -> Option<CookTimelinePhase> {
    let progress = record.metadata.get("cook_progress")?;
    let lifecycle_phase = progress["phase"]
        .as_str()
        .map(str::trim)
        .filter(|phase| !phase.is_empty())?;
    let lifecycle_started = progress["phase_started_at"]
        .as_str()
        .or_else(|| progress["updated_at"].as_str())
        .and_then(parse)?;
    let since_lifecycle: Vec<(DateTime<Utc>, &PhaseSpan)> = spans
        .iter()
        .filter_map(|span| Some((parse(&span.started_at)?, span)))
        .filter(|(started, _)| *started >= lifecycle_started)
        .collect();
    // The most recently started step; among steps that started together the
    // most specific one names what runs.
    let base_gate = crate::agent_task_lifecycle::cook_base_gate(record);
    if base_gate
        .as_ref()
        .is_some_and(|gate| matches!(gate.state.as_str(), "queued" | "waiting_for_lock"))
    {
        return None;
    }
    let (latest_started, latest) = since_lifecycle
        .iter()
        .filter(|(_, span)| base_gate.is_none() || span.status == PhaseStatus::Running)
        .max_by_key(|(started, span)| (*started, span.id.matches('.').count()))?;
    let transfer = TransferProgress::from_span(latest);
    if let Some(gate) = base_gate {
        let detail = if let Some(step) = latest.id.strip_prefix("gate.lab.materialize.") {
            let runner = gate.runner_id.as_deref().or_else(|| record.runner_id());
            materialization_detail(step, runner, transfer)
        } else if latest.id == "stage.baseline_gate_admission.hydration" {
            "setting up dependencies locally".to_string()
        } else {
            return None;
        };
        let phase = crate::agent_task_lifecycle::BASE_GATES_PHASE;
        return Some(CookTimelinePhase {
            schema: COOK_TIMELINE_PHASE_SCHEMA,
            phase: phase.to_string(),
            step: latest.id.clone(),
            label: format!("{phase}: {detail}"),
            transfer,
            phase_started_at: latest.started_at.clone(),
            phase_elapsed_seconds: seconds_between(*latest_started, now),
            total_elapsed_seconds: parse(&record.submitted_at).map(|at| seconds_between(at, now)),
            lifecycle_phase: lifecycle_phase.to_string(),
        });
    }
    let phase = owner_phase(&latest.id).to_string();
    let phase_started = since_lifecycle
        .iter()
        .filter(|(_, span)| owner_phase(&span.id) == phase)
        .map(|(started, _)| *started)
        .min()?;
    let label = match latest.id.strip_prefix(&format!("{phase}.")) {
        Some(step) => format!("{phase}: {step}"),
        None => phase.clone(),
    };
    Some(CookTimelinePhase {
        schema: COOK_TIMELINE_PHASE_SCHEMA,
        phase,
        step: latest.id.clone(),
        label,
        transfer,
        phase_started_at: phase_started.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        phase_elapsed_seconds: seconds_between(phase_started, now),
        total_elapsed_seconds: parse(&record.submitted_at)
            .map(|submitted| seconds_between(submitted, now)),
        lifecycle_phase: lifecycle_phase.to_string(),
    })
}

fn materialization_detail(
    step: &str,
    runner: Option<&str>,
    transfer: Option<TransferProgress>,
) -> String {
    let dependency_setup = matches!(
        step,
        "dependency_hydration" | "dependency_hydration_observation"
    );
    let mut detail = if dependency_setup {
        "setting up dependencies".to_string()
    } else {
        "materializing source".to_string()
    };
    if let Some(runner) = runner {
        detail.push_str(&format!(" on {runner}"));
    }
    if dependency_setup {
        return detail;
    }
    let step = match step {
        "prepare.delta" => "preparing delta",
        "transfer.plan" => "planning transfer",
        "runner_fetch" => "fetching commits",
        "checkout" => "checkout",
        "transfer" => "transfer",
        _ => "preparing",
    };
    detail.push_str(&format!(": {step}"));
    if let Some(transfer) = transfer {
        let sent = transfer.bytes_sent as f64 / 1_000_000.0;
        let total = transfer.bytes_total as f64 / 1_000_000.0;
        detail.push_str(&format!(" {sent:.1}/{total:.1} MB"));
        if transfer.elapsed_ms > 0 && transfer.bytes_sent > 0 {
            let rate = sent / (transfer.elapsed_ms as f64 / 1000.0);
            detail.push_str(&format!(", {rate:.1} MB/s"));
            if sent < total {
                let eta = ((total - sent) / rate).ceil() as u64;
                detail.push_str(&format!(", ETA {}", format_duration(eta)));
            }
        }
    }
    detail
}

fn seconds_between(from: DateTime<Utc>, to: DateTime<Utc>) -> u64 {
    (to - from).num_seconds().max(0) as u64
}

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}
