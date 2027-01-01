//! Cook lifecycle notifications.
//!
//! Cooks announce the boundaries an operator acts on, so "fan out N tasks and
//! report to my chat thread" produces addressable starts and outcomes rather
//! than silence.
//!
//! Emission is deliberately sparse. Cook already reports eight internal phases
//! (`durable_identity`, `provider_ready`, `provider_start`, `retry`,
//! `heartbeat`, `promotion`, `finalization`, terminal) plus a heartbeat every
//! fifteen seconds; forwarding that would make the destination useless. Only
//! three boundaries change what a human would *do*:
//!
//! - `durable_identity` — the first point at which the cook is addressable, so
//!   the operator can answer "what did I just start, and how do I watch it?"
//! - `retry` — the attempt budget is being consumed. Someone who intends to
//!   intervene has to know before it runs out, not after.
//! - terminal — the outcome, with the pull request link on success and the
//!   durable recovery commands on failure.
//!
//! `provider_ready`, `promotion`, `finalization`, and `heartbeat` are internal
//! progress with no decision attached, and are intentionally not delivered.

use homeboy_core::notification_payload::{
    NotifyAction, NotifyEventKind, NotifyPayload, NotifySubject,
};
use homeboy_core::notification_route::{self, NotificationRoute};
use homeboy_core::notify::{terminal_rejection_result, NotifyDelivery, NotifyEvent, NotifyOutcome};
use homeboy_core::notify_outbox::{
    self, NotifyOnceMarker, NotifyOutboxDispatch, NotifyOutboxDisposition,
};
use serde_json::{json, Map, Value};

use crate::agent_task_service::cook_external_resolution::{record_resolution, ExternalResolution};
use crate::agent_task_service::AgentTaskCookReport;

/// Generic subject class for every cook lifecycle notification.
const COOK_SUBJECT_KIND: &str = "agent_task_cook";

/// Attribution recorded on the cook-level exactly-once marker.
const COOK_TERMINAL_DELIVERED_BY: &str = "cook-controller";

/// Whether a cook lifecycle event is delivered.
///
/// Non-terminal events require an explicitly bound route. A configured
/// operations default transport is an ambient policy for "tell me when work
/// finishes"; promoting it to per-attempt progress would be a noise regression
/// for every operator who already set one. An operator who passed
/// `--notification-route` named a destination for *this* work and gets the
/// full arc.
fn should_deliver(kind: NotifyEventKind, has_explicit_route: bool) -> bool {
    kind.is_terminal() || has_explicit_route
}

/// The destination this cook's events belong to.
///
/// `notification_route::current()` is a **thread-local**, so it only answers in
/// the process and on the thread that accepted `--notification-route`. A cook
/// resumed elsewhere — operator `agent-task recover`, controller adoption, a claimed
/// continuation — starts with an empty one, which silently downgraded the whole
/// arc: `Started`/`Progress` were dropped by `should_deliver`, and the terminal
/// event went to the ambient default transport instead of the thread that
/// launched the work. The route is already persisted on the durable record, and
/// both the daemon completion backstop and `runs watch` already read it back
/// from there. A new ambient session is not an explicit override of that
/// durable destination.
///
/// # Precedence
///
/// Resolution is ordered most-explicit first, and this function implements only
/// the last two steps because the first two are already collapsed into the
/// thread-local before any command runs:
///
/// 1. **Explicit argv** — `--notification-transport` / `--notification-route`.
/// 2. **Propagated environment** — `HOMEBOY_NOTIFICATION_TRANSPORT` /
///    `HOMEBOY_NOTIFICATION_ROUTE`, written onto child processes by
///    `notification_route::child_env` and read back by
///    `notification_route::from_cli_or_env`. Steps 1 and 2 are resolved once at
///    process entry, where argv wins, and the winner is bound as the
///    thread-local this function reads.
/// 3. **Durable record** — the route persisted on the run, below.
///
/// The durable fallback is not made redundant by environment propagation. It
/// covers resumption paths that inherit neither argv nor environment from the
/// launching process — operator `agent-task recover`, controller adoption, a claimed
/// continuation — so both remain load-bearing.
fn effective_route(run_id: &str) -> Option<NotificationRoute> {
    bound_or_durable_route(|| crate::agent_task_lifecycle::durable_notification_route(run_id))
}

fn bound_or_durable_route(
    durable: impl FnOnce() -> Option<NotificationRoute>,
) -> Option<NotificationRoute> {
    if notification_route::current_resolution()
        .is_some_and(|resolution| resolution.classification == "session")
    {
        durable().or_else(notification_route::current)
    } else {
        notification_route::current().or_else(durable)
    }
}

fn deliver(event: NotifyEvent, run_id: &str) {
    let route = effective_route(run_id);
    if !should_deliver(event.kind, route.is_some()) {
        return;
    }
    // A notification is observability, never a cook failure mode. The outbox
    // preserves that exactly: enqueue is infallible from here, every storage
    // error degrades to "not queued", and nothing propagates to the cook.
    let _ = notify_outbox::dispatch_with_outbox(&event.with_route(route.as_ref()), None);
}

