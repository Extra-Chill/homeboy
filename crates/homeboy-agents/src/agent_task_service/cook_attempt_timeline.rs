//! Per-attempt Cook timeline for `agent-task status` (#17893).
//!
//! Derived read-only from what each attempt already recorded: its phase spans,
//! classified by the shared Cook usage buckets (the same classification
//! `runs show` / `runs profile` use), and its persisted gate reports. A field
//! with no recorded data is absent, never zero.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use homeboy_engine_primitives::phase_timing::{PhaseSpan, PhaseStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent_task_gate::phases::{
    format_minutes, slowest_gate_phase, AgentTaskGatePhase, MAX_GATE_PHASES,
};
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
use homeboy_core::Result;

/// One Cook attempt's wall time by stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookAttemptTiming {
    pub attempt: u32,
    /// Admission waits (`admit*`, pre-provider scheduler time, Lab admission/acceptance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_ms: Option<u64>,
    /// Pre-dispatch gate work: readiness probes, and repro checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_dispatch_gates_ms: Option<u64>,
    /// Lab source materialization before the runner accepted the attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materialize_ms: Option<u64>,
    /// The rest of the `setup` usage bucket (workspace staging and other
    /// controller startup) once the stages above are split out (#19554).
    #[serde(default, alias = "queued_ms", skip_serializing_if = "Option::is_none")]
    pub setup_ms: Option<u64>,
    /// The `agent` usage bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_ms: Option<u64>,
    /// Executed gate commands from the attempt's gate reports, else the
    /// `verify` usage bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_ms: Option<u64>,
    /// The slowest phase any of the attempt's gates reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slowest_gate_phase: Option<AgentTaskGatePhase>,
    /// The `finalize` usage bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalize_ms: Option<u64>,
    /// Exclusive recorded wall time by phase and durable step ID. The `gate`
    /// steps include setup/replay, unlike the gate command total in `gate_ms`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub phase_steps: BTreeMap<String, Vec<CookPhaseStepTiming>>,
    /// Non-overlapping wall time by Cook phase, including a live gate hold.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub phase_totals_ms: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The first failed gate's failure summary, so a `gate_failed` attempt
    /// says why without opening its gate reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookPhaseStepTiming {
    pub id: String,
    pub wall_ms: u64,
}

impl CookAttemptTiming {
    fn step_summary(&self, phase: &str) -> String {
        self.phase_steps
            .get(phase)
            .and_then(|steps| steps.first())
            .map(|step| format!(" ({} {})", step.id, format_minutes(step.wall_ms)))
            .unwrap_or_default()
    }

    /// `attempt 2: admission 0.3m · gates 76.0m · materialize 12.0m · setup 0.4m · agent 3.6m · gate 4.8m (slowest: acceptance 3.6m) · finalize 1.1m → passed`
    ///
    /// `None` when the attempt recorded no timing: a line without timing is
    /// noise in human status and diagnose output.
    pub fn summary_line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.phase_totals_ms.is_empty() {
            parts.push(format!(
                "phases: {}",
                COOK_PHASES
                    .iter()
                    .filter_map(|phase| {
                        self.phase_totals_ms.get(*phase).map(|ms| {
                            format!(
                                "{phase} {}",
                                crate::agent_task_gate::gate_duration(u128::from(*ms))
                            )
                        })
                    })
                    .collect::<Vec<_>>()
                    .join(" · ")
            ));
        }
        for (label, ms) in [
            ("admission", self.admission_ms),
            ("gates", self.pre_dispatch_gates_ms),
            ("materialize", self.materialize_ms),
            ("setup", self.setup_ms),
            ("agent", self.agent_ms),
        ] {
            if let Some(ms) = ms {
                parts.push(format!(
                    "{label} {}{}",
                    format_minutes(ms),
                    self.step_summary(label)
                ));
            }
        }
        if let Some(ms) = self.gate_ms {
            let slowest = self
                .slowest_gate_phase
                .as_ref()
                .map(|phase| {
                    format!(
                        " (slowest: {} {})",
                        phase.name,
                        format_minutes(phase.elapsed_ms)
                    )
                })
                .unwrap_or_default();
            parts.push(format!("gate {}{slowest}", format_minutes(ms)));
        }
        // The gate phase's total, not only its largest step: reading the step
        // as the total hid most of the gate wall time (#20431).
        if let Some(steps) = self.phase_steps.get("gate") {
            let total = steps.iter().map(|step| step.wall_ms).sum();
            parts.push(format!(
                "gate wall {}{}",
                format_minutes(total),
                self.step_summary("gate")
            ));
        }
        if let Some(ms) = self.finalize_ms {
            parts.push(format!(
                "finalize {}{}",
                format_minutes(ms),
                self.step_summary("finalize")
            ));
        }
        if parts.is_empty() {
            return None;
        }
        let mut line = format!("attempt {}: {}", self.attempt, parts.join(" · "));
        if let Some(outcome) = &self.outcome {
            line.push_str(&format!(" → {outcome}"));
        }
        if let Some(reason) = &self.outcome_reason {
            line.push_str(&format!(" ({reason})"));
        }
        Some(line)
    }
}

