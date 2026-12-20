//! `homeboy agent-task capacity` (#15024).
//!
//! One command that reports the live capacity of every connected provider plan
//! in the configured rotation: each account, its state, remaining capacity, and
//! reset instant. It walks `agent_task.default_backend` plus every
//! `agent_task.rotation` entry, probes each route's declared readiness
//! invocation in capacity-only mode (`mode: "capacity"` — the runtime opt-in
//! that reads usage/profile endpoints without spending its bounded inference
//! probe), groups routes that report the same account-pool `scope`, and returns
//! a stable `homeboy/agent-task-capacity/v1` envelope Homeboy Desktop can
//! render as a control-plane panel.
//!
//! The command never runs provider inference. A runtime that ignores the
//! capacity mode could still run inference on its own, so this command reports
//! only what each capacity result contains — never a dispatchability verdict —
//! and a runtime that publishes no capacity is reported as `unknown` with its
//! diagnostic rather than inferred from any probe success.

use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use homeboy::agents::agent_task_dispatch_service;
use homeboy::agents::agent_task_provider::{
    evaluate_provider_capacity_with_config, AgentTaskProviderCapacityReadiness,
    AgentTaskProviderCatalog, ProviderRuntimeReadinessCache,
};

use homeboy::runner::lab_capacity::GateCpuReserve;

use super::super::CmdResult;
use super::{merge_route_provider_config, AgentTaskCapacityArgs};

/// Bounded per-route probe budget. Each readiness invocation carries its own
/// `timeout_ms`; this deadline additionally bounds the whole per-route probe
/// (including the runtime readiness layer's bounded transient retry) so one
/// stuck route cannot hold the whole rotation report hostage.
const CAPACITY_ROUTE_TIMEOUT_MS: u64 = 30_000;

/// Upper bound on walked routes so a pathological rotation config cannot fork
/// an unbounded probe fan-out.
const MAX_CAPACITY_ROUTES: usize = 64;

pub fn capacity(args: AgentTaskCapacityArgs) -> CmdResult<Value> {
    let query = json!({"backend": args.backend, "selector": args.selector, "model": args.model});
    let mut value = homeboy::core::control_plane::read_resource("capacity", &query)?;
    // Provider snapshots may be cached; host leases and queue positions must be live.
    if let Some(object) = value.as_object_mut() {
        object.insert("local_capacity".into(), local_capacity_snapshot());
    }
    Ok((value, 0))
}

/// Live host-wide local gate queue (#18555); needs no daemon transport. A
/// registry read failure is reported in place rather than failing the view.
fn local_capacity_snapshot() -> Value {
    homeboy::core::local_gate_admission::snapshot()
        .unwrap_or_else(|error| json!({"available": false, "unavailable": error.to_string()}))
}

struct ProviderCapacitySnapshot;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CapacityFilter {
    backend: Option<String>,
    selector: Option<String>,
    model: Option<String>,
}

impl homeboy::core::control_plane::ControlPlaneReadResourceProvider for ProviderCapacitySnapshot {
    fn resource_type(&self) -> &'static str {
        "capacity"
    }

    fn read(&self, query: &Value) -> homeboy::core::Result<Value> {
        let query: CapacityFilter = serde_json::from_value(query.clone()).map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "capacity.query",
                error.to_string(),
                None,
                None,
            )
        })?;
        capacity_with_catalog(
            AgentTaskCapacityArgs {
                backend: query.backend,
                selector: query.selector,
                model: query.model,
            },
            AgentTaskProviderCatalog::discover(),
        )
        .map(|(resource, _)| resource)
    }
}

pub(crate) fn register_capacity_snapshot_provider() {
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    REGISTERED.get_or_init(|| {
        homeboy::core::control_plane::register_read_resource_provider(std::sync::Arc::new(
            ProviderCapacitySnapshot,
        ));
    });
}