/// The persisted outcome of a terminal announcement withheld because the
/// Cook's tracker already shows the work resolved (`tracker_resolved`), or
/// because its workflow instance announces it (`workflow_member`).
fn suppressed_outcome(
    cook_id: &str,
    kind: NotifyEventKind,
    reason: &str,
    tracker: Option<&str>,
) -> Value {
    json!({
        "schema": "homeboy/cook-notification-delivery/v1",
        "cook_id": cook_id,
        "event_id": "terminal",
        "event_kind": kind,
        "transport": null,
        "status": "suppressed",
        "suppression_reason": reason,
        "tracker": tracker,
    })
}

/// Record a claimed terminal announcement as deliberately withheld.
fn suppress_terminal(
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    outcome: Value,
) {
    let _ = crate::agent_task_lifecycle::record_cook_terminal_notification_outcome_in_store(
        lifecycle_store,
        cook_id,
        outcome,
    );
    let _ = crate::agent_task_lifecycle::confirm_cook_terminal_notification_in_store(
        lifecycle_store,
        cook_id,
        COOK_TERMINAL_DELIVERED_BY,
        "suppressed",
    );
}

/// Whether this Cook's terminal outcome already reached the operator, or was
/// deliberately withheld. A daemon continuation reads this before and after its
/// run so a failure the run itself announced is not announced twice.
pub fn cook_terminal_announced(cook_id: &str) -> bool {
    crate::agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)
        .ok()
        .flatten()
        .is_some_and(|outcome| {
            outcome["event_id"] == "terminal"
                && matches!(
                    outcome["status"].as_str(),
                    Some("delivered" | "queued" | "suppressed")
                )
        })
}

/// What a dispatch did to the exactly-once claim it held: the marker state
/// that consumes it, or `None` when nothing durable exists and the claim must
/// be released for a later observer. Only a transport-confirmed delivery is
/// recorded as `delivered`; a durably queued event is `queued`. A transport's
/// intentional skip consumes a progress claim, but a skip must never hide a
/// terminal outcome, so a skipped terminal event releases its claim.
fn consumed_state(dispatch: &NotifyOutboxDispatch) -> Option<&'static str> {
    match dispatch.disposition {
        NotifyOutboxDisposition::Delivered => Some("delivered"),
        NotifyOutboxDisposition::Queued { .. } => Some("queued"),
        NotifyOutboxDisposition::Skipped => {
            (!dispatch.outcome.event_kind.is_terminal()).then_some("skipped")
        }
        NotifyOutboxDisposition::Dropped | NotifyOutboxDisposition::Rejected { .. } => None,
    }
}

/// The persisted, secret-safe outcome of one Cook lifecycle announcement
/// (`started` or `terminal`), read back by `agent-task status`.
fn delivery_outcome(
    cook_id: &str,
    event_id: &str,
    explicit_route: bool,
    outcome: &NotifyOutcome,
    disposition: &NotifyOutboxDisposition,
) -> Value {
    let (transport, error_class) = match &outcome.delivery {
        NotifyDelivery::NotConfigured => (None, Some("not_configured")),
        NotifyDelivery::Transport {
            transport_id,
            exit_code,
            ..
        } => (
            Some(transport_id.clone()),
            (!outcome.delivered && !outcome.skipped()).then_some(if outcome.unconfirmed() {
                "transport_unconfirmed"
            } else if exit_code.is_some() {
                "transport_rejected"
            } else {
                "transport_spawn_failed"
            }),
        ),
    };
    // `status` keeps its historical vocabulary. A failed attempt that the
    // outbox durably queued is still `queued` rather than `failed`: the
    // operator's question is "will this arrive?", and the answer changed.
    let status = if outcome.delivered {
        "delivered"
    } else if outcome.skipped() {
        "skipped"
    } else if matches!(disposition, NotifyOutboxDisposition::Queued { .. }) {
        "queued"
    } else if matches!(disposition, NotifyOutboxDisposition::Rejected { .. }) {
        "rejected"
    } else if matches!(outcome.delivery, NotifyDelivery::NotConfigured) {
        "not_configured"
    } else {
        "failed"
    };
    let outbox_entry_id = match disposition {
        NotifyOutboxDisposition::Queued { entry_id }
        | NotifyOutboxDisposition::Rejected { entry_id } => Some(entry_id.clone()),
        _ => None,
    };
    json!({
        "schema": "homeboy/cook-notification-delivery/v1",
        "cook_id": cook_id,
        "event_id": event_id,
        "event_kind": outcome.event_kind,
        "transport": transport,
        "route_classification": if explicit_route { "explicit" } else { "default" },
        "status": status,
        "error_class": error_class,
        "skip_reason": outcome.skip_reason(),
        "outbox_entry_id": outbox_entry_id,
        "transport_result": safe_transport_result(outcome.result.as_ref()),
        "rejection_reason": terminal_rejection_result(outcome.result.as_ref()).map(|rejection| rejection.reason_code),
        "validation_context": terminal_rejection_context(outcome.result.as_ref()),
    })
}