/// Every recorded attempt of `cook_id`, in attempt order. Empty when the id
/// names no Cook. Opens the stores read-only and writes nothing. Provider
/// executions still running are billed up to `now`.
pub fn cook_attempt_timeline_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<CookAttemptTiming>> {
    let Ok(index) = store.read_cook_index(cook_id) else {
        return Ok(Vec::new());
    };
    let mut attempts = index.attempts;
    attempts.sort_by_key(|attempt| attempt.attempt);
    // A re-registered attempt keeps its latest run.
    attempts.dedup_by(|later, earlier| {
        if later.attempt == earlier.attempt {
            std::mem::swap(later, earlier);
            true
        } else {
            false
        }
    });
    let observation = store.open_observation_readonly()?;
    attempts
        .iter()
        .map(|attempt| {
            let mut spans = observation.phase_spans(&attempt.run_id)?.spans;
            let record = store.read_record_bounded(&attempt.run_id).ok();
            let promotion = record.as_ref().and_then(|record| {
                super::recorded_promotion_report(record.cook_delivery())
                    .ok()
                    .flatten()
            });
            let repro = record
                .as_ref()
                .and_then(|record| record.cook_baseline()?.repro_base.as_ref());
            remove_reused_gate_spans(&mut spans, repro, promotion.as_ref());
            project_provider_boundary(&mut spans, record.as_ref(), now);
            let mut timing = attempt_timing(
                attempt.attempt,
                &spans,
                promotion.as_ref(),
                record.as_ref().map(record_state),
            );
            timing.phase_totals_ms = cook_phase_totals(spans, record.as_ref(), now);
            Ok(timing)
        })
        .collect()
}

/// [`cook_attempt_timeline_in_store`] against the environment's stores.
pub fn cook_attempt_timeline(cook_id: &str) -> Result<Vec<CookAttemptTiming>> {
    cook_attempt_timeline_in_store(
        &AgentTaskLifecycleStore::from_environment()?,
        cook_id,
        chrono::Utc::now(),
    )
}