pub(crate) fn capacity_with_catalog(
    args: AgentTaskCapacityArgs,
    catalog: AgentTaskProviderCatalog,
) -> CmdResult<Value> {
    let routes = rotation_capacity_routes(&args);
    let catalog = std::sync::Arc::new(catalog);
    let cache = ProviderRuntimeReadinessCache::default();
    let provider_config = super::review::effective_provider_catalog_config()?;
    let deadline_unix_ms = bounded_route_deadline_unix_ms();
    let outcomes = routes
        .into_iter()
        .map(|route| {
            let catalog = std::sync::Arc::clone(&catalog);
            let mut cache = cache.clone();
            let provider_config = provider_config.clone();
            std::thread::Builder::new()
                .name("agent-task-capacity-route".to_string())
                .spawn(move || {
                    let capacity = evaluate_provider_capacity_with_config(
                        &catalog,
                        &route.backend,
                        route.selector.as_deref(),
                        route.model.as_deref(),
                        &merge_route_provider_config(&provider_config, &route.provider_config),
                        &mut cache,
                        Some(deadline_unix_ms),
                    );
                    CapacityRouteOutcome {
                        backend: route.backend,
                        selector: route.selector,
                        model: route.model,
                        capacity,
                    }
                })
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| CapacityRouteOutcome {
                        backend: String::new(),
                        selector: None,
                        model: None,
                        capacity: AgentTaskProviderCapacityReadiness::Unknown {
                            reason: "the capacity probe panicked before it could report"
                                .to_string(),
                        },
                    })
                })
                .unwrap_or_else(|_| CapacityRouteOutcome {
                    backend: String::new(),
                    selector: None,
                    model: None,
                    capacity: AgentTaskProviderCapacityReadiness::Unknown {
                        reason: "the capacity probe could not be started".to_string(),
                    },
                })
        })
        .collect::<Vec<_>>();

    let (lab_routes, lab_capacity): (Vec<_>, Vec<_>) =
        homeboy::runner::runners::list_configured_lab_runners()?
            .into_iter()
            .map(|runner| {
                let report = homeboy::runner::lab_capacity::report(&runner.id).unwrap_or_else(
                    |error| json!({ "runner_id": runner.id, "unavailable": error.to_string() }),
                );
                let admission = homeboy::runner::runners::runner_admission_snapshot(
                    &runner.id,
                    None,
                    homeboy::runner::runners::RunnerAdmissionReadiness::Configured,
                )
                .ok()
                .map(|snapshot| LabAdmissionFacts {
                    skew: snapshot.status.version_skew(),
                    // Held slots exclude queued daemon jobs, matching the
                    // `capacity_reached` predicate (#19863).
                    active_slots: snapshot
                        .summary
                        .held_slot_count
                        .or(snapshot.summary.active_job_count),
                    accepts_jobs: snapshot
                        .summary
                        .accepts_jobs
                        .unwrap_or(snapshot.summary.accepting_jobs),
                    queued_jobs: snapshot.summary.queued_job_count,
                    gate_cpu_reserve: report
                        .get("observation")
                        .and_then(GateCpuReserve::from_observation),
                    readiness_state: snapshot.summary.readiness_state,
                    reasons: snapshot.summary.reasons,
                    pressure: serde_json::to_value(snapshot.summary.pressure)
                        .unwrap_or(Value::Null),
                });
                let route = lab_route_value(
                    &runner.id,
                    runner.settings.concurrency_limit,
                    report
                        .pointer("/observation/capacity/effective_budget")
                        .and_then(Value::as_u64)
                        .map(|budget| budget as usize),
                    report.pointer("/observation/step_queue/holders"),
                    admission.as_ref(),
                );
                (route, report)
            })
            .unzip();
    let groups = group_outcomes_by_scope(outcomes);
    let next_reset = groups
        .iter()
        .filter_map(|group| next_reset_for_capacity(&route_group_capacity(group)))
        .min()
        .map(|reset| reset.to_rfc3339());
    let route_values = groups
        .iter()
        .map(|group| route_group_value(group))
        .collect::<Vec<_>>();

    Ok((
        json!({
            "schema": "homeboy/agent-task-capacity/v1",
            "generated_at": chrono::Utc::now().to_rfc3339(),
            "routes": route_values,
            "lab_routes": lab_routes,
            "lab_capacity": lab_capacity,
            "local_capacity": local_capacity_snapshot(),
            "next_reset": next_reset,
        }),
        0,
    ))
}

/// The runner admission verdict `capacity` reports: the same readiness
/// projection `runner status` and Cook admission read.
struct LabAdmissionFacts {
    skew: Option<homeboy::runner::runners::RunnerVersionSkew>,
    active_slots: Option<usize>,
    /// Daemon jobs accepted but not yet admitted to a slot (#20561).
    queued_jobs: Option<usize>,
    gate_cpu_reserve: Option<GateCpuReserve>,
    accepts_jobs: bool,
    readiness_state: Option<String>,
    reasons: Vec<String>,
    pressure: Value,
}