/// Transport output belongs to the transport, and may contain credentials or a
/// raw destination. Retain only generic operational fields needed for retry.
fn safe_transport_result(result: Option<&Value>) -> Option<Value> {
    const KEYS: &[&str] = &[
        "schema",
        "status",
        "reason",
        "attempts",
        "delivery_mode",
        "route_kind",
        "retryable",
        "truncated",
        "reason_code",
        "validation_code",
        "validation_field",
    ];
    let object = result?.as_object()?;
    let mut safe = Map::new();
    for key in KEYS {
        let Some(value) = object.get(*key) else {
            continue;
        };
        match value {
            Value::Bool(_) | Value::Number(_) => {
                safe.insert((*key).to_string(), value.clone());
            }
            Value::String(value) if value.len() <= 128 => {
                safe.insert((*key).to_string(), Value::String(value.clone()));
            }
            _ => {}
        }
    }
    if let Some(mode) = object
        .get("delivery")
        .and_then(|delivery| delivery["mode"].as_str())
    {
        if matches!(mode, "session" | "bot" | "webhook") {
            safe.insert("delivery_mode".to_string(), json!(mode));
        }
    }
    if let Some(reason) = object
        .get("delivery")
        .and_then(|delivery| delivery["reason"].as_str())
        .filter(|reason| reason.len() <= 128)
    {
        safe.insert("reason".to_string(), json!(reason));
    }
    if let Some(receipt) = object.get("receipt").and_then(Value::as_object) {
        let receipt: Map<String, Value> = ["exit_code", "http_status"]
            .into_iter()
            .filter_map(|key| {
                receipt
                    .get(key)
                    .filter(|value| value.is_number())
                    .map(|value| (key.to_string(), value.clone()))
            })
            .collect();
        safe.insert("receipt".to_string(), Value::Object(receipt));
    }
    // A failed attempt's classification and HTTP status say why it failed;
    // the transport's free-text message stays out.
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        let mut failure = Map::new();
        if let Some(kind) = error
            .get("kind")
            .and_then(Value::as_str)
            .filter(|kind| kind.len() <= 64)
        {
            failure.insert("kind".to_string(), json!(kind));
        }
        if let Some(status) = error.get("http_status").filter(|value| value.is_u64()) {
            failure.insert("http_status".to_string(), status.clone());
        }
        if !failure.is_empty() {
            safe.insert("error".to_string(), Value::Object(failure));
        }
    }
    (!safe.is_empty()).then_some(Value::Object(safe))
}

fn terminal_rejection_context(result: Option<&Value>) -> Option<Value> {
    let rejection = terminal_rejection_result(result)?;
    let mut context = Map::new();
    if let Some(value) = rejection.validation_code {
        context.insert("validation_code".to_string(), Value::String(value));
    }
    if let Some(value) = rejection.validation_field {
        context.insert("validation_field".to_string(), Value::String(value));
    }
    (!context.is_empty()).then_some(Value::Object(context))
}

fn cook_subject(cook_id: &str, run_id: &str, component: Option<&str>) -> NotifySubject {
    let mut subject = NotifySubject::new(COOK_SUBJECT_KIND, cook_id);
    if !run_id.is_empty() {
        subject.parent_id = Some(run_id.to_string());
    }
    subject.component = component.map(str::to_string);
    subject
}

/// Build the started payload. Separated from delivery so its content is
/// assertable without spawning a transport.
fn started_payload(
    cook_id: &str,
    run_id: &str,
    title: &str,
    component: Option<&str>,
    base: &str,
    max_attempts: u32,
    provider: &str,
) -> NotifyPayload {
    let mut payload = NotifyPayload::new(
        NotifyEventKind::Started,
        cook_subject(cook_id, run_id, component).with_phase("durable_identity"),
    )
    .with_fact("Base", base)
    .with_fact("Provider", provider)
    .with_fact("Attempt budget", max_attempts.to_string());
    // A Cook admitted without a task title is still named by its id, so the
    // start never renders as a bare ` — started`.
    let title = if title.trim().is_empty() {
        cook_id
    } else {
        title
    };
    payload.title = Some(terminal_work::work_title(component, title, "started"));
    payload
}

/// The cook now has a durable identity and is addressable.
pub(crate) fn cook_started(
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
    title: &str,
    component: Option<&str>,
    base: &str,
    max_attempts: u32,
    provider: &str,
) {
    // Re-entry through an existing recipe reaches this boundary too. Claim by
    // Cook identity, not attempt or recipe creation: a crash or a rejected
    // delivery may retry, but a delivered (or queued) start must not be
    // announced again.
    let Some(route) = bound_or_durable_route(|| {
        crate::agent_task_lifecycle::durable_notification_route_in_store(lifecycle_store, run_id)
    }) else {
        return;
    };
    if !lifecycle_store
        .claim_cook_started_notification(cook_id)
        .unwrap_or(false)
    {
        return;
    }
    let payload = started_payload(
        cook_id,
        run_id,
        title,
        component,
        base,
        max_attempts,
        provider,
    );
    let event = NotifyEvent::lifecycle(NotifyEventKind::Started, cook_id, "started")
        .with_title(payload.title.clone().unwrap_or_default())
        .with_payload(payload);
    let dispatch = notify_outbox::dispatch_with_outbox(
        &event.with_route(Some(&route)),
        Some(NotifyOnceMarker::new(
            COOK_SUBJECT_KIND,
            cook_id,
            "cook-started",
        )),
    );
    // Until the Cook has a terminal outcome, the start's outcome is the one
    // `agent-task status` reports, so a rejected route is visible while the
    // Cook runs rather than only in the transport's dead letters.
    let terminal_recorded = lifecycle_store
        .read_cook_notification_outcome(cook_id)
        .ok()
        .flatten()
        .is_some_and(|outcome| outcome["event_id"] == "terminal");
    if !terminal_recorded {
        let _ = lifecycle_store.write_cook_notification_outcome(
            cook_id,
            &delivery_outcome(
                cook_id,
                "started",
                true,
                &dispatch.outcome,
                &dispatch.disposition,
            ),
        );
    }
    match consumed_state(&dispatch) {
        Some(state) => {
            let _ = lifecycle_store.confirm_cook_started_notification(cook_id, state);
        }
        None => {
            let _ = lifecycle_store.release_cook_started_notification_claim(cook_id);
        }
    }
}

