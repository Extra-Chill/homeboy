//! Read-only status projection of the recorded timing ledger.

use std::{cmp::Reverse, collections::BTreeMap};

use chrono::{DateTime, Utc};
use homeboy_engine_primitives::phase_timing::{owner_phase, PhaseSpan, PhaseStatus};
use serde::Serialize;

use crate::agent_task_lifecycle::AgentTaskLifecycleStore;

#[derive(Debug, Serialize)]
pub struct StatusTiming {
    pub current_step: Option<CurrentStep>,
    pub phase_elapsed_ms: BTreeMap<&'static str, u64>,
}

#[derive(Debug, Serialize)]
pub struct CurrentStep {
    pub id: String,
    pub elapsed_ms: u64,
    pub retry: usize,
    pub last_error: Option<String>,
    pub phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_activity: Option<&'static str>,
}

// Ordered by precedence: a broad orchestration clock must not count the
// same wall time again when a more specific phase is running inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd)]
enum Phase {
    Admission,
    Materialize,
    Setup,
    Provider,
    Finalize,
    Verify,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::Materialize => "materialize",
            Self::Setup => "setup",
            Self::Provider => "provider",
            Self::Verify => "verify",
            Self::Finalize => "finalize",
        }
    }

    fn of(id: &str) -> Option<Self> {
        Some(match owner_phase(id) {
            "admit" | "resolve" | "admission" | "schedule" => Self::Admission,
            "materialize" => Self::Materialize,
            "setup" => Self::Setup,
            "provider" => Self::Provider,
            "gate" | "verify" => Self::Verify,
            "roundtrip" if id.starts_with("roundtrip.gate.") => Self::Verify,
            "promote" | "publish" | "finalize" | "terminal" => Self::Finalize,
            "stage" => match id.strip_prefix("stage.lab.").map(owner_phase) {
                Some(
                    "source_materialization"
                    | "materialize"
                    | "materializing"
                    | "runtime_materialization"
                    | "workspace"
                    | "runtime",
                ) => Self::Materialize,
                Some("queue_admission" | "wait_for_acceptance" | "selection" | "preflight") => {
                    Self::Admission
                }
                Some(
                    "hydrate"
                    | "hydration"
                    | "dependency_hydration"
                    | "dispatch"
                    | "provider_submission",
                ) => Self::Setup,
                Some("observe") if id == "stage.lab.observe.runner.execute" => Self::Provider,
                Some("artifact_import" | "artifact_download" | "sync_runner_result") => {
                    Self::Finalize
                }
                None if id.starts_with("stage.baseline_gate_admission")
                    || id.starts_with("stage.gate_toolchain_preflight") =>
                {
                    Self::Admission
                }
                // Remote-run/observe and deferred-dispatch spans are enclosing
                // clocks, not evidence that staging lasted until the job ended.
                _ => return None,
            },
            _ => return None,
        })
    }
}

pub fn status_timing_in_store(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    lifecycle_phase: Option<&str>,
    provisional: bool,
    now: DateTime<Utc>,
) -> Option<StatusTiming> {
    let spans = store
        .open_observation_readonly()
        .ok()?
        .phase_spans(run_id)
        .ok()?
        .spans;
    let timing = status_timing_at(&spans, lifecycle_phase, provisional, now);
    (timing.current_step.is_some() || !timing.phase_elapsed_ms.is_empty()).then_some(timing)
}

