//! Workflow-owned notifications use the outbox, not status reads.
use super::workflow_cadence::{Cadence, CadenceAnnouncement};
use super::workflow_job::WorkflowJobRequest;
use crate::notification_payload::{
    NotifyAction, NotifyEventKind, NotifyLink, NotifyPayload, NotifySubject,
};
use crate::notify::NotifyEvent;
use crate::notify_outbox::{self, NotifyOnceMarker, NotifyOutboxDisposition};
use crate::workflow::definition::StepKind;
use crate::workflow::template::{references, Reference};
use crate::workflow::{InstanceState, StepPhase};
use sha2::{Digest, Sha256};
use std::time::Duration;

fn cook_failures(run: &crate::observation::RunRecord) -> impl Iterator<Item = &serde_json::Value> {
    let members = &run.metadata_json[super::workflow_job::WORKFLOW_MEMBERS_METADATA_KEY];
    members
        .as_array()
        .filter(|_| run.kind == "workflow")
        .into_iter()
        .flatten()
        .filter(|member| {
            member["outcome"].as_str().is_some_and(|outcome| {
                !matches!(
                    outcome,
                    "succeeded" | "cancelled" | "skipped" | "never_started"
                )
            })
        })
}

pub(super) fn has_cook_attention(run: &crate::observation::RunRecord) -> bool {
    cook_failures(run).next().is_some()
}

/// Whether `run` is one slot of a cadence, which announces its own streaks.
pub(super) fn is_cadence_slot(run: &crate::observation::RunRecord) -> bool {
    run.metadata_json[super::workflow_job::WORKFLOW_CADENCE_SLOT_METADATA_KEY] == true
}

/// The one alert a pass sends for its members that need attention. The pass is
/// the debounce window, including settlements observed on different polls or on
/// opposite sides of a daemon restart. Each member keeps its own cause and
/// recovery, so distinct causes do not split the alert (#20363).
fn cook_attention(
    run: &crate::observation::RunRecord,
    route: Option<&crate::notification_route::NotificationRoute>,
) -> Option<(NotifyEvent, NotifyOnceMarker)> {
    let members: Vec<_> = cook_failures(run).cloned().collect();
    let count = members.len();
    if count == 0 {
        return None;
    }
    let subject_id = format!("{}/cook-attention", run.id);
    let mut attention = run.clone();
    attention.metadata_json[super::workflow_job::WORKFLOW_MEMBERS_METADATA_KEY] =
        serde_json::Value::Array(members);
    let mut payload = crate::notify::run_completed_payload(&attention);
    payload.kind = NotifyEventKind::NeedsAttention;
    let description = if count == 1 {
        "Cook needs"
    } else {
        "Cooks need"
    };
    let title = format!("{count} {description} attention — {}", run.id);
    payload.title = Some(title.clone());
    let event = NotifyEvent::lifecycle(payload.kind, &subject_id, &run.status)
        .with_title(title)
        .with_route(route)
        .with_payload(payload);
    Some((
        event,
        NotifyOnceMarker::new("workflow_cook_attention", &subject_id, "controller"),
    ))
}

/// Flush from the terminal checkpoint, even for fast passes the polling
/// completion tracker never observed in flight. The Cooks of a failed cadence
/// slot are part of its streak's announcement; a slot that succeeded despite a
/// failed Cook is in no streak, so its Cooks still alert here.
pub(super) fn announce_cook_attention(run: &crate::observation::RunRecord) {
    if is_cadence_slot(run) && run.status != crate::observation::RunStatus::Pass.as_str() {
        return;
    }
    let route = crate::notification_route::NotificationRoute::from_metadata(&run.metadata_json);
    if let Some((event, marker)) = cook_attention(run, route.as_ref()) {
        deliver_once(marker, &event);
    }
}