fn retry_payload(
    cook_id: &str,
    run_id: &str,
    component: Option<&str>,
    attempt: u32,
    max_attempts: u32,
) -> NotifyPayload {
    let mut payload = NotifyPayload::new(
        NotifyEventKind::Progress,
        cook_subject(cook_id, run_id, component).with_phase("retry"),
    )
    .with_fact("Reason", "the previous attempt did not pass its gates");
    payload.title = Some(terminal_work::retry_title(
        cook_id,
        component,
        attempt,
        max_attempts,
    ));
    payload
}

/// A gate-feedback retry is consuming the attempt budget.
pub(crate) fn cook_retrying(
    cook_id: &str,
    run_id: &str,
    component: Option<&str>,
    attempt: u32,
    max_attempts: u32,
) {
    let payload = retry_payload(cook_id, run_id, component, attempt, max_attempts);
    deliver(
        NotifyEvent::lifecycle(NotifyEventKind::Progress, cook_id, "retrying")
            .with_title(payload.title.clone().unwrap_or_default())
            .with_payload(payload),
        run_id,
    );
}

/// Build the terminal payload from the report the cook already produced.
///
/// The exit code is the process result; a requested PR also needs a durable
/// completion receipt before the notification may announce success.
pub(crate) fn terminal_payload(
    report: &AgentTaskCookReport,
    component: Option<&str>,
    exit_code: i32,
) -> NotifyPayload {
    let metadata = terminal_work::metadata(report, component);
    let cancelled = metadata.cancelled;
    let kind = if cancelled {
        NotifyEventKind::Cancelled
    } else if exit_code == 0
        && metadata.state.as_ref().map_or_else(
            || report.completed_successfully(),
            |state| state.phase == crate::agent_task_lifecycle::CookRunPhase::Succeeded,
        )
    {
        NotifyEventKind::Completed
    } else {
        NotifyEventKind::NeedsAttention
    };
    let attempts = u32::try_from(report.attempts.len()).unwrap_or(u32::MAX);

    let mut subject = cook_subject(&report.cook_id, "", metadata.component.as_deref());
    if attempts > 1 || (kind == NotifyEventKind::NeedsAttention && attempts > 0) {
        subject.attempt = Some(attempts);
    }

    let mut payload = NotifyPayload::new(kind, subject);
    payload.title = Some(metadata.title(kind));
    payload.cook_summary = serde_json::to_value(&metadata.summary).ok();
    if kind == NotifyEventKind::Completed {
        payload.links.extend(metadata.links.clone());
    }
    let promotion = report
        .attempts
        .iter()
        .rev()
        .find_map(|attempt| attempt.promotion.as_ref());
    let gate_failure = promotion
        .filter(|_| !cancelled)
        .and_then(|promotion| serde_json::to_value(promotion).ok())
        .and_then(|promotion| crate::agent_task_service::gate_failure_projection(&promotion, None));
    if cancelled {
        payload = payload.with_fact("Stop reason", "cancelled by operator");
    } else if kind == NotifyEventKind::NeedsAttention {
        // Without a recorded reason, name the phase the Cook was observed in
        // rather than a generic fallback (#19370).
        let observed = metadata
            .state
            .as_ref()
            .map(|state| format!("Cook stopped at {}", state.phase.as_str()));
        let mutation = metadata
            .summary
            .why_no_pr
            .as_deref()
            .filter(|reason| reason.contains("modified tracked files ("));
        let status = report.status;
        let gate_detail = if status.is_gate_failure() {
            gate_failure.as_ref().and_then(|failure| {
                let name = failure["failing_statement"]
                    .as_str()
                    .or(failure["gate"].as_str())?;
                Some((
                    name,
                    failure["first_error_line"].as_str().map(str::to_owned),
                ))
            })
        } else {
            None
        };
        if let Some((name, error)) = gate_detail.filter(|_| mutation.is_none()) {
            payload = payload.with_fact(
                "Stop reason",
                format!("{}: {}", status.as_str(), terminal_work::bounded(name, 160)),
            );
            if let Some(error) = error {
                payload = payload.with_fact("Error", error);
            }
        } else {
            payload = payload.with_fact(
                "Stop reason",
                terminal_work::stop_reason(
                    mutation
                        .or(report.stop_reason.as_deref())
                        .or(observed.as_deref())
                        .unwrap_or("Cook stopped before completion"),
                ),
            );
        }
    } else {
        for (label, value) in metadata.facts {
            payload = payload.with_fact(label, value);
        }
    }
    let reverified_gates = report.finalization.as_ref().and_then(|value| {
        if crate::agent_task_finalization::PublicationBaseMove::of_target(
            &value["publication_intent"]["target"],
        ) == Some(crate::agent_task_finalization::PublicationBaseMove::Reverified)
        {
            crate::agent_task_finalization::finalization_gates(value)
        } else {
            None
        }
    });
    // A primary route skipped before dispatch is an operator-visible condition,
    // not just an event-log line (#15881): one bounded line per skipped route.
    for note in &report.provider_route_notes {
        payload = payload.with_fact("Skipped route", note.clone());
    }

    if let Some(promotion) = promotion.filter(|_| !cancelled && reverified_gates.is_none()) {
        let gates = promotion
            .deterministic_gates
            .iter()
            .map(|gate| {
                (
                    gate.display_name(),
                    gate.status == crate::agent_task_gate::AgentTaskGateStatus::Succeeded,
                )
            })
            .collect::<Vec<_>>();
        payload = payload.with_fact("Gates", gate_summary(&gates));
        if let Some(failure) = gate_failure
            .as_ref()
            .filter(|failure| failure["error_code"] == "runner.lab_transport_failure")
        {
            payload = payload.with_fact(
                "Blocked",
                failure["message"]
                    .as_str()
                    .unwrap_or("runner transport unavailable"),
            );
            if let Some(connect) = failure["next_action"].as_str() {
                let (regate, external) =
                    crate::agent_task_service::CookRecoveryStep::candidate_regate_actions(
                        &report.cook_id,
                    );
                payload = payload.with_fact(
                    "Next",
                    regate.map_or(external, |command| format!("{connect} && {command}")),
                );
            }
        }
        for evidence in promotion
            .deterministic_gates
            .iter()
            .filter_map(|gate| gate.bench_compare.as_ref())
        {
            payload = payload.with_fact("Bench compare", bench_compare_fact(evidence));
        }
    } else if !cancelled {
        if let Some(gates) = reverified_gates.or_else(|| {
            report
                .finalization
                .as_ref()
                .and_then(|value| value["gate_results"].as_array())
        }) {
            let gates = gates
                .iter()
                .filter_map(|gate| {
                    Some((
                        gate["name"].as_str()?,
                        matches!(gate["status"].as_str(), Some("passed" | "succeeded")),
                    ))
                })
                .collect::<Vec<_>>();
            payload = payload.with_fact("Gates", gate_summary(&gates));
        }
        let status = metadata
            .state
            .as_ref()
            .and_then(|state| state.status.cook_status())
            .unwrap_or(report.status);
        if status.is_gate_failure() && !payload.facts.iter().any(|fact| fact.label == "Gates") {
            payload = payload.with_fact("Gates", "failed");
        } else if status
            == homeboy_core::cook_status::CookStatus::Gate(
                homeboy_core::cook_status::GateVerdict::GateEnvironmentUnavailable,
            )
        {
            payload = payload.with_fact("Gates", "deferred");
        }
    }

    // The pull request link is the single most useful thing a completed cook
    // can hand a reviewer.
    if let Some(finalization) = &report.finalization {
        let publication = crate::agent_task_service::publication_receipt(finalization);
        if let Some(revision) = publication.revision.filter(|_| !cancelled) {
            payload = payload.with_fact("Publication", revision.headline());
        }
        if publication.published {
            if let Some(url) = publication.pr_url.as_deref() {
                if kind == NotifyEventKind::Completed {
                    payload = payload.with_link(
                        homeboy_core::notification_payload::NotifyLink::new(
                            metadata
                                .pr
                                .clone()
                                .unwrap_or_else(|| "Pull request".to_string()),
                            url,
                        )
                        .as_primary(),
                    );
                }
            }
        }
    }

    // Recommend only the Cook's first legal next action.
    if let Some(context) = report
        .failure_context
        .as_ref()
        .filter(|_| kind == NotifyEventKind::NeedsAttention)
    {
        let actions = if context.next_actions.is_empty() {
            &context.legal_actions
        } else {
            &context.next_actions
        };
        for action in actions {
            if matches!(action.action.as_str(), "status" | "watch") {
                continue;
            }
            // Never recommend recovery when the Cook says it is illegal.
            if !context.recovery_legal && action.command.contains("agent-task recover") {
                continue;
            }
            payload = payload.with_action(
                NotifyAction::new(action.action.clone(), action.command.clone())
                    .with_kind("repair"),
            );
            break;
        }
    }

    if kind == NotifyEventKind::NeedsAttention {
        if payload.actions.is_empty() {
            payload = payload.with_action(
                NotifyAction::new(
                    "diagnose",
                    format!("homeboy agent-task diagnose {}", report.cook_id),
                )
                .with_kind("repair"),
            );
        }
        payload
    } else {
        payload
    }
}