/// One Lab runner's slot report, computed from the same inputs Cook admission
/// uses (#17832): free slots come from the effective admission budget (the
/// configured concurrency limit, or the host default when unset), not the bare limit, and
/// `next_admission` carries the readiness verdict that would refuse or queue
/// the next Cook, with its reasons and pressure evidence. Held slots above
/// the budget are reported as `slot_leak` naming the host's holders (#20092).
fn lab_route_value(
    runner_id: &str,
    concurrency_limit: Option<usize>,
    effective_budget: Option<usize>,
    holders: Option<&Value>,
    admission: Option<&LabAdmissionFacts>,
) -> Value {
    let active = admission.and_then(|facts| facts.active_slots);
    let budget = concurrency_limit.or(effective_budget);
    let slot_free = budget
        .zip(active)
        .map(|(budget, active)| budget.saturating_sub(active));
    // The daemon's own pressure snapshot holds admission even when the
    // readiness projection still accepts (#20561).
    let pressure_held = admission.is_some_and(|facts| pressure_holds_admission(&facts.pressure));
    let refused =
        admission.is_some_and(|facts| !facts.accepts_jobs || pressure_held || slot_free == Some(0));
    // Effective: a slot that admission would refuse is not free (#19790).
    let free = slot_free.map(|free| if refused { 0 } else { free });
    let next_admission = admission.map(|facts| {
        let mut reasons = facts.reasons.clone();
        if pressure_held && !reasons.iter().any(|reason| reason == "pressure") {
            reasons.push("pressure".to_string());
        }
        if slot_free == Some(0) && !reasons.iter().any(|reason| reason == "capacity_reached") {
            reasons.push("capacity_reached".to_string());
        }
        let slots = LabSlots {
            budget,
            active,
            free: slot_free,
        };
        let hold = if refused {
            Some(lab_admission_hold(facts, &reasons, slots))
        } else {
            gate_cpu_reserve_hold(facts.gate_cpu_reserve.as_ref())
                .or_else(|| unadmitted_queue_hold(facts.queued_jobs, slots))
        };
        json!({
            "refused": refused,
            "readiness_state": facts.readiness_state,
            "hold": hold,
            "reasons": reasons,
            "pressure": facts.pressure,
        })
    });
    let slot_leak = budget
        .zip(active)
        .filter(|(budget, active)| active > budget)
        .map(|(budget, active)| {
            json!({
                "excess_slots": active - budget,
                "holders": holders.cloned().unwrap_or(Value::Null),
            })
        });
    json!({
        "runner_id": runner_id,
        "skew": admission.and_then(|facts| facts.skew.as_ref()),
        "active_slots": active,
        "slot_leak": slot_leak,
        "concurrency_limit": concurrency_limit,
        "effective_budget": budget,
        "free_slots": free,
        "queued_jobs": admission.and_then(|facts| facts.queued_jobs),
        "admissible": admission.map(|_| !refused),
        "next_admission": next_admission,
    })
}

/// The runner's slot accounting a hold explains itself against.
#[derive(Clone, Copy)]
struct LabSlots {
    budget: Option<usize>,
    active: Option<usize>,
    free: Option<usize>,
}

fn count_or_unknown(count: Option<usize>) -> String {
    count.map_or("unknown".to_string(), |n| n.to_string())
}

/// Whether the daemon's published pressure snapshot refuses admission: its own
/// `admission_reason`, or [`RunnerPressure::above`] its paired thresholds.
fn pressure_holds_admission(pressure: &Value) -> bool {
    let Ok(pressure) =
        serde_json::from_value::<homeboy::core::runner_pressure::RunnerPressure>(pressure.clone())
    else {
        return false;
    };
    pressure.admission_reason.as_deref() == Some("pressure")
        || pressure
            .pressure_thresholds
            .as_ref()
            .is_some_and(|thresholds| pressure.above(thresholds))
}

