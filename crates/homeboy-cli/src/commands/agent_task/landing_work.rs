//! Daemon delivery of the Cook publication outbox. Each job owns one published
//! candidate; a feedback continuation's publication gets a new job.

use std::sync::Arc;
use std::time::Duration;

use homeboy::agents::{agent_task_lifecycle as lifecycle, agent_task_service as service};
use homeboy::core::daemon::controller_job_driver::ControllerJobExecutionOwner;
use homeboy::core::daemon::{orchestration, LocalControllerJobClient};
use homeboy::core::{Error, Result};
use serde_json::{json, Value};
use service::{WorkJobHandler, WorkJobInvocation, WorkJobStep, COOK_SHIP_INTENT_KIND};

use super::{advance, observed_state, parse_children, repair, Child, ShipArgs};

pub(crate) fn register() {
    service::register_work_job_handler(Arc::new(ShipWork)).expect("register Cook ship work");
    orchestration::register_work_intent_scheduler(
        COOK_SHIP_INTENT_KIND,
        1,
        Arc::new(|request| {
            let id = intent_id(request)?;
            let submission = service::work_job_submission(&ShipWork, id, request.clone())?;
            let client = LocalControllerJobClient::connect_current_build()?;
            orchestration::WorkIntentReceipt::scheduled(client.submit(submission)?.id.to_string())
        }),
    )
    .expect("register Cook ship scheduler");
}

struct ShipWork;

fn field<'a>(request: &'a Value, key: &str) -> Result<&'a str> {
    request[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::validation_invalid_argument(key, "missing Cook ship identity", None, None)
        })
}

fn intent_id(request: &Value) -> Result<String> {
    Ok(format!(
        "{COOK_SHIP_INTENT_KIND}:{}:{}",
        field(request, "run_id")?,
        field(request, "candidate")?
    ))
}

impl WorkJobHandler for ShipWork {
    fn work_type(&self) -> &'static str {
        COOK_SHIP_INTENT_KIND
    }
    fn version(&self) -> u32 {
        1
    }
    fn execution_owner(&self, _: &Value) -> Result<ControllerJobExecutionOwner> {
        Ok(ControllerJobExecutionOwner::None)
    }
    fn public_request(&self, request: &Value) -> Result<Value> {
        Ok(request.clone())
    }
    fn public_progress(&self, progress: &Value) -> Result<Value> {
        Ok(progress.clone())
    }
    fn public_result(&self, result: &Value) -> Result<Value> {
        Ok(result.clone())
    }
    fn validate_secret_references(&self, request: &Value) -> Result<()> {
        intent_id(request)?;
        field(request, "pr")?;
        field(request, "cook_id")?;
        Ok(())
    }
    fn prepare(&self, mut request: Value) -> Result<Value> {
        request["deadline"] = json!(
            chrono::Utc::now().timestamp() + ShipArgs::single_publication().timeout_seconds as i64
        );
        Ok(request)
    }
    fn initial_progress(&self, _: &Value) -> Result<Value> {
        Ok(json!({"state": "queued"}))
    }
    fn terminal_result(&self, _: &Value) -> Result<Option<Value>> {
        Ok(None)
    }
    fn advance(&self, checkpoint: Value, _: WorkJobInvocation) -> Result<WorkJobStep> {
        poll(checkpoint)
    }
    fn cancel(&self, _: &Value) -> Result<()> {
        Ok(())
    }
    fn cancelled(&self, checkpoint: Value) -> Result<Value> {
        let record = lifecycle::exact_record(field(&checkpoint, "run_id")?)?;
        let mut child = bind(&checkpoint, &record)?;
        finish(
            &record,
            &mut child,
            "blocked",
            Some("landing job cancelled"),
        )
    }
}

fn bind(request: &Value, record: &lifecycle::AgentTaskRunRecord) -> Result<Child> {
    let pr = field(request, "pr")?;
    let inputs = [pr.to_string()];
    let (_, _, repo) = parse_children(&inputs)?.remove(0);
    let events: Vec<_> = record
        .landing_events
        .iter()
        .filter(|e| e.event["pr"] == pr)
        .map(|e| e.event.clone())
        .collect();
    Ok(Child {
        cook: field(request, "cook_id")?.into(),
        ship_intent: Some(intent_id(request)?),
        url: pr.into(),
        repo,
        run: record.run_id.clone(),
        observed: events
            .last()
            .map(observed_state)
            .unwrap_or(("waiting", "awaiting CI".into())),
        bound_at: events.len(),
        events,
        reason: None,
        merged: false,
        timed_out: false,
        queue_feedback: repair::queue_feedback,
    })
}