/// One bounded line per bench gate: verdict, policy, deltas, artifact (#18869).
fn bench_compare_fact(
    evidence: &homeboy_core::extension::workload::corpus::BenchCompareGateEvidence,
) -> String {
    format!(
        "{}; artifact {}",
        evidence.headline(),
        evidence.artifact_path
    )
}

fn gate_summary(gates: &[(&str, bool)]) -> String {
    let failed = gates
        .iter()
        .filter(|(_, passed)| !passed)
        .map(|(name, _)| format!("{name} failed"))
        .collect::<Vec<_>>();
    if failed.is_empty() {
        format!("{0}/{0} passed", gates.len())
    } else {
        failed.join(", ")
    }
}

/// The cook reached a terminal outcome.
///
/// Delivered at most once per *cook*. The exactly-once marker on a `runs` row
/// dedupes one attempt, not the cook, so a second process reaching the same
/// terminal boundary (a `--continue` over an already-terminal cook, an adopted
/// controller) claims the cook-level marker before announcing (#11115).
pub(crate) fn cook_terminal_in_store(
    store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    report: &AgentTaskCookReport,
    component: Option<&str>,
    exit_code: i32,
) {
    cook_terminal_in_store_with(store, report, component, exit_code, |cook_id| {
        tracker::resolved_tracker(store, cook_id)
    });
}