/// The constraint that refuses the next Lab admission: the binding reason
/// `AdmissionVerdict::binding_reason` picks. The detail carries the measured
/// value against its threshold.
fn lab_admission_hold(facts: &LabAdmissionFacts, reasons: &[String], slots: LabSlots) -> Value {
    let recheck = homeboy::core::runner_pressure::CAPACITY_RETRY_AFTER_SECONDS;
    let binding = homeboy::core::admission_verdict::AdmissionVerdict::binding_reason(
        reasons.iter().map(String::as_str),
    );
    let label =
        binding.and_then(homeboy::core::admission_verdict::AdmissionVerdict::blocking_label);
    if label == Some("pressure") {
        let mut detail = homeboy::core::runner_pressure::RunnerPressure::refusal_from_wait_context(
            &json!({ "pressure": facts.pressure }),
        )
        .unwrap_or_else(|| "host pressure above its admission threshold".to_string());
        if facts.pressure["load_fallback"] == true && detail.starts_with("load ") {
            detail.push_str(" (fallback threshold)");
        }
        // Free slots do not admit while pressure holds (#20561).
        if let Some(free) = slots.free.filter(|free| *free > 0) {
            detail.push_str(&format!(
                " with {free}/{} slots free",
                count_or_unknown(slots.budget)
            ));
        }
        return json!({
            "constraint": "pressure",
            "detail": detail,
            "clear_condition": "every pressure signal drops back under its threshold",
            "recheck_seconds": recheck,
        });
    }
    if label == Some("capacity") {
        return json!({
            "constraint": "slots",
            "detail": format!(
                "{} of {} slots held",
                count_or_unknown(slots.active),
                count_or_unknown(slots.budget)
            ),
            "clear_condition": "a running Lab job finishes",
            "recheck_seconds": recheck,
        });
    }
    let state = facts.readiness_state.as_deref().unwrap_or("not_accepting");
    json!({
        "constraint": "readiness",
        "detail": binding.map_or(state.to_string(), |reason| format!("{state}: {reason}")),
        "clear_condition": "the runner reports connected_ready",
        "recheck_seconds": recheck,
    })
}

fn gate_cpu_reserve_hold(reserve: Option<&GateCpuReserve>) -> Option<Value> {
    let reserve = reserve?;
    let weights = reserve
        .blocked_weights()?
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    Some(json!({
        "constraint": "gate_cpu_reserve",
        "detail": format!("gate CPU reserve {}/{}; queued gates need {weights}", reserve.reserved, reserve.cpus),
        "clear_condition": "running gates finish and release CPU weight",
        "recheck_seconds": homeboy::core::runner_pressure::CAPACITY_RETRY_AFTER_SECONDS,
    }))
}

/// Fall back to daemon admission when no observed budget explains the queue.
fn unadmitted_queue_hold(queued: Option<usize>, slots: LabSlots) -> Option<Value> {
    let queued = queued.filter(|queued| *queued > 0)?;
    let free = slots.free.filter(|free| *free > 0)?;
    Some(json!({
        "constraint": "daemon_admission",
        "detail": format!(
            "{queued} queued job(s) not admitted with {free}/{} slots free",
            count_or_unknown(slots.budget)
        ),
        "clear_condition": "the runner daemon admits its queued jobs",
        "recheck_seconds": homeboy::core::runner_pressure::CAPACITY_RETRY_AFTER_SECONDS,
    }))
}

/// One walked rotation route: backend/selector/model identity plus the
/// entry-scoped provider config overrides, deduplicated by identity.
struct CapacityRoute {
    backend: String,
    selector: Option<String>,
    model: Option<String>,
    provider_config: Value,
}

/// One probed route's capacity outcome.
struct CapacityRouteOutcome {
    backend: String,
    selector: Option<String>,
    model: Option<String>,
    capacity: AgentTaskProviderCapacityReadiness,
}

