//! Check `item running => run unsettled or still progressing` on daemon ticks.
//!
//! `HOMEBOY_STALL_WATCHDOG_SECONDS` overrides the default 30-minute silence
//! bound; zero disables observation. Invalid values fall back to the default.
//! Time alone never authorizes settlement: Pending/Unknown are reported only.
//! This observer never recovers runs or changes worktrees/operator state.
//!
//! A quiet item that recorded a named wait is not silent: the notification
//! carries that reason, and a capacity wait (an expected, explained queue) is
//! reported once as an informational note instead of a "stalled" page (#20164).
use super::*;
use crate::notification_payload::{NotifyAction, NotifyEventKind, NotifyPayload, NotifySubject};
use crate::notify::NotifyEvent;
use crate::notify_outbox::{self, NotifyOnceMarker};

fn bound(configured: Option<&str>) -> Option<Duration> {
    let seconds = configured
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(30 * 60);
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

pub(crate) fn stall_watchdog(store: &JobStore) -> Result<()> {
    let Some(bound) = bound(
        std::env::var("HOMEBOY_STALL_WATCHDOG_SECONDS")
            .ok()
            .as_deref(),
    ) else {
        return Ok(());
    };
    observe_stalls(store, now_ms(), bound)
}

pub(super) fn observe_stalls(store: &JobStore, now: u64, bound: Duration) -> Result<()> {
    for (job, controller) in store.controller_jobs_of_type(WORKFLOW_JOB_TYPE, &[]) {
        if job.status.is_terminal() {
            continue;
        }
        let Some(state) = controller
            .checkpoint
            .and_then(|value| serde_json::from_value::<InstanceState>(value).ok())
        else {
            continue;
        };
        if state.status.is_terminal() {
            continue;
        }
        let request = WorkflowJobRequest::parse(&controller.request)?.running();
        for (step_id, step) in &state.steps {
            for (index, item) in step.items.iter().enumerate() {
                if item.phase != StepPhase::Running {
                    continue;
                }
                let (Some(run), Some(key)) = (item.run_id.as_deref(), item.key.as_deref()) else {
                    continue;
                };
                let child = store.controller_job_for_key(key);
                let mut latest = item
                    .spawned_at_ms
                    .or(item.started_at_ms)
                    .unwrap_or(job.created_at_ms);
                if let Some(child) = &child {
                    latest = latest.max(child.updated_at_ms);
                }
                // Cheapest signals first: a healthy item never reads its
                // event log or resolves its run.
                let quiet =
                    |latest: u64| u128::from(now.saturating_sub(latest)) > bound.as_millis();
                if !quiet(latest) {
                    continue;
                }
                let child_events = match &child {
                    Some(child) => store.events(child.id)?,
                    None => Vec::new(),
                };
                for event in &child_events {
                    latest = latest.max(event.timestamp_ms);
                }
                let progress = run_progress(Some(run));
                if let Some(at) = progress["updated_at_ms"].as_u64().or_else(|| {
                    progress["updated_at"]
                        .as_str()
                        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                        .and_then(|at| u64::try_from(at.timestamp_millis()).ok())
                }) {
                    latest = latest.max(at);
                }
                if !quiet(latest) {
                    continue;
                }
                let silent = now.saturating_sub(latest);
                let resolved = run_outcome_resolver()
                    .read()
                    .expect("workflow run outcome resolver lock")
                    .as_ref()
                    .map(|resolve| resolve(run))
                    .unwrap_or(WorkflowRunOutcome::Unknown);
                let action = match (&resolved, &child) {
                    (
                        WorkflowRunOutcome::Settled {
                            outcome, reason, ..
                        },
                        Some(child),
                    ) => {
                        // Normal completion retains terminal-consumer custody. The
                        // workflow's existing step_result/advance loop owns item
                        // settlement, including retries, usage and downstream work.
                        if !child.status.is_terminal() {
                            if outcome == "succeeded" {
                                store.complete_controller_success(
                                    child.id,
                                    json!({"stall_watchdog": true}),
                                )?;
                            } else {
                                store.fail_controller_error(
                                    child.id,
                                    cook_terminal_error(run, outcome, reason.as_deref()),
                                    json!({"stall_watchdog": true}),
                                )?;
                            }
                        }
                        store.deliver_pending_step_terminals()?;
                        format!("settled as {outcome}")
                    }
                    _ => "reported only".to_string(),
                };
                let wait = named_wait(&progress, &child_events);
                let capacity = wait.as_ref().is_some_and(NamedWait::is_capacity);
                let mut incident = format!("{}/{step_id}/{index}/{run}", request.instance);
                if let Some(wait) = wait.as_ref().filter(|_| capacity) {
                    // A capacity note does not consume the incident: true
                    // silence after the queue clears still pages.
                    incident = format!("{incident}/wait/{}", wait.waiting_for);
                }
                // NotifyOnceMarker is provenance, not a claim mechanism. Keep
                // the producer's durable receipt in the existing job ledger;
                // no additional watchdog state files are needed.
                if store.events(job.id)?.iter().any(|event| {
                    event
                        .data
                        .as_ref()
                        .is_some_and(|data| data["stall_watchdog_reported"] == incident)
                }) {
                    continue;
                }
                let (kind, status) = if capacity {
                    (NotifyEventKind::Progress, "waiting")
                } else {
                    (NotifyEventKind::NeedsAttention, "stalled")
                };
                let mut payload =
                    NotifyPayload::new(kind, NotifySubject::new("workflow", &request.instance))
                        .with_fact("Workflow", &request.instance)
                        .with_fact("Step", step_id)
                        .with_fact("Item", index.to_string())
                        .with_fact("Run", run);
                let title = match &wait {
                    Some(wait) => {
                        let minutes = wait
                            .since_ms
                            .map_or(silent, |since| now.saturating_sub(since))
                            / 60_000;
                        let reason = format!("{} for {minutes} min", wait.detail);
                        payload = payload.with_fact("Waiting for", &reason);
                        if capacity {
                            format!("workflow {} waiting for {reason}", request.instance)
                        } else {
                            format!("workflow {} stalled waiting for {reason}", request.instance)
                        }
                    }
                    None => format!("workflow {} stalled", request.instance),
                };
                let payload = payload
                    .with_fact("Silent for", format!("{} minutes", silent / 60_000))
                    .with_fact("Action taken", action)
                    .with_action(NotifyAction::new(
                        "Status",
                        format!("homeboy agent-task status {run}"),
                    ));
                let event = NotifyEvent::lifecycle(kind, &request.instance, status)
                    .with_title(title)
                    .with_payload(payload)
                    .with_route(request.notification_route.as_ref());
                let dispatched = notify_outbox::dispatch_with_outbox(
                    &event,
                    Some(NotifyOnceMarker::new(
                        "workflow_stall",
                        &incident,
                        "stall-watchdog",
                    )),
                );
                if !matches!(
                    dispatched.disposition,
                    notify_outbox::NotifyOutboxDisposition::Dropped
                ) {
                    store.append_event(
                        job.id,
                        JobEventKind::Progress,
                        None,
                        Some(json!({"stall_watchdog_reported": incident})),
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// What a quiet item recorded it is waiting on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NamedWait {
    waiting_for: String,
    detail: String,
    since_ms: Option<u64>,
}

impl NamedWait {
    /// A queue behind declared capacity is expected and explained.
    fn is_capacity(&self) -> bool {
        self.waiting_for.ends_with("_capacity")
    }
}

/// The item's current named wait: the Cook's own recorded wait (the run
/// progress `wait` projection) first, else the step child's latest progress
/// when it is queued behind Lab capacity.
fn named_wait(progress: &Value, child_events: &[crate::api_jobs::JobEvent]) -> Option<NamedWait> {
    let wait = &progress["wait"];
    if let Some(waiting_for) = wait["waiting_for"].as_str() {
        return Some(NamedWait {
            waiting_for: waiting_for.to_string(),
            detail: wait["detail"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| waiting_for.replace('_', " ")),
            since_ms: wait["since"]
                .as_str()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .and_then(|at| u64::try_from(at.timestamp_millis()).ok()),
        });
    }
    // Step progress events always carry `waiting_for`; the latest decides.
    let progress_events = child_events
        .iter()
        .filter(|event| event.kind == JobEventKind::Progress)
        .filter_map(|event| Some((event.timestamp_ms, event.data.as_ref()?)))
        .filter(|(_, data)| data.get("waiting_for").is_some())
        .collect::<Vec<_>>();
    let (_, latest) = progress_events.last()?;
    let waiting_for = latest["waiting_for"].as_str()?;
    let since_ms = progress_events
        .iter()
        .rev()
        .take_while(|(_, data)| data["waiting_for"] == waiting_for)
        .last()
        .map(|(at, _)| *at);
    let mut standing = Vec::new();
    if let Some(position) = latest["queue_position"].as_u64() {
        standing.push(format!("queue position {position}"));
    }
    if let Some(ahead) = latest["waiters_ahead"].as_u64() {
        standing.push(format!("{ahead} queued ahead"));
    }
    if let Some(active) = latest["active_slots"].as_u64() {
        standing.push(format!("{active} live"));
    }
    let label = match waiting_for {
        "lab_capacity" => "Lab capacity".to_string(),
        other => other.replace('_', " "),
    };
    Some(NamedWait {
        waiting_for: waiting_for.to_string(),
        detail: if standing.is_empty() {
            label
        } else {
            format!("{label} ({})", standing.join(", "))
        },
        since_ms,
    })
}