fn cook_terminal_in_store_with(
    lifecycle_store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    report: &AgentTaskCookReport,
    component: Option<&str>,
    exit_code: i32,
    resolved_tracker: impl Fn(&str) -> Option<String>,
) {
    // A live continuation owner still carries the attempt (waiting on CI,
    // consuming feedback), so the Cook has not stopped. Defer to the owner,
    // which announces once it settles (#19370).
    let record_id = report.latest_run_id.as_deref().unwrap_or(&report.cook_id);
    if crate::agent_task_lifecycle::status_in_store(lifecycle_store, record_id).is_ok_and(
        |record| {
            record.cook_continuation_cancellation().is_some()
                || crate::agent_task_lifecycle::CookRunState::of(&record).phase
                    == crate::agent_task_lifecycle::CookRunPhase::Continuing
        },
    ) {
        return;
    }
    // Resolved work owes no rework, so its returned finding needs no alert.
    let returned = returned_feedback_fact(lifecycle_store, &report.cook_id, record_id)
        .filter(|_| resolved_tracker(&report.cook_id).is_none());
    // A rework can end after the Cook's original publication was announced.
    // Use the existing per-attempt continuation claim for that outcome.
    let claimed = if returned.is_some() {
        lifecycle_store.claim_cook_continuation_failed_notification(&report.cook_id, record_id)
    } else {
        crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
            lifecycle_store,
            &report.cook_id,
            COOK_TERMINAL_DELIVERED_BY,
        )
    }
    .unwrap_or(false);
    // Claim before building the payload, and treat a failed claim the same as a
    // lost one: the runner-direct and daemon-backstop paths also decline to
    // dispatch when their marker cannot be established, because a duplicated
    // terminal notification is worse than a missing one.
    if !claimed {
        return;
    }
    // The cook id resolves through the same alias index when a report carries
    // no latest attempt, so a terminal event is never left unroutable.
    let route_run_id = report
        .latest_run_id
        .clone()
        .filter(|run_id| !run_id.trim().is_empty())
        .unwrap_or_else(|| report.cook_id.clone());
    let route = bound_or_durable_route(|| {
        crate::agent_task_lifecycle::durable_notification_route_in_store(
            lifecycle_store,
            &route_run_id,
        )
        .or_else(|| {
            lifecycle_store
                .read_record(&report.cook_id)
                .ok()?
                .notification_route()
        })
    });
    let mut payload = terminal_payload(report, component, exit_code);
    if let Some(fact) = returned {
        if !homeboy_core::daemon::workflow_job::announced_by_live_instance(&report.cook_id) {
            payload = payload.with_fact("Undelivered feedback", fact);
            let event =
                NotifyEvent::lifecycle(payload.kind, &report.cook_id, report.status.as_str())
                    .with_title(payload.title.clone().unwrap_or_default())
                    .with_payload(payload);
            let dispatch =
                notify_outbox::dispatch_with_outbox(&event.with_route(route.as_ref()), None);
            if let Some(state) = consumed_state(&dispatch) {
                let _ = lifecycle_store.confirm_cook_continuation_failed_notification(
                    &report.cook_id,
                    record_id,
                    state,
                );
                return;
            }
        }
        let _ = lifecycle_store
            .release_cook_continuation_failed_notification_claim(&report.cook_id, record_id);
        return;
    }
    // A Cook whose task or pull request is already resolved is superseded,
    // not in need of attention (#15984, #20363).
    let resolved = (payload.kind == NotifyEventKind::NeedsAttention)
        .then(|| resolved_tracker(&report.cook_id))
        .flatten();
    let superseded = resolved.as_ref().map(|url| {
        let resolution = ExternalResolution::TrackerResolved { url: url.clone() };
        let mut superseded = report.clone();
        superseded.status = homeboy_core::cook_status::CookStatus::Superseded;
        superseded.stop_reason = Some(resolution.reason());
        if lifecycle_store.record_exists(record_id).unwrap_or(false) {
            let _ = record_resolution(lifecycle_store, record_id, &resolution);
        }
        superseded
    });
    if let Some(superseded) = &superseded {
        payload = terminal_payload(superseded, component, 0);
    }
    let report = superseded.as_ref().unwrap_or(report);
    // The workflow lists its member outcomes in one alert when its pass closes.
    if homeboy_core::daemon::workflow_job::announced_by_live_instance(&report.cook_id) {
        suppress_terminal(
            lifecycle_store,
            &report.cook_id,
            suppressed_outcome(&report.cook_id, payload.kind, "workflow_member", None),
        );
        return;
    }
    // Nobody subscribed to this Cook, and its resolved work needs no alert; an
    // explicit subscription still hears the outcome (#15984).
    if let Some(tracker) = resolved.filter(|_| route.is_none()) {
        suppress_terminal(
            lifecycle_store,
            &report.cook_id,
            suppressed_outcome(
                &report.cook_id,
                payload.kind,
                "tracker_resolved",
                Some(&tracker),
            ),
        );
        return;
    }
    let status = if payload.kind == NotifyEventKind::Cancelled {
        "cancelled"
    } else {
        report.status.as_str()
    };
    let event = NotifyEvent::lifecycle(payload.kind, &report.cook_id, status)
        .with_title(payload.title.clone().unwrap_or_default())
        .with_payload(payload);
    let dispatch = notify_outbox::dispatch_with_outbox(
        &event.with_route(route.as_ref()),
        Some(NotifyOnceMarker::new(
            COOK_SUBJECT_KIND,
            &report.cook_id,
            COOK_TERMINAL_DELIVERED_BY,
        )),
    );
    let persisted = delivery_outcome(
        &report.cook_id,
        "terminal",
        route.is_some(),
        &dispatch.outcome,
        &dispatch.disposition,
    );
    let _ = crate::agent_task_lifecycle::record_cook_terminal_notification_outcome_in_store(
        &lifecycle_store,
        &report.cook_id,
        persisted,
    );
    match consumed_state(&dispatch) {
        // Delivered, or durably queued: either way this cook's outcome will
        // reach its destination without another observer producing it. The
        // claim's exactly-once eligibility is consumed, which is precisely
        // what `confirm` records. Confirming on `Queued` keeps a terminal
        // event alive through a transport outage: the claim lease is five
        // minutes and the retry budget is twenty, so leaving the claim merely
        // *held* would let it expire mid-retry and produce a duplicate.
        Some(state) => {
            let _ = crate::agent_task_lifecycle::confirm_cook_terminal_notification_in_store(
                &lifecycle_store,
                &report.cook_id,
                COOK_TERMINAL_DELIVERED_BY,
                state,
            );
        }
        // Nothing durable exists — no transport is configured, the transport
        // rejected the event, or the queue could not be written. Release the
        // claim so a later terminal observer is eligible to try again.
        None => {
            let _ = crate::agent_task_lifecycle::release_cook_terminal_notification_claim_in_store(
                &lifecycle_store,
                &report.cook_id,
            );
        }
    }
}