/// Walk `agent_task.default_backend` plus every `agent_task.rotation` entry,
/// deduplicated by (backend, selector, model) with first-seen order kept, then
/// apply the `--backend`/`--model`/`--selector` filters. A rotation entry
/// without a `backend` inherits the configured default, mirroring how the
/// dispatch policy resolves its initial route; an entry with neither an own
/// nor an inheritable backend is not a route.
fn rotation_capacity_routes(args: &AgentTaskCapacityArgs) -> Vec<CapacityRoute> {
    let config = homeboy::core::defaults::load_config();
    let default_backend = config.agent_task.default_backend.clone();
    let mut routes = Vec::new();
    if let Some(backend) = default_backend.clone() {
        routes.push(CapacityRoute {
            backend,
            selector: None,
            model: None,
            provider_config: Value::Null,
        });
    }
    if let Some(rotation) = agent_task_dispatch_service::configured_rotation_policy() {
        for entry in rotation.entries {
            let Some(backend) = entry.backend.or_else(|| default_backend.clone()) else {
                continue;
            };
            routes.push(CapacityRoute {
                backend,
                selector: entry.selector,
                model: entry.model,
                provider_config: entry.provider_config,
            });
        }
    }
    let mut deduped = Vec::new();
    for route in routes {
        let duplicate = deduped.iter().any(|seen: &CapacityRoute| {
            seen.backend == route.backend
                && seen.selector == route.selector
                && seen.model == route.model
        });
        if duplicate {
            continue;
        }
        deduped.push(route);
        if deduped.len() >= MAX_CAPACITY_ROUTES {
            break;
        }
    }
    // The bare default backend only stands in for "whatever that backend
    // selects"; once rotation names explicit models on it, it adds no pool.
    let modeled_backends = deduped
        .iter()
        .filter(|route| route.model.is_some())
        .map(|route| route.backend.clone())
        .collect::<Vec<_>>();
    deduped.retain(|route| {
        route.model.is_some()
            || route.selector.is_some()
            || !modeled_backends.contains(&route.backend)
    });
    deduped
        .into_iter()
        .filter(|route| {
            args.backend
                .as_deref()
                .is_none_or(|backend| route.backend == backend)
                && args
                    .selector
                    .as_deref()
                    .is_none_or(|selector| route.selector.as_deref() == Some(selector))
                && args
                    .model
                    .as_deref()
                    .is_none_or(|model| route.model.as_deref() == Some(model))
        })
        .collect()
}

fn bounded_route_deadline_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or_default()
        .saturating_add(CAPACITY_ROUTE_TIMEOUT_MS)
}

/// Group routes that report the same non-empty `scope` into one pool entry;
/// routes without a scope stay individual. First-seen order is preserved.
fn group_outcomes_by_scope(outcomes: Vec<CapacityRouteOutcome>) -> Vec<Vec<CapacityRouteOutcome>> {
    let mut groups: Vec<(Option<String>, Vec<CapacityRouteOutcome>)> = Vec::new();
    for outcome in outcomes {
        let scope = outcome
            .capacity
            .scope()
            .map(|scope| scope.to_string())
            .filter(|scope| !scope.trim().is_empty());
        match groups
            .iter_mut()
            .find(|(group_scope, _)| group_scope.is_some() && *group_scope == scope)
        {
            Some((_, members)) => members.push(outcome),
            None => groups.push((scope, vec![outcome])),
        }
    }
    groups.into_iter().map(|(_, members)| members).collect()
}

/// The capacity a route group publishes: the first probe that published
/// anything, so one failed lookup inside a shared pool cannot blank out data a
/// sibling route observed. A group where every probe came back unknown keeps
/// the first route's unknown reason.
fn route_group_capacity(group: &[CapacityRouteOutcome]) -> AgentTaskProviderCapacityReadiness {
    let first = group
        .first()
        .expect("a scope group always has at least one route");
    group
        .iter()
        .find(|member| {
            !matches!(
                member.capacity,
                AgentTaskProviderCapacityReadiness::Unknown { .. }
            )
        })
        .unwrap_or(first)
        .capacity
        .clone()
}

fn route_group_value(group: &[CapacityRouteOutcome]) -> Value {
    let first = group
        .first()
        .expect("a scope group always has at least one route");
    let mut models = Vec::new();
    for member in group {
        if let Some(model) = member.model.clone() {
            if !models.contains(&model) {
                models.push(model);
            }
        }
    }
    json!({
        "backend": first.backend,
        "selector": first.selector,
        "models": models,
        "scope": first.capacity.scope(),
        "capacity": serde_json::to_value(route_group_capacity(group)).unwrap_or(Value::Null),
    })
}

/// The soonest reset among this capacity's exhausted accounts, when any is
/// known. This is what makes "which plan frees up first" a single field.
fn next_reset_for_capacity(capacity: &AgentTaskProviderCapacityReadiness) -> Option<DateTime<Utc>> {
    let mut resets = Vec::new();
    if capacity.is_exhausted() {
        resets.extend(capacity.reset_at());
    }
    for account in capacity.accounts() {
        if account.state.trim().eq_ignore_ascii_case("exhausted") {
            if let Some(reset_at) = account.reset_at.as_deref() {
                if let Ok(reset) = DateTime::parse_from_rfc3339(reset_at) {
                    resets.push(reset.with_timezone(&Utc));
                }
            }
        }
    }
    resets.into_iter().min()
}

#[cfg(test)]
mod agent_task_capacity;