fn record_state(record: &crate::agent_task_lifecycle::AgentTaskRunRecord) -> String {
    // A candidate latched recoverable while its gates still run is gating,
    // not finished (#19108).
    if crate::agent_task_lifecycle::live_gate_owner(record).is_some() {
        return "gating".to_string();
    }
    serde_json::to_value(record.state())
        .ok()
        .and_then(|state| state.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

/// A cached verdict retains the original command's measurement as evidence.
/// Exclude that measurement if carried on the timeline, not the repro or
/// roundtrip span that measured the work of obtaining it on this attempt.
fn remove_reused_gate_spans(
    spans: &mut Vec<PhaseSpan>,
    repro: Option<&super::CookReproBaseEvidence>,
    promotion: Option<&Value>,
) {
    let base = repro
        .into_iter()
        .flat_map(|repro| &repro.results)
        .filter_map(|result| {
            let gate = &result.gate;
            let verdict = gate.verdict.as_ref().filter(|verdict| verdict.reused)?;
            Some((
                gate.environment.phase_name.as_deref()?,
                verdict.elapsed_ms as f64,
            ))
        });
    let candidate = promotion_gates(promotion).filter_map(|gate| {
        let verdict = gate.get("verdict")?;
        if verdict["reused"] != true {
            return None;
        }
        Some((
            gate.pointer("/environment/phase_name")?.as_str()?,
            verdict["elapsed_ms"].as_f64()?,
        ))
    });
    let copied: Vec<_> = base.chain(candidate).collect();
    spans.retain(|span| {
        !copied.iter().any(|&(id, ms)| {
            span.id == id
                && span.duration_ms.map_or_else(
                    || {
                        span.usage
                            .as_ref()
                            .is_some_and(|usage| usage.wall_ms as f64 == ms)
                    },
                    |wall| wall.trunc() == ms,
                )
        })
    });
}

fn is_provider_run(id: &str) -> bool {
    matches!(id, "provider.command" | "stage.lab.observe.runner.execute")
}

fn project_provider_boundary(
    spans: &mut Vec<PhaseSpan>,
    record: Option<&crate::agent_task_lifecycle::AgentTaskRunRecord>,
    now: chrono::DateTime<chrono::Utc>,
) {
    let parse = |time: &str| chrono::DateTime::parse_from_rfc3339(time).ok();
    // A terminal attempt may still list an interrupted execution as running.
    // Never age it across the wait between recoveries (#19788).
    for entry in record
        .filter(|record| !record.state().is_terminal())
        .into_iter()
        .flat_map(|record| record.provider_executions())
        .filter(|entry| entry.is_running())
    {
        let Some(started) = parse(&entry.started_at) else {
            continue;
        };
        spans.push(wall_span(
            "provider.command",
            entry.started_at.clone(),
            (now.fixed_offset() - started).num_milliseconds().max(0) as f64,
        ));
    }
    let provider_start = spans
        .iter()
        .filter(|span| is_provider_run(&span.id) && span.status != PhaseStatus::Skipped)
        .filter_map(|span| parse(&span.started_at))
        .min();
    let Some(provider_start) = provider_start else {
        return;
    };
    spans.retain_mut(|span| {
        // Once we have the execution clock, its scheduler/transport envelopes
        // are not additional agent work. They can include setup and gates.
        if matches!(
            span.id.as_str(),
            "provider"
                | "cook.dispatch_provider"
                | "stage.lab.observe"
                | "stage.lab.remote_run"
                | "stage.lab.wait_for_runner_job"
                | "cook"
                | "cook.execution"
                | "runner.execution"
        ) {
            return false;
        }
        if setup_stage(&span.id) == Some(SetupStage::Admission) || cook_phase(&span.id) == Some(0) {
            if let Some(start) = parse(&span.started_at) {
                // `schedule` times the entire scheduler pass. Its prefix up
                // to provider start is admission; its tail owns no phase.
                let before_provider =
                    (provider_start - start).num_microseconds().unwrap_or(0) as f64 / 1_000.0;
                if before_provider <= 0.0 {
                    return false;
                }
                if let Some(ms) = &mut span.duration_ms {
                    *ms = ms.min(before_provider);
                } else if let Some(usage) = &span.usage {
                    span.duration_ms = Some((usage.wall_ms as f64).min(before_provider));
                } else if span.status == PhaseStatus::Running {
                    return false; // An open admission wait is stale once the provider starts.
                }
            }
        }
        true
    });
}

fn wall_span(id: &str, started_at: String, ms: f64) -> PhaseSpan {
    PhaseSpan {
        id: id.into(),
        attempt_id: None,
        status: PhaseStatus::Running,
        duration_ms: Some(ms),
        started_at,
        homeboy_version: String::new(),
        usage: None,
        blocking_reason: None,
        child_run_id: None,
        attributes: BTreeMap::new(),
    }
}

fn promotion_gates(promotion: Option<&Value>) -> impl Iterator<Item = &Value> {
    promotion
        .and_then(|report| report.get("deterministic_gates"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn attempt_timing(
    attempt: u32,
    spans: &[PhaseSpan],
    promotion: Option<&Value>,
    state: Option<String>,
) -> CookAttemptTiming {
    use homeboy_core::performance_hotspots::{exclusive_wall_ms, span_class, USAGE_BUCKETS};
    // Elapsed time each bucket owned, with the `setup` bucket split by the
    // durable phase spans the run recorded so admission, pre-dispatch gates
    // and Lab materialization are not all reported as "queued" (#19554).
    // Overlapping spans count once, so the stages never sum past the
    // attempt's wall time (#19671).
    let owned = exclusive_wall_ms(spans, |span| {
        let stage = setup_stage(&span.id);
        // Keep the existing phase precedence, then prefer more specific
        // steps to enclosing spans within that phase.
        (
            !is_provider_run(&span.id)
                && !span.id.starts_with("provider.model")
                && !span.id.starts_with("provider.tool."),
            span_class(&span.id),
            stage.is_none(),
            stage,
            Reverse(span.id.matches('.').count()),
            span.id.as_str(),
        )
    });
    let mut buckets = BTreeMap::<&str, f64>::new();
    let mut stages = BTreeMap::<SetupStage, f64>::new();
    let mut phase_steps = BTreeMap::<String, Vec<CookPhaseStepTiming>>::new();
    let positive = |ms: f64| {
        let ms = ms.round();
        (ms > 0.0).then_some(ms as u64)
    };
    for ((_, class, _, stage, _, id), ms) in owned {
        let bucket = USAGE_BUCKETS[class.bucket];
        if let Some(stage) = stage {
            *stages.entry(stage).or_default() += ms;
        } else {
            *buckets.entry(bucket).or_default() += ms;
        }
        let phase = match stage {
            Some(SetupStage::Admission) => "admission",
            Some(SetupStage::PreDispatchGates) => "gates",
            Some(SetupStage::Materialize) => "materialize",
            None if bucket == "verify" => "gate",
            None => bucket,
        };
        if let Some(wall_ms) = positive(ms) {
            phase_steps
                .entry(phase.to_string())
                .or_default()
                .push(CookPhaseStepTiming {
                    id: id.to_string(),
                    wall_ms,
                });
        }
    }
    for steps in phase_steps.values_mut() {
        steps.sort_by(|a, b| b.wall_ms.cmp(&a.wall_ms).then_with(|| a.id.cmp(&b.id)));
    }
    let stage_ms = |stage: SetupStage| stages.get(&stage).copied().and_then(positive);
    let bucket_ms = |name: &str| buckets.get(name).copied().and_then(positive);
    let gates: Vec<_> = promotion_gates(promotion).collect();
    // A reused verdict's command did not run here; wall spans track the lookup.
    let executed_gate_ms = gates
        .iter()
        .filter_map(|gate| gate.get("verdict"))
        .filter(|verdict| verdict["reused"] != Value::Bool(true))
        .filter_map(|verdict| verdict["elapsed_ms"].as_u64())
        .reduce(|total, ms| total + ms);
    let phases: Vec<AgentTaskGatePhase> = gates
        .iter()
        .filter_map(|gate| {
            serde_json::from_value::<Vec<AgentTaskGatePhase>>(gate.get("phases")?.clone()).ok()
        })
        .flat_map(|phases| phases.into_iter().take(MAX_GATE_PHASES))
        .collect();
    CookAttemptTiming {
        attempt,
        admission_ms: stage_ms(SetupStage::Admission),
        pre_dispatch_gates_ms: stage_ms(SetupStage::PreDispatchGates),
        materialize_ms: stage_ms(SetupStage::Materialize),
        setup_ms: bucket_ms("setup"),
        agent_ms: bucket_ms("agent"),
        gate_ms: executed_gate_ms.or_else(|| bucket_ms("verify")),
        slowest_gate_phase: slowest_gate_phase(&phases).cloned(),
        finalize_ms: bucket_ms("finalize"),
        phase_steps,
        phase_totals_ms: BTreeMap::new(),
        outcome: gate_outcome(&gates).or(state),
        outcome_reason: gates
            .iter()
            .filter(|gate| gate["status"] == "failed")
            .find_map(|gate| gate.pointer("/failure_evidence/summary")?.as_str())
            .map(|summary| summary.chars().take(240).collect()),
    }
}

const COOK_PHASES: [&str; 7] = [
    "admission",
    "queue",
    "materialization",
    "base gate",
    "agent",
    "candidate gate",
    "publication",
];

fn cook_phase_totals(
    mut spans: Vec<PhaseSpan>,
    record: Option<&crate::agent_task_lifecycle::AgentTaskRunRecord>,
    now: chrono::DateTime<chrono::Utc>,
) -> BTreeMap<String, u64> {
    let live =
        record.and_then(|record| crate::agent_task_lifecycle::cook_live_phase_at(record, now));
    let live_wait = live
        .as_ref()
        .and_then(|phase| phase.admission_wait.as_ref());
    if let Some((since, ms)) =
        live_wait.and_then(|wait| wait.waiting_since.zip(wait.queued_ms(now)))
    {
        spans.push(wall_span("gate.queue", since.to_rfc3339(), ms as f64));
    }
    // A running observation is superseded by its completed span at the same
    // start time. Never age stale running observations on terminal attempts.
    let completed: std::collections::BTreeSet<_> = spans
        .iter()
        .filter(|span| span.status != PhaseStatus::Running)
        .map(|span| (span.id.clone(), span.started_at.clone()))
        .collect();
    let live_attempt = live.is_some() || record.is_some_and(|record| !record.state().is_terminal());
    spans.retain_mut(|span| {
        if span.status != PhaseStatus::Running || span.duration_ms.is_some() {
            return true;
        }
        if !live_attempt || completed.contains(&(span.id.clone(), span.started_at.clone())) {
            return false;
        }
        span.duration_ms = chrono::DateTime::parse_from_rfc3339(&span.started_at)
            .ok()
            .map(|start| {
                (now - start.with_timezone(&chrono::Utc))
                    .num_milliseconds()
                    .max(0) as f64
            });
        true
    });
    let mut totals = BTreeMap::new();
    for ((_, _, phase), ms) in
        homeboy_core::performance_hotspots::exclusive_wall_ms(&spans, |span| {
            let phase = cook_phase(&span.id);
            // A measured provider run wins over enclosing observations. Outside it,
            // nested queue and materialization win over gates, then admission.
            (
                !is_provider_run(&span.id),
                phase.map_or(usize::MAX, |phase| [5, 0, 1, 2, 4, 3, 6][phase]),
                phase,
            )
        })
    {
        if let Some(phase) = phase {
            *totals.entry(COOK_PHASES[phase].to_owned()).or_insert(0.0) += ms;
        }
    }
    totals
        .into_iter()
        .filter_map(|(phase, ms)| (ms.round() > 0.0).then_some((phase, ms.round() as u64)))
        .collect()
}

fn cook_phase(id: &str) -> Option<usize> {
    use homeboy_core::performance_hotspots::{span_class, USAGE_BUCKETS};
    let is = |prefix: &str| {
        id == prefix
            || id
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.'))
    };
    if is("controller.queue.wait")
        || is("stage.lab.queue_admission")
        || is("stage.lab.wait_for_acceptance")
        || is("stage.local_gate_admission")
        || is("gate.queue")
        || id.ends_with(".pressure_wait")
        || id.ends_with(".capacity_wait")
    {
        Some(1)
    } else if is("gate.lab.materialize") || setup_stage(id) == Some(SetupStage::Materialize) {
        Some(2)
    } else if is("gate.base")
        || is("stage.repro_base_check")
        || is("stage.baseline_gate_admission.gate")
    {
        Some(3)
    } else if setup_stage(id) == Some(SetupStage::Admission) || is("stage.baseline_gate_admission")
    {
        Some(0)
    } else {
        match USAGE_BUCKETS[span_class(id).bucket] {
            "agent" => Some(4),
            "verify" => Some(5),
            "finalize" => Some(6),
            _ => None,
        }
    }
}

/// The pre-provider stages carved out of the `setup` usage bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SetupStage {
    Admission,
    PreDispatchGates,
    Materialize,
}

/// Which pre-provider stage a span belongs to in the status timeline.
/// Baseline gate steps stay here even when usage classifies them as verify.
fn setup_stage(id: &str) -> Option<SetupStage> {
    let is = |name: &str| id == name || id.starts_with(&format!("{name}."));
    // Bare `admit` is a durable record commit, not an admission wait.
    if id == "provider.readiness_probe"
        || id.starts_with("admit.")
        || id == "controller.queue.wait"
        || id == "schedule"
        || is("stage.lab.queue_admission")
        || is("stage.lab.wait_for_acceptance")
    {
        Some(SetupStage::Admission)
    } else if is("stage.gate_toolchain_preflight")
        || is("stage.dependency_tool_preflight")
        || is("stage.gate_declaration_preflight")
        || is("stage.repro_base_check")
    {
        Some(SetupStage::PreDispatchGates)
    } else if is("stage.lab.materializing")
        || is("stage.lab.source_materialization")
        || is("stage.lab.materialize")
    {
        Some(SetupStage::Materialize)
    } else {
        None
    }
}

/// The attempt's gate verdict, when it reached its gates.
fn gate_outcome(gates: &[&Value]) -> Option<String> {
    let statuses: Vec<&str> = gates
        .iter()
        .filter_map(|gate| gate["status"].as_str())
        .collect();
    if statuses.is_empty() {
        return None;
    }
    let outcome = if statuses.iter().any(|status| matches!(*status, "failed")) {
        "gate_failed"
    } else if statuses
        .iter()
        .any(|status| matches!(*status, "unavailable" | "deferred"))
    {
        "gate_unavailable"
    } else {
        "passed"
    };
    Some(outcome.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_task_lifecycle::AgentTaskRunRecord;
    use homeboy_engine_primitives::phase_timing::{PhaseSpan, PhaseTimingReport};
    use homeboy_lifecycle_contract::RunExecutionState;
    use serde_json::json;

    fn record_attempt(
        store: &AgentTaskLifecycleStore,
        cook_id: &str,
        attempt: u32,
        // (id, start offset ms, duration ms) on the attempt's timeline.
        spans: &[(&str, u64, u64)],
        gates: Value,
    ) {
        let run_id = format!("{cook_id}-attempt-{attempt}");
        let mut record = AgentTaskRunRecord::new_queued(
            run_id.clone(),
            "plan".to_string(),
            store.controller_plan_path(&run_id).display().to_string(),
            "2026-11-21T00:00:00Z".to_string(),
        );
        *record.metadata_for_test() = json!({ "cook_id": cook_id });
        record.set_cook_delivery_for_test(
            json!({"artifacts": {"promotion": {"deterministic_gates": gates}}}),
        );
        record.set_state_for_test(RunExecutionState::Succeeded);
        store.write_record(&record).expect("write attempt record");
        store
            .record_cook_attempt(cook_id, attempt, &run_id)
            .expect("index attempt");
        let spans = spans
            .iter()
            .map(|(id, start, ms)| {
                let started_at =
                    chrono::DateTime::from_timestamp_millis(1_795_000_000_000 + *start as i64)
                        .unwrap()
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                serde_json::from_value::<PhaseSpan>(json!({
                    "id": id, "status": "ok", "started_at": started_at, "duration_ms": ms,
                }))
                .expect("span")
            })
            .collect();
        store
            .open_observation_initialized()
            .expect("observation store")
            .record_phase_spans(&run_id, "fixture", &PhaseTimingReport { spans })
            .expect("record spans");
    }

    fn step_entry((phase, id, wall_ms): (&str, &str, u64)) -> (String, Vec<CookPhaseStepTiming>) {
        (
            phase.to_string(),
            vec![CookPhaseStepTiming {
                id: id.to_string(),
                wall_ms,
            }],
        )
    }

    #[test]
    fn cook_attempt_timeline_attributes_only_this_attempts_work() {
        // Both the reused verdict and its copied measurement retain the old ID.
        const OLD_LINT_PHASE: &str = "gate.homeboy-lint-base-dd6cf0b48c818abf195614";
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            for (cook, spans, expected) in [
                (
                    "reused-base",
                    &[
                        ("admit.runner.wait", 0, 1_000),
                        ("stage.repro_base_check", 1_000, 19_000),
                        (OLD_LINT_PHASE, 2_000, 997_456),
                        ("provider.command", 20_000, 380_000),
                    ][..],
                    &[
                        ("admission", 1_000),
                        ("base gate", 19_000),
                        ("agent", 380_000),
                    ][..],
                ),
                (
                    "scheduler-envelope",
                    &[
                        ("admit.runner.wait", 0, 2_000),
                        ("schedule", 0, 75_000),
                        ("provider.command", 2_000, 53_000),
                        ("stage.lab.observe", 2_000, 73_000),
                        ("gate.test", 55_000, 20_000),
                    ][..],
                    &[
                        ("admission", 2_000),
                        ("agent", 53_000),
                        ("candidate gate", 20_000),
                    ][..],
                ),
            ] {
                record_attempt(&store, cook, 1, spans, json!([]));
                if cook == "reused-base" {
                    let baseline = serde_json::from_value(json!({
                        "repro_base": {
                            "schema": "homeboy/agent-task-cook-repro-base/v1",
                            "base_sha": "base",
                            "results": [{
                                "command": "HOMEBOY_LINT_BASE=dd6cf0b48c818abf1956143a1e96befe63c39fa4 homeboy review lint fixture", "exit_code": 0,
                                "status": "succeeded", "failed_on_base": false,
                                "gate": {
                                    "id": "gate-1", "command": ["homeboy", "review", "lint", "fixture"],
                                    "status": "succeeded", "exit_code": 0,
                                    "environment": {"phase_name": OLD_LINT_PHASE},
                                    "verdict": {"key": "repro", "original_run": "original",
                                        "reused": true, "elapsed_ms": 997_456, "saved_ms": 997_456}
                                }
                            }]
                        }
                    }))
                    .expect("cached repro evidence");
                    store
                        .rewrite_record_for_test(&format!("{cook}-attempt-1"), |record| {
                            record.set_cook_baseline_for_test(Some(baseline));
                        })
                        .expect("record reused baseline verdict");
                }
                let timing = &cook_attempt_timeline_in_store(&store, cook, chrono::Utc::now())
                    .expect("timeline")[0];
                let expected: BTreeMap<_, _> = expected
                    .iter()
                    .map(|&(phase, ms)| (phase.to_owned(), ms))
                    .collect();
                assert_eq!(timing.phase_totals_ms, expected, "{cook}");
                assert_eq!(timing.agent_ms, expected.get("agent").copied(), "{cook}");
                assert_eq!(
                    timing.admission_ms,
                    expected.get("admission").copied(),
                    "{cook}"
                );
                assert_eq!(
                    timing.gate_ms,
                    expected.get("candidate gate").copied(),
                    "{cook}"
                );
            }
        });
    }

    #[test]
    fn cook_attempt_timeline_splits_agent_gate_and_finalize_per_attempt() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let cook = "timeline-cook";
            record_attempt(
                &store,
                cook,
                1,
                &[
                    ("stage.workspace", 0, 24_000),
                    ("provider.command", 24_000, 216_000),
                    // `promote` contains the gate; it must not be counted again.
                    ("promote", 240_000, 300_000),
                    ("gate.test", 240_000, 100_000),
                    ("publish.aggregate", 540_000, 66_000),
                ],
                json!([
                    {"id": "gate-1", "status": "succeeded",
                     "verdict": {"elapsed_ms": 180_000, "reused": false},
                     "phases": [{"name": "tests", "elapsed_ms": 109_000},
                                {"name": "acceptance", "elapsed_ms": 216_000}]},
                    {"id": "gate-2", "status": "succeeded",
                     "verdict": {"elapsed_ms": 108_000, "reused": false}},
                    {"id": "gate-3", "status": "succeeded",
                     "verdict": {"elapsed_ms": 50_000, "reused": true}},
                ]),
            );
            record_attempt(
                &store,
                cook,
                2,
                &[
                    ("provider.command", 0, 120_000),
                    ("gate.test", 120_000, 60_000),
                ],
                json!([{"id": "gate-1", "status": "failed",
                    "failure_evidence": {"summary": "the gate modified tracked files: dist/a.mjs"}}]),
            );

            let timeline =
                cook_attempt_timeline_in_store(&store, cook, chrono::Utc::now()).expect("timeline");

            assert_eq!(
                timeline,
                vec![
                    CookAttemptTiming {
                        attempt: 1,
                        admission_ms: None,
                        pre_dispatch_gates_ms: None,
                        materialize_ms: None,
                        setup_ms: Some(24_000),
                        agent_ms: Some(216_000),
                        gate_ms: Some(288_000),
                        slowest_gate_phase: Some(AgentTaskGatePhase {
                            name: "acceptance".to_string(),
                            elapsed_ms: 216_000,
                            read_at: None,
                        }),
                        finalize_ms: Some(266_000),
                        phase_totals_ms: [
                            ("agent".into(), 216_000),
                            ("candidate gate".into(), 100_000),
                            ("publication".into(), 266_000)
                        ]
                        .into(),
                        phase_steps: [
                            step_entry(("setup", "stage.workspace", 24_000)),
                            step_entry(("agent", "provider.command", 216_000)),
                            step_entry(("gate", "gate.test", 100_000)),
                            (
                                "finalize".to_string(),
                                vec![
                                    CookPhaseStepTiming {
                                        id: "promote".to_string(),
                                        wall_ms: 200_000
                                    },
                                    CookPhaseStepTiming {
                                        id: "publish.aggregate".to_string(),
                                        wall_ms: 66_000
                                    },
                                ]
                            ),
                        ]
                        .into_iter()
                        .collect(),
                        outcome: Some("passed".to_string()),
                        outcome_reason: None,
                    },
                    CookAttemptTiming {
                        attempt: 2,
                        admission_ms: None,
                        pre_dispatch_gates_ms: None,
                        materialize_ms: None,
                        setup_ms: None,
                        agent_ms: Some(120_000),
                        gate_ms: Some(60_000),
                        slowest_gate_phase: None,
                        finalize_ms: None,
                        phase_totals_ms: [
                            ("agent".into(), 120_000),
                            ("candidate gate".into(), 60_000)
                        ]
                        .into(),
                        phase_steps: [
                            ("agent", "provider.command", 120_000),
                            ("gate", "gate.test", 60_000),
                        ]
                        .into_iter()
                        .map(step_entry)
                        .collect(),
                        outcome: Some("gate_failed".to_string()),
                        outcome_reason: Some(
                            "the gate modified tracked files: dist/a.mjs".to_string()
                        ),
                    },
                ]
            );
            assert_eq!(
                timeline[1].summary_line().unwrap(),
                "attempt 2: phases: agent 2m0s · candidate gate 1m0s · agent 2.0m (provider.command 2.0m) · gate 1.0m · gate wall 1.0m (gate.test 1.0m) → gate_failed (the gate modified tracked files: dist/a.mjs)"
            );
            let line = timeline[0].summary_line().unwrap();
            assert!(
                line.contains("gate 4.8m (slowest: acceptance 3.6m)"),
                "{line}"
            );
            assert!(
                line.contains("finalize 4.4m (promote 3.3m) → passed"),
                "{line}"
            );
            let absent = serde_json::to_value(&timeline[1]).unwrap();
            assert!(absent.get("setup_ms").is_none());
            assert!(absent.get("admission_ms").is_none());
            assert!(absent.get("finalize_ms").is_none());
            assert!(
                cook_attempt_timeline_in_store(&store, "no-such-cook", chrono::Utc::now())
                    .unwrap()
                    .is_empty()
            );
        });
    }

    #[test]
    fn cook_attempt_timeline_counts_a_running_provider_as_agent_time() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let cook = "live-agent-cook";
            let run_id = format!("{cook}-attempt-1");
            let mut record = AgentTaskRunRecord::new_queued(
                run_id.clone(),
                "plan".to_string(),
                store.controller_plan_path(&run_id).display().to_string(),
                "2026-11-21T00:00:00Z".to_string(),
            );
            let now = chrono::Utc::now();
            let started = now - chrono::Duration::minutes(25);
            *record.metadata_for_test() = json!({ "cook_id": cook });
            record.set_provider_execution_for_test(
                crate::agent_task_lifecycle::ProviderExecutionState::Running,
            );
            record.provider_executions_for_test()[0].started_at = started.to_rfc3339();
            record.set_state_for_test(RunExecutionState::Running);
            store.write_record(&record).expect("write running attempt");
            store
                .record_cook_attempt(cook, 1, &run_id)
                .expect("index attempt");

            let timeline = cook_attempt_timeline_in_store(&store, cook, now).expect("timeline");

            assert_eq!(timeline[0].agent_ms, Some(25 * 60_000));
            assert!(timeline[0].summary_line().unwrap().contains("agent 25.0m"));
        });
    }

    /// #19788: an attempt that stopped (here awaiting recovery) runs no
    /// provider, so an interrupted execution it still lists as running is not
    /// billed as agent time up to now; only its recorded provider span counts.
    #[test]
    fn cook_attempt_timeline_does_not_bill_waits_after_a_stopped_attempt_as_agent_time() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let cook = "stopped-agent-cook";
            record_attempt(
                &store,
                cook,
                1,
                &[("provider.command", 0, 180_000)],
                json!([]),
            );
            let run_id = format!("{cook}-attempt-1");
            let started = chrono::Utc::now() - chrono::Duration::hours(147);
            store
                .rewrite_record_for_test(&run_id, |record| {
                    record.set_provider_execution_for_test(
                        crate::agent_task_lifecycle::ProviderExecutionState::Running,
                    );
                    record.provider_executions_for_test()[0].started_at = started.to_rfc3339();
                    record.set_state_for_test(RunExecutionState::CandidateRecoverable);
                })
                .expect("stop attempt");

            let timeline =
                cook_attempt_timeline_in_store(&store, cook, chrono::Utc::now()).expect("timeline");

            assert_eq!(timeline[0].agent_ms, Some(180_000));
        });
    }

    #[test]
    fn cook_attempt_timeline_splits_setup_into_admission_gates_and_materialization() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let cook = "timeline-split-cook";
            // The #19554 evidence timeline: a 16 s Lab admission wait, two
            // readiness probes, a repro check, then Lab source materialization.
            record_attempt(
                &store,
                cook,
                1,
                &[
                    ("admit.runner.wait", 0, 16_000),
                    ("admit", 16_000, 2_000),
                    ("stage.gate_toolchain_preflight", 18_000, 1_000_000),
                    ("stage.dependency_tool_preflight", 1_018_000, 880_000),
                    ("stage.repro_base_check", 1_898_000, 2_651_000),
                    ("stage.repro_base_check.gate.1", 2_000_000, 60_000),
                    ("stage.lab.materializing", 4_549_000, 659_000),
                    ("stage.workspace", 5_208_000, 6_000),
                ],
                json!([]),
            );

            let timeline =
                cook_attempt_timeline_in_store(&store, cook, chrono::Utc::now()).expect("timeline");

            assert_eq!(timeline.len(), 1);
            let timing = &timeline[0];
            assert_eq!(timing.admission_ms, Some(16_000));
            assert_eq!(timing.pre_dispatch_gates_ms, Some(4_531_000));
            assert_eq!(timing.gate_ms, None);
            assert_eq!(timing.materialize_ms, Some(659_000));
            assert_eq!(timing.setup_ms, Some(8_000));
            assert_eq!(timing.agent_ms, None);
            let line = timing.summary_line().unwrap();
            assert!(!line.contains("queued"), "{line}");
            assert_eq!(timing.phase_totals_ms["admission"], 16_000);
            assert_eq!(timing.phase_totals_ms["base gate"], 2_651_000);
            assert_eq!(timing.phase_totals_ms["materialization"], 659_000);
            assert!(line.contains("base gate 44m11s"), "{line}");
        });
    }

    #[test]
    fn cook_attempt_timeline_attributes_nested_steps_without_double_counting() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let cook = "timeline-step-cook";
            record_attempt(
                &store,
                cook,
                1,
                &[
                    ("stage.gate_toolchain_preflight", 0, 600_000),
                    ("stage.gate_toolchain_preflight.lab", 0, 600_000),
                    ("admit.runner.wait", 0, 60_000),
                    ("gate.replay", 600_000, 100_000),
                    ("gate.lab.materialize", 600_000, 70_000),
                    ("gate.lab.materialize.transfer", 600_000, 30_000),
                    ("gate.lab.materialize.checkout", 630_000, 20_000),
                    ("gate.lab.materialize.dependency_hydration", 650_000, 20_000),
                    ("gate.lab.materialize.cleanup", 690_000, 10_000),
                    ("terminal.decision", 700_000, 750_000),
                    ("publish.finalization.push", 710_000, 120_000),
                    ("publish.finalization.pr", 830_000, 600_000),
                ],
                json!([]),
            );
            let timing =
                &cook_attempt_timeline_in_store(&store, cook, chrono::Utc::now()).unwrap()[0];
            assert_eq!(timing.admission_ms, Some(60_000));
            assert_eq!(timing.pre_dispatch_gates_ms, Some(540_000));
            assert_eq!(timing.finalize_ms, Some(750_000));
            let projected = serde_json::to_value(timing).unwrap();
            assert_eq!(
                projected["phase_steps"]["gates"],
                json!([
                    {"id": "stage.gate_toolchain_preflight.lab", "wall_ms": 540_000}
                ])
            );
            assert_eq!(
                projected["phase_steps"]["finalize"],
                json!([
                    {"id": "publish.finalization.pr", "wall_ms": 600_000},
                    {"id": "publish.finalization.push", "wall_ms": 120_000},
                    {"id": "terminal.decision", "wall_ms": 30_000}
                ])
            );
            let line = timing.summary_line().unwrap();
            assert_eq!(timing.gate_ms, Some(100_000));
            assert_eq!(
                projected["phase_steps"]["gate"],
                json!([
                    {"id": "gate.lab.materialize.transfer", "wall_ms": 30_000},
                    {"id": "gate.lab.materialize.checkout", "wall_ms": 20_000},
                    {"id": "gate.lab.materialize.dependency_hydration", "wall_ms": 20_000},
                    {"id": "gate.replay", "wall_ms": 20_000},
                    {"id": "gate.lab.materialize.cleanup", "wall_ms": 10_000}
                ])
            );
            assert!(
                line.contains("gate wall 1.7m (gate.lab.materialize.transfer 0.5m)"),
                "{line}"
            );
            assert!(
                line.contains("finalize 12.5m (publish.finalization.pr 10.0m)"),
                "{line}"
            );
        });
    }

    #[test]
    fn cook_attempt_timeline_does_not_bill_enclosing_lab_waits_as_setup() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let cook = "timeline-lab-wait-cook";
            const MIN: u64 = 60_000;
            // #19671: a 90 m attempt whose two concurrent 60 m Lab waits
            // enclose the remote agent run, plus overlapping staging spans.
            record_attempt(
                &store,
                cook,
                1,
                &[
                    ("admit.runner.wait", 0, MIN),
                    ("stage.workspace", MIN, 9 * MIN),
                    ("stage.lab.source_materialization", 5 * MIN, 15 * MIN),
                    ("stage.lab.source_materialization.commit", 10 * MIN, MIN),
                    ("stage.lab.observe", 20 * MIN, 60 * MIN),
                    ("stage.lab.wait_for_runner_job", 20 * MIN, 60 * MIN),
                    ("stage.lab.observe.runner.execute", 22 * MIN, 55 * MIN),
                    ("publish.aggregate", 80 * MIN, 10 * MIN),
                ],
                json!([]),
            );

            let timeline =
                cook_attempt_timeline_in_store(&store, cook, chrono::Utc::now()).expect("timeline");

            let timing = &timeline[0];
            assert_eq!(timing.admission_ms, Some(MIN));
            assert_eq!(timing.materialize_ms, Some(15 * MIN));
            assert_eq!(timing.setup_ms, Some(4 * MIN));
            assert_eq!(timing.agent_ms, Some(55 * MIN));
            assert_eq!(timing.finalize_ms, Some(10 * MIN));
            let total: u64 = [
                timing.admission_ms,
                timing.pre_dispatch_gates_ms,
                timing.materialize_ms,
                timing.setup_ms,
                timing.agent_ms,
                timing.gate_ms,
                timing.finalize_ms,
            ]
            .into_iter()
            .flatten()
            .sum();
            assert_eq!(total, 85 * MIN);
        });
    }
}