fn poll(checkpoint: Value) -> Result<WorkJobStep> {
    let record = lifecycle::exact_record(field(&checkpoint, "run_id")?)?;
    let Some(intent) = service::cook_ship_intent(&record) else {
        return Ok(WorkJobStep::Complete(json!({"state": "superseded"})));
    };
    if intent.id != intent_id(&checkpoint)? || intent.payload["pr"] != checkpoint["pr"] {
        return Ok(WorkJobStep::Complete(json!({"state": "superseded"})));
    }
    let mut child = bind(&checkpoint, &record)?;
    let status = service::cook_ship_status(&record).unwrap_or_default();
    if matches!(status["state"].as_str(), Some("merged" | "failed")) {
        return Ok(WorkJobStep::Complete(status));
    }
    let index = lifecycle::cook_index(&child.cook)?;
    if index.latest_run_id != child.run {
        return Ok(WorkJobStep::Complete(json!({"state": "superseded"})));
    }
    // A new publication gets its own status, not a fresh allowance to
    // repeatedly request repairs, base updates, or flaky-check reruns.
    let mut history = Vec::new();
    for attempt in index
        .attempts
        .iter()
        .filter(|attempt| attempt.run_id != child.run)
    {
        let prior = lifecycle::exact_record(&attempt.run_id)?;
        history.extend(
            prior
                .landing_events
                .into_iter()
                .map(|entry| entry.event)
                .filter(|event| {
                    event["pr"] == child.url
                        && matches!(
                            event["action"].as_str(),
                            Some("repair" | "update" | "rerun" | "retry_failed" | "unconfirmed")
                        )
                }),
        );
    }
    child.bound_at += history.len();
    history.append(&mut child.events);
    child.events = history;
    let args = ShipArgs::single_publication();
    let mut wait = Duration::from_secs(args.poll_seconds);
    let failure = if index.cancellation_fence.is_some() {
        Some("Cook was cancelled".into())
    } else if chrono::Utc::now().timestamp() >= checkpoint["deadline"].as_i64().unwrap_or(0) {
        Some(format!("landing timed out: {}", child.observed.1))
    } else if CookWait::pending(&record, &child.cook)? {
        // Local records decide this, and the Cook is usually just exiting.
        wait = Duration::from_secs(1);
        None
    } else {
        advance(&mut child, &args, true, args.max_updates.unwrap_or(1))
            .err()
            .map(|error| error.message)
    };
    if child.merged {
        return Ok(WorkJobStep::Complete(notify(
            &record, &child, "merged", None,
        )));
    }
    if let Some(reason) = failure {
        return Ok(WorkJobStep::Complete(finish(
            &record,
            &mut child,
            "blocked",
            Some(&reason),
        )?));
    }
    let progress = lifecycle::exact_record(&record.run_id)
        .ok()
        .and_then(|record| service::cook_ship_status(&record))
        .unwrap_or(status);
    Ok(WorkJobStep::Continue {
        checkpoint,
        progress,
        wait,
    })
}

struct CookWait;
impl CookWait {
    fn pending(record: &lifecycle::AgentTaskRunRecord, cook_id: &str) -> Result<bool> {
        if lifecycle::CookRunState::of(record).live_owner {
            return Ok(true);
        }
        // Never merge a publication with an operator finding still awaiting
        // admission. Ship-generated feedback is observed by the landing policy.
        Ok(
            homeboy::agents::agent_task_feedback::CookFeedbackStore::from_current_data_root()?
                .list(cook_id)?
                .iter()
                .any(|feedback| {
                    feedback.source != "ship"
                        && feedback.continuation_refusal.is_none()
                        && feedback.state
                            == homeboy::agents::agent_task_feedback::FeedbackState::Pending
                }),
        )
    }
}

fn finish(
    record: &lifecycle::AgentTaskRunRecord,
    child: &mut Child,
    action: &str,
    reason: Option<&str>,
) -> Result<Value> {
    child.record(action, json!({"reason": reason}))?;
    Ok(notify(record, child, "failed", reason))
}

fn notify(
    record: &lifecycle::AgentTaskRunRecord,
    child: &Child,
    state: &str,
    reason: Option<&str>,
) -> Value {
    use homeboy::core::{
        notification_route::NotificationRoute, notify::NotifyEvent, notify_outbox,
    };
    let route = NotificationRoute::from_metadata(&record.metadata);
    let mut event = NotifyEvent::run_completed_with_route(
        child.ship_intent.as_deref().unwrap_or(&record.run_id),
        state,
        route.as_ref(),
    )
    .with_title(format!("Cook ship {state}"));
    event.body = format!(
        "Cook {}: {} {state}{}",
        child.cook,
        child.url,
        reason
            .map(|reason| format!(": {reason}"))
            .unwrap_or_default()
    );
    notify_outbox::dispatch_with_outbox(&event, None);
    json!({"state": state, "pr": child.url, "reason": reason})
}