pub(super) fn awaiting_approvals(request: &WorkflowJobRequest, state: &InstanceState) {
    let Some(route) = request.notification_route.as_ref() else {
        return;
    };
    for (id, step) in &state.steps {
        if step.phase != StepPhase::AwaitingApproval {
            continue;
        }
        let subject_id = format!("{}/{}/{}", state.instance, id, state.iteration);
        let mut payload = NotifyPayload::new(
            NotifyEventKind::NeedsAttention,
            NotifySubject::new("workflow_step", id)
                .with_parent(&state.instance)
                .with_phase("awaiting_approval"),
        )
        .with_fact("Instance", &state.instance)
        .with_fact("Step", id)
        .with_fact("Iteration", state.iteration.to_string())
        .with_fact(
            "Approval prompt",
            step.prompt.as_deref().unwrap_or_default(),
        )
        .with_action(NotifyAction::new(
            "approve",
            format!("homeboy workflow approve {} {id}", state.instance),
        ))
        .with_action(NotifyAction::new(
            "reject",
            format!(
                "homeboy workflow reject {} {id} --reason <feedback>",
                state.instance
            ),
        ));
        // Link complete artifacts instead of embedding potentially very large
        // upstream outputs in a bounded transport environment.
        if let Some(definition) = request.definition.steps.iter().find(|s| &s.id == id) {
            if let StepKind::Approval(approval) = definition.kind() {
                let mut linked = std::collections::BTreeSet::new();
                for reference in references(&approval.prompt).unwrap_or_default() {
                    let upstream = match reference {
                        Reference::StepOutput { step, .. } | Reference::StepRunId(step) => step,
                        _ => continue,
                    };
                    if !linked.insert(upstream.clone()) {
                        continue;
                    }
                    if let Some(key) = state.steps.get(&upstream).and_then(|s| s.key.as_deref()) {
                        if let Ok(path) = super::workflow_job::output_path(&state.instance, key) {
                            payload = payload.with_link(NotifyLink::new(
                                format!("{upstream} output"),
                                format!("file://{}", path.display()),
                            ));
                        }
                    }
                }
            }
        }
        payload.title = Some(format!("Workflow approval required: {id}"));
        let event = NotifyEvent::lifecycle(payload.kind, &subject_id, "awaiting_approval")
            .with_title(payload.title.clone().unwrap_or_default())
            .with_payload(payload)
            .with_route(Some(route));
        deliver_once(step_marker(&subject_id), &event);
    }
}

/// Announce the start, the changed cause, or the end of a cadence's failing
/// streak, once. Returns whether the announcement is settled; an unsettled one
/// stays on the registration for the next tick.
pub(super) fn cadence_streak(cadence: &Cadence, announcement: &CadenceAnnouncement) -> bool {
    let Some(route) = cadence.request.notification_route.as_ref() else {
        return true;
    };
    let workflow = &cadence.workflow;
    let failure = &announcement.failure;
    let at = |ms: u64| {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
            .unwrap_or_default()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    let (kind, status, instance, cause, title) = match &announcement.recovery {
        Some(recovery) => (
            NotifyEventKind::Completed,
            "recovered",
            &recovery.instance,
            "recovered".to_string(),
            format!("Workflow cadence {workflow} recovered"),
        ),
        None => {
            let (cause, title) = match &failure.step {
                _ if failure.not_admitted => (
                    "not_admitted".to_string(),
                    format!("Workflow cadence {workflow} cannot start its runs"),
                ),
                Some(step) => (
                    format!("step/{step}"),
                    format!("Workflow cadence {workflow} is failing at step {step}"),
                ),
                None => (
                    "failed".to_string(),
                    format!("Workflow cadence {workflow} is failing"),
                ),
            };
            (
                NotifyEventKind::NeedsAttention,
                "failing",
                &failure.instance,
                cause,
                title,
            )
        }
    };
    let mut payload = NotifyPayload::new(
        kind,
        NotifySubject::new("workflow", instance).with_phase(status),
    )
    .with_fact("Workflow", workflow)
    .with_fact("Failing since", at(failure.since_slot_ms));
    payload = match &announcement.recovery {
        Some(recovery) => payload
            .with_fact(
                "Failed for",
                duration(recovery.slot_ms.saturating_sub(failure.since_slot_ms)),
            )
            .with_optional_fact("Failed runs", failure.runs.map(|runs| runs.to_string())),
        None => payload
            .with_optional_fact("Failed step", failure.step.clone())
            .with_optional_fact(
                "Reason",
                failure
                    .reason
                    .as_deref()
                    .and_then(|text| text.lines().next()),
            ),
    };
    // A slot that was not admitted has no run to show.
    let show = if announcement.recovery.is_none() && failure.not_admitted {
        NotifyAction::new("list cadences", "homeboy workflow list")
    } else {
        NotifyAction::new("show run", format!("homeboy runs show {instance}"))
    };
    payload = payload.with_action(show.with_kind("show"));
    if announcement.recovery.is_none() {
        let run = crate::observation::ObservationStore::open_initialized()
            .and_then(|store| store.get_run(instance));
        if let Ok(Some(run)) = run {
            payload = crate::notify::with_workflow_members(payload, &run);
        }
    }
    payload.title = Some(title.clone());
    let subject_id = format!("{instance}/cadence/{cause}");
    let event = NotifyEvent::lifecycle(kind, &subject_id, status)
        .with_title(title)
        .with_payload(payload)
        .with_route(Some(route));
    deliver_once(
        NotifyOnceMarker::new("workflow_cadence", &subject_id, "cadence"),
        &event,
    )
}

/// `ms` in its two largest units: `3d 2h`, `1h 15m`, `4m`.
fn duration(ms: u64) -> String {
    let minutes = ms / 60_000;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, minutes) => format!("{minutes}m"),
        (0, hours, minutes) => format!("{hours}h {minutes}m"),
        (days, hours, _) => format!("{days}d {hours}h"),
    }
}

/// Field of a succeeded step's output that asks the controller to announce it.
pub const STEP_NOTIFY_OUTPUT_FIELD: &str = "notify";
const STEP_NOTIFY_TITLE_MAX_CHARS: usize = 256;
const STEP_NOTIFY_BODY_MAX_CHARS: usize = 4000;

