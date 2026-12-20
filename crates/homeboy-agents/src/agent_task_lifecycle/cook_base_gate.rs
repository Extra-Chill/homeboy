//! Where a Cook is in its pre-agent base gates (#20225).
//!
//! Base-gate admission checks the base before the agent starts, skipping gates
//! that only measure changes since that base. It reports each gate to
//! `cook_progress` as typed evidence: which
//! gate, on which runner, the `lab-gate-…` run carrying it and whether that
//! run is queued in Lab admission or running. [`cook_base_gate`] is the one
//! reader of that evidence. The control-plane phase, `live_phase`, the
//! progress line, the pre-provider wait and `diagnose` all project it, so they
//! cannot disagree about a Cook waiting on its base gates.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::AgentTaskRunRecord;

/// The `cook_progress` phase base-gate admission runs under.
pub const BASE_GATE_ADMISSION_PROGRESS_PHASE: &str = "baseline_gate_admission";

/// The projected phase of a Cook running or waiting on its base gates.
pub const BASE_GATES_PHASE: &str = "base_gates";

/// The base gate a non-terminal Cook is on, from its recorded admission
/// evidence. Fields are `None` until admission reports a gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CookBaseGate {
    /// `queued` (waiting for capacity), `preparing`, `running` (command
    /// spawned), `waiting_for_lock`, `reused`, `skipped`, or `admitting` before any
    /// gate reported.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lab_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_job_id: Option<String>,
    /// The Lab admission reason holding a queued gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    /// Why admission skipped this gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The Cook holding the base-gate lock this one waits on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_started_at: Option<String>,
}

/// The base gate `record` is on, or `None` when it is terminal or past
/// base-gate admission. Evidence observed before the phase began belongs to
/// an earlier pass and is not reported.
pub fn cook_base_gate(record: &AgentTaskRunRecord) -> Option<CookBaseGate> {
    if record.state().is_terminal() {
        return None;
    }
    let progress = record.metadata.get("cook_progress")?;
    if progress["phase"] != BASE_GATE_ADMISSION_PROGRESS_PHASE {
        return None;
    }
    let text = |value: &Value| value.as_str().map(str::to_string);
    let phase_started_at =
        text(&progress["phase_started_at"]).or_else(|| text(&progress["updated_at"]));
    let evidence = progress
        .pointer("/activity/baseline_gate_admission")
        .filter(|_| {
            match (
                progress["activity_observed_at"].as_str().and_then(parse),
                phase_started_at.as_deref().and_then(parse),
            ) {
                (Some(observed), Some(started)) => observed >= started,
                _ => true,
            }
        })
        .unwrap_or(&Value::Null);
    Some(CookBaseGate::from_evidence(evidence, phase_started_at))
}

impl CookBaseGate {
    /// Read one `baseline_gate_admission` evidence value as admission reports it.
    pub fn from_evidence(evidence: &Value, phase_started_at: Option<String>) -> Self {
        let text = |value: &Value| value.as_str().map(str::to_string);
        Self {
            state: text(&evidence["state"]).unwrap_or_else(|| "admitting".to_string()),
            gate: text(&evidence["command"]),
            gate_index: evidence["gate_index"].as_u64(),
            gate_count: evidence["gate_count"].as_u64(),
            runner_id: text(&evidence["runner_id"]),
            lab_run_id: text(&evidence["lab_run_id"]),
            runner_job_id: text(&evidence["runner_job_id"]),
            waiting_for: text(&evidence["waiting_for"]),
            reason: text(&evidence["reason"]),
            holder: Some(evidence["holder"].clone()).filter(|holder| !holder.is_null()),
            phase_started_at,
        }
    }

    /// What the base gate is doing, without the phase or elapsed time:
    /// `` baseline gate 1/2 `cargo test` on homeboy-lab, Lab run lab-gate-1 queued (gate_load) ``.
    pub fn detail(&self) -> String {
        let gate = self.gate.as_deref().map(|gate| format!("`{gate}`"));
        if self.state == "waiting_for_lock" {
            let holder = self.holder.as_ref().unwrap_or(&Value::Null);
            let holder = holder["cook_id"]
                .as_str()
                .map(|cook| match holder["run_id"].as_str() {
                    Some(run) if run != cook => format!("local Cook {cook} (run {run})"),
                    _ => format!("local Cook {cook}"),
                })
                .unwrap_or_else(|| "another Cook".to_string());
            return format!(
                "baseline gate lock on {} held by {holder}",
                gate.as_deref().unwrap_or("base gates")
            );
        }
        let Some(gate) = gate else {
            return "baseline gate admission".to_string();
        };
        let mut detail = match self.gate_index.zip(self.gate_count) {
            Some((index, count)) => format!("baseline gate {index}/{count} {gate}"),
            None => format!("baseline gate {gate}"),
        };
        if let Some(runner) = &self.runner_id {
            detail.push_str(&format!(" on {runner}"));
        }
        match &self.lab_run_id {
            Some(run) => detail.push_str(&format!(", Lab run {run} {}", self.state)),
            None => detail.push_str(&format!(", {}", self.state)),
        }
        if let Some(reason) = match self.state.as_str() {
            "queued" => self.waiting_for.as_deref(),
            "skipped" => self.reason.as_deref(),
            _ => None,
        } {
            detail.push_str(&format!(" ({reason})"));
        }
        detail
    }

    /// The one progress line status, `live_phase` and `diagnose` print:
    /// `` base_gates: baseline gate 1/2 `cargo test` on homeboy-lab, Lab run lab-gate-1 queued (4.2m) ``.
    pub fn summary(&self, now: DateTime<Utc>) -> String {
        let mut summary = format!("{BASE_GATES_PHASE}: {}", self.detail());
        if let Some(seconds) = self
            .phase_started_at
            .as_deref()
            .and_then(parse)
            .map(|at| (now - at).num_seconds().max(0))
        {
            summary.push_str(&format!(" ({:.1}m)", seconds as f64 / 60.0));
        }
        summary
    }
}

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}