fn returned_feedback_fact(
    store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> Option<String> {
    use crate::agent_task_feedback::{returned_delivery, CookFeedbackStore, FeedbackDelivery};
    let record = store.read_record_bounded(run_id).ok()?;
    let findings = CookFeedbackStore::new(store.data_root())
        .list(cook_id)
        .ok()?;
    let mut returned = findings.iter().filter_map(|finding| {
        let FeedbackDelivery::Undelivered { diagnostic, .. } =
            returned_delivery(store, &record, finding)?
        else {
            return None;
        };
        Some((&finding.idempotency_key, diagnostic))
    });
    let (key, diagnostic) = returned.next()?;
    let other = returned.count();
    Some(if other == 0 {
        format!("{key}: {diagnostic}")
    } else {
        format!("{key} and {other} more: {diagnostic}")
    })
}

pub(crate) fn terminal_attempt_report(
    cook_id: &str,
    attempt_run_id: &str,
    status: homeboy_core::cook_status::CookStatus,
) -> AgentTaskCookReport {
    AgentTaskCookReport {
        schema: "homeboy/agent-task-cook/v1",
        cook_id: cook_id.to_string(),
        latest_run_id: Some(attempt_run_id.to_string()),
        history_run_ids: Vec::new(),
        invocation_run_ids: Vec::new(),
        status,
        disposition: homeboy_core::cook_status::CookDisposition::Terminal,
        attempts: Vec::new(),
        finalization: None,
        intentional_no_change: None,
        selected_candidate: None,
        stop_reason: None,
        terminal_phase: None,
        terminal_failure_classification: None,
        primary_failure: None,
        provider_route_notes: Vec::new(),
        failure_context: None,
        report_stores: None,
    }
}

/// Build the continuation-failed payload. Separated from delivery so its
/// content is assertable without spawning a transport.
fn continuation_failed_payload(cook_id: &str, run_id: &str, diagnostic: &str) -> NotifyPayload {
    let mut subject = cook_subject(cook_id, run_id, None);
    subject.phase = Some("terminal_continuation".to_string());
    let payload = NotifyPayload::new(NotifyEventKind::NeedsAttention, subject)
        .with_fact("Stop reason", terminal_work::stop_reason(diagnostic))
        .with_action(
            NotifyAction::new(
                "continue",
                crate::agent_task_service::cook_recovery_command(run_id, &["recover", run_id]),
            )
            .with_kind("repair"),
        );
    payload
}

/// The daemon's automatic terminal continuation for a Cook attempt stopped
/// for good (non-retryable failure or retry budget exhausted).
///
/// Before #15831 this stop was silent: the provider produced a candidate, the
/// continuation that would gate, finalize, and open the PR failed inside a
/// daemon work job, and the Cook sat at `candidate_recoverable` until someone
/// happened to run `agent-task recover`. Routed announcements share the Cook's
/// terminal marker; ambient alerts retain their per-attempt marker.
pub fn cook_continuation_failed(cook_id: &str, run_id: &str, diagnostic: &str) {
    let Ok(store) = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() else {
        return;
    };
    cook_continuation_failed_with(cook_id, run_id, diagnostic, |cook_id| {
        tracker::resolved_tracker(&store, cook_id)
    });
}

fn cook_continuation_failed_with(
    cook_id: &str,
    run_id: &str,
    diagnostic: &str,
    resolved_tracker: impl Fn(&str) -> Option<String>,
) {
    let Ok(lifecycle_store) =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
    else {
        return;
    };
    let route = bound_or_durable_route(|| {
        crate::agent_task_lifecycle::durable_notification_route_in_store(&lifecycle_store, run_id)
            .or_else(|| {
                lifecycle_store
                    .read_record(cook_id)
                    .ok()?
                    .notification_route()
            })
    });
    // An explicitly routed continuation failure is the Cook's outcome, not
    // a separate alert that can race or duplicate the driver's final report.
    if let Some(route) = route.as_ref() {
        let mut report = terminal_attempt_report(
            cook_id,
            run_id,
            homeboy_core::cook_status::CookStatus::CandidateRecoverable,
        );
        report.stop_reason = Some(diagnostic.to_string());
        notification_route::with_current(Some(route.clone()), || {
            cook_terminal_in_store_with(&lifecycle_store, &report, None, 1, resolved_tracker);
        });
        return;
    }
    // The parent also owns ambient continuation failures for its members.
    // Unrouted standalone alerts keep their existing per-attempt policy.
    if homeboy_core::daemon::workflow_job::announced_by_live_instance(cook_id)
        || cook_terminal_announced(cook_id)
    {
        return;
    }
    let claimed = lifecycle_store
        .claim_cook_continuation_failed_notification(cook_id, run_id)
        .unwrap_or(false);
    if !claimed {
        return;
    }
    if resolved_tracker(cook_id).is_some() {
        let _ = lifecycle_store.confirm_cook_continuation_failed_notification(
            cook_id,
            run_id,
            "suppressed",
        );
        return;
    }
    let payload = continuation_failed_payload(cook_id, run_id, diagnostic);
    let event = NotifyEvent::lifecycle(payload.kind, cook_id, "continuation_failed")
        .with_title(format!("cook needs attention — {cook_id}"))
        .with_payload(payload);
    let dispatch = notify_outbox::dispatch_with_outbox(&event, None);
    match consumed_state(&dispatch) {
        Some(state) => {
            let _ = lifecycle_store
                .confirm_cook_continuation_failed_notification(cook_id, run_id, state);
        }
        None => {
            let _ = lifecycle_store
                .release_cook_continuation_failed_notification_claim(cook_id, run_id);
        }
    }
}

// ---------------------------------------------------------------------------
// Daemon reconcile (W3-10)
// ---------------------------------------------------------------------------

/// Generic subject class for a durable agent-task run.
const RUN_SUBJECT_KIND: &str = "agent_task_run";

/// Attribution recorded on the reconcile-level exactly-once marker.
const RUN_RECONCILED_DELIVERED_BY: &str = "daemon-reconcile";

fn run_reconciled_payload(
    run_id: &str,
    state: &str,
    liveness: &str,
    reason: Option<&str>,
) -> NotifyPayload {
    NotifyPayload::new(
        NotifyEventKind::NeedsAttention,
        NotifySubject::new(RUN_SUBJECT_KIND, run_id),
    )
    .with_fact("State", state)
    .with_fact("Liveness", liveness)
    .with_optional_fact("Reason", reason.map(str::to_string))
    .with_action(
        NotifyAction::new("diagnose", format!("homeboy agent-task diagnose {run_id}"))
            .with_kind("repair"),
    )
}

/// The daemon reconciled an orphaned `running` record.
///
/// This is terminal for the run — its owner is gone and the record has been
/// cancelled — so it reaches a configured default transport. Before the
/// daemon drove reconciliation this outcome had no notification at all,
/// because it had no producer: the record simply stayed `running` until
/// somebody ran the command by hand.
///
/// Claimed once per run through the same marker the cook terminal event uses,
/// so a reconcile that repeats across daemon restarts announces once.
pub fn run_reconciled(run_id: &str, state: &str, liveness: &str, reason: Option<&str>) {
    // One store for claim, confirm, and release — the same exactly-once
    // protocol `cook_terminal_in_store` runs, through the same marker (#7505).
    let Ok(lifecycle_store) =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
    else {
        return;
    };
    let claimed = crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
        &lifecycle_store,
        run_id,
        RUN_RECONCILED_DELIVERED_BY,
    )
    .unwrap_or(false);
    if !claimed {
        return;
    }
    let payload = run_reconciled_payload(run_id, state, liveness, reason);
    let event = NotifyEvent::lifecycle(NotifyEventKind::NeedsAttention, run_id, state)
        .with_title(format!("run reconciled — {run_id}"))
        .with_payload(payload);
    let route = effective_route(run_id);
    let dispatch = notify_outbox::dispatch_with_outbox(
        &event.with_route(route.as_ref()),
        Some(NotifyOnceMarker::new(
            RUN_SUBJECT_KIND,
            run_id,
            RUN_RECONCILED_DELIVERED_BY,
        )),
    );
    match consumed_state(&dispatch) {
        Some(state) => {
            let _ = crate::agent_task_lifecycle::confirm_cook_terminal_notification_in_store(
                &lifecycle_store,
                run_id,
                RUN_RECONCILED_DELIVERED_BY,
                state,
            );
        }
        None => {
            let _ = crate::agent_task_lifecycle::release_cook_terminal_notification_claim_in_store(
                &lifecycle_store,
                run_id,
            );
        }
    }
}

#[path = "agent_task_notify_work.rs"]
mod terminal_work;

#[path = "agent_task_notify_tracker.rs"]
pub(crate) mod tracker;

#[cfg(test)]
#[path = "agent_task_notify_tests.rs"]
mod tests;
#[cfg(test)]
pub(crate) use tests::test_terminal_payload;