/// A succeeded step whose output carries `{"notify": {"title", "body"}}` is
/// announced once through the instance's route. This is how a workflow
/// reports a milestone on success, which run completion deliberately does not
/// announce (#18540). Deduplicated per instance, step, and iteration; a step
/// reused from a resumed instance was announced by that instance.
pub(super) fn step_notifications(request: &WorkflowJobRequest, state: &InstanceState) {
    let Some(route) = request.notification_route.as_ref() else {
        return;
    };
    for (id, step) in &state.steps {
        if step.reused
            || step.phase != StepPhase::Done
            || step.outcome.as_deref() != Some("succeeded")
        {
            continue;
        }
        let Some(notify) = step
            .output
            .as_ref()
            .and_then(|output| output.get(STEP_NOTIFY_OUTPUT_FIELD))
        else {
            continue;
        };
        let subject_id = format!("{}/{}/{}/notify", state.instance, id, state.iteration);
        let Some((confirmed, _)) = once_markers(&subject_id) else {
            return;
        };
        if confirmed.exists() {
            continue;
        }
        let (title, body) = match step_notify_message(notify) {
            Ok(message) => message,
            Err(reason) => {
                // Report a malformed request once, not on every poll.
                crate::log_status!("workflow", "step `{id}` notify output ignored: {reason}");
                let _ = std::fs::write(&confirmed, b"{\"ignored\":true}");
                continue;
            }
        };
        let mut event =
            NotifyEvent::lifecycle(NotifyEventKind::Completed, &subject_id, "succeeded")
                .with_title(title)
                .with_route(Some(route));
        event.body = body;
        deliver_once(step_marker(&subject_id), &event);
    }
}

/// The bounded title and body of a step's `notify` output.
fn step_notify_message(notify: &serde_json::Value) -> Result<(String, String), String> {
    let field = |name: &str, max: usize| {
        let text = notify[name]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("`notify.{name}` must be a non-empty string"))?;
        if text.chars().count() > max {
            return Err(format!("`notify.{name}` exceeds {max} characters"));
        }
        Ok(text.to_string())
    };
    Ok((
        field("title", STEP_NOTIFY_TITLE_MAX_CHARS)?,
        field("body", STEP_NOTIFY_BODY_MAX_CHARS)?,
    ))
}

fn step_marker(subject_id: &str) -> NotifyOnceMarker {
    NotifyOnceMarker::new("workflow_step", subject_id, "workflow-controller")
}

/// Dispatch `event` at most once for its subject, across controller replay
/// and daemon recovery: a provisional O_EXCL claim, consumed into a confirmed
/// marker once the event is delivered or durably queued. A process that dies
/// before dispatch leaves a claim that is reclaimable after its lease.
///
/// Returns whether the event is settled: delivered, skipped, or owned by the
/// outbox (queued or dead-lettered), now or by an earlier call.
fn deliver_once(marker: NotifyOnceMarker, event: &NotifyEvent) -> bool {
    let Some((confirmed, claim)) = once_markers(&marker.subject_id) else {
        return false;
    };
    if confirmed.exists() {
        return true;
    }
    // Same provisional O_EXCL claim / confirmed marker protocol as Cook.
    // A process that dies before dispatch leaves a reclaimable lease.
    if std::fs::metadata(&claim)
        .and_then(|m| m.modified())
        .and_then(|t| t.elapsed().map_err(std::io::Error::other))
        .is_ok_and(|age| age >= Duration::from_secs(300))
    {
        let _ = std::fs::remove_file(&claim);
    }
    let Ok(_claim) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&claim)
    else {
        return false;
    };
    if confirmed.exists() {
        let _ = std::fs::remove_file(&claim);
        return true;
    }
    let delivery = notify_outbox::dispatch_with_outbox(event, Some(marker));
    match delivery.disposition {
        NotifyOutboxDisposition::Delivered
        | NotifyOutboxDisposition::Skipped
        | NotifyOutboxDisposition::Queued { .. } => {
            // Atomic rename consumes the provisional marker. Queued events
            // belong to the outbox now, even across daemon recovery, and a
            // transport's intentional skip is its final answer.
            let _ = std::fs::rename(&claim, &confirmed);
            true
        }
        disposition @ (NotifyOutboxDisposition::Dropped
        | NotifyOutboxDisposition::Rejected { .. }) => {
            let _ = std::fs::remove_file(&claim);
            disposition != NotifyOutboxDisposition::Dropped
        }
    }
}

/// The confirmed and provisional-claim marker paths for `subject_id`.
fn once_markers(subject_id: &str) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let directory = crate::paths::homeboy().ok()?.join("workflow-notifications");
    std::fs::create_dir_all(&directory).ok()?;
    let key = format!("{:x}", Sha256::digest(subject_id.as_bytes()));
    Some((
        directory.join(format!("{key}.json")),
        directory.join(format!("{key}-claim.json")),
    ))
}