fn status_timing_at(
    spans: &[PhaseSpan],
    lifecycle_phase: Option<&str>,
    provisional: bool,
    now: DateTime<Utc>,
) -> StatusTiming {
    let now = now.timestamp_micros();
    let verifying = matches!(lifecycle_phase, Some("verifying" | "gating"));
    let observed = spans
        .iter()
        .filter_map(|span| {
            let start = DateTime::parse_from_rfc3339(&span.started_at)
                .ok()?
                .timestamp_micros();
            (start <= now && span.status != PhaseStatus::Skipped).then_some((start, span))
        })
        .collect::<Vec<_>>();
    let live = |span: &PhaseSpan, phase: Phase| {
        provisional && span.status == PhaseStatus::Running && (!verifying || phase == Phase::Verify)
    };
    let base_gates = lifecycle_phase == Some("base_gates");
    let classified = observed
        .iter()
        .filter_map(|&(start, span)| {
            let phase = Phase::of(&span.id)?;
            Some((start, span, phase))
        })
        .collect::<Vec<_>>();
    let active: Vec<_> = classified
        .iter()
        .copied()
        .filter(|&(_, span, phase)| live(span, phase))
        .collect();
    // Among branches use the newest active leaf, not an enclosing timer.
    let current_step = active
        .iter()
        .copied()
        .filter(|&(start, parent, _)| {
            !active.iter().any(|&(at, child, _)| {
                at >= start
                    && child
                        .id
                        .strip_prefix(&parent.id)
                        .is_some_and(|suffix| suffix.starts_with('.'))
            })
        })
        .max_by_key(|&(start, span, _)| (start, span.id.matches('.').count()))
        .map(|(start, span, phase)| {
            let mut prior = observed
                .iter()
                .copied()
                .filter(|&(at, previous)| {
                    at < start
                        && previous.id == span.id
                        && previous.attempt_id == span.attempt_id
                        && previous.child_run_id == span.child_run_id
                        && previous.status != PhaseStatus::Running
                })
                .collect::<Vec<_>>();
            prior.sort_by_key(|&(at, _)| at);
            let mut failures = prior
                .into_iter()
                .rev()
                .take_while(|&(_, previous)| previous.status == PhaseStatus::Failed);
            let last = failures.next();
            CurrentStep {
                id: span.id.clone(),
                elapsed_ms: (now - start) as u64 / 1000,
                retry: last.iter().count() + failures.count(),
                last_error: last.map(|(_, failed)| {
                    let cause = failed
                        .attributes
                        .get("error")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|error| error.lines().next())
                        .filter(|error| !error.trim().is_empty())
                        .unwrap_or("previous attempt failed");
                    crate::orchestration::redacted_bounded(cause, 160)
                }),
                phase: if base_gates && phase == Phase::Verify {
                    Phase::Admission.label()
                } else {
                    phase.label()
                },
                gate_activity: (phase == Phase::Verify).then(|| gate_activity(&span.id)),
            }
        });

    // Turn open intervals into samples at the read clock, then use the same
    // wall-time attribution as the attempt timeline (no nested double count).
    let timed = classified
        .into_iter()
        .filter_map(|(start, span, phase)| {
            let mut sample = span.clone();
            let elapsed_ms = (now - start) as f64 / 1000.0;
            sample.duration_ms = Some(if live(span, phase) {
                elapsed_ms
            } else {
                span.duration_ms?.min(elapsed_ms)
            });
            Some(sample)
        })
        .collect::<Vec<_>>();
    let phase_elapsed_ms = homeboy_core::performance_hotspots::exclusive_wall_ms(&timed, |span| {
        Reverse(Phase::of(&span.id).expect("only classified spans were sampled"))
    })
    .into_iter()
    .filter_map(|(Reverse(phase), ms)| {
        let ms = ms.round() as u64;
        (ms > 0).then_some((phase.label(), ms))
    })
    .collect();
    StatusTiming {
        current_step,
        phase_elapsed_ms,
    }
}

fn gate_activity(id: &str) -> &'static str {
    if id.starts_with("gate.lab.materialize")
        || id.starts_with("gate.destination_setup")
        || id.starts_with("gate.lab_wait")
        || matches!(id, "gate.lab.pressure_wait" | "gate.lab.capacity_wait")
    {
        "setup"
    } else if matches!(id, "gate" | "gate.lab") || id.starts_with("roundtrip.") {
        "pending"
    } else {
        "execution"
    }
}
