//! Independently scheduled feedback work. It never replaces a live attempt's
//! execution intent and can be resumed from the ledger after a daemon restart.

use std::sync::Arc;
use std::time::Duration;

use homeboy_core::daemon::controller_job_driver::ControllerJobExecutionOwner;
use homeboy_core::daemon::orchestration::WorkIntentReceipt;
use homeboy_core::daemon::LocalControllerJobClient;
use homeboy_core::observation::WorkIntent;
use homeboy_core::{Error, Result};
use serde_json::{json, Value};

use super::cook_feedback::{digest, refusal};
use super::{
    CookRecipeStore, CookRecoveryPerformer, CookRecoveryStep, WorkJobHandler, WorkJobInvocation,
    WorkJobStep,
};
use crate::agent_task_feedback::{CookFeedback, CookFeedbackStore, FeedbackState};
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;

const KIND: &str = "cook-feedback-continuation";
const VERSION: u32 = 1;

pub(super) fn enqueue(
    lifecycle: &AgentTaskLifecycleStore,
    feedback: &CookFeedback,
    gates: Option<Value>,
) -> Result<String> {
    let id = feedback_intent_id(feedback, gates.as_ref());
    let mut payload = gates.unwrap_or_else(|| json!({}));
    payload["feedback_key"] = json!(feedback.idempotency_key);
    queue_work(lifecycle, &feedback.cook_id, id, payload)
}

pub(super) fn feedback_intent_id(feedback: &CookFeedback, gates: Option<&Value>) -> String {
    format!(
        "{KIND}-{}",
        digest(
            &json!([
                feedback.cook_id,
                feedback.idempotency_key,
                feedback.submitted_at,
                gates,
            ])
            .to_string()
        )
    )
}

/// Observe an enqueued repair, not just a finding written before enqueue.
pub(crate) fn target_repair_queued(
    lifecycle: &AgentTaskLifecycleStore,
    record: &crate::agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<bool> {
    let Some(key) = super::cook_recovery::recorded_delivery_blocker(record)
        .as_ref()
        .and_then(super::cook_feedback::delivery_repair_key)
    else {
        return Ok(false);
    };
    let Some(cook_id) = record.cook_id() else {
        return Ok(false);
    };
    let index = lifecycle.read_cook_index(cook_id)?;
    if index.cancellation_fence.is_some() || index.latest_run_id != record.run_id {
        return Ok(false);
    }
    let feedback = CookFeedbackStore::new(lifecycle.data_root()).list(cook_id)?;
    let Some(finding) = feedback.iter().find(|item| {
        item.idempotency_key.starts_with(&key)
            && item.state == FeedbackState::Pending
            && item.consumed_by_attempt_id.is_none()
    }) else {
        return Ok(false);
    };
    Ok(lifecycle
        .open_observation_readonly()?
        .work_intent_by_id(&feedback_intent_id(finding, None))?
        .is_some())
}

pub(super) fn queue_work(
    lifecycle: &AgentTaskLifecycleStore,
    cook_id: &str,
    id: String,
    mut payload: Value,
) -> Result<String> {
    let store = lifecycle.open_observation_initialized()?;
    if store.work_intent_by_id(&id)?.is_none() {
        // Anchor to the immutable first attempt, not whichever retry is
        // current when a caller resubmits the same finding.
        let recipes = CookRecipeStore::for_lifecycle_store(lifecycle);
        let recipe = recipes.load_recipe(cook_id)?;
        payload["cook_id"] = json!(cook_id);
        payload["intent_id"] = json!(id);
        let source = recipe.attempts.first().expect("validated Cook recipe");
        store.enqueue_work_intent(&WorkIntent {
            id: id.clone(),
            run_id: source.run_id.clone(),
            kind: KIND.into(),
            version: VERSION,
            retry: None,
            payload,
        })?;
    }
    Ok(id)
}

pub fn register_cook_feedback_work() {
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    REGISTERED.get_or_init(|| {
        super::register_work_job_handler(Arc::new(FeedbackWork)).expect("register feedback work");
        homeboy_core::daemon::orchestration::register_work_intent_scheduler(
            KIND,
            VERSION,
            Arc::new(|request| {
                let id = field(request, "intent_id")?;
                let submission =
                    super::work_job_submission(&FeedbackWork, id.into(), request.clone())?;
                WorkIntentReceipt::scheduled(submit_feedback_job(submission)?)
            }),
        )
        .expect("register feedback work scheduler");
    });
}

#[cfg(test)]
thread_local! {
    pub(super) static FEEDBACK_JOB_SUBMIT: std::cell::Cell<Option<fn(Value) -> Result<String>>> = const { std::cell::Cell::new(None) };
}

fn submit_feedback_job(submission: Value) -> Result<String> {
    #[cfg(test)]
    if let Some(submit) = FEEDBACK_JOB_SUBMIT.get() {
        return submit(submission);
    }
    let client = LocalControllerJobClient::connect_current_build()?;
    Ok(client.submit(submission)?.id.to_string())
}

struct FeedbackWork;

impl WorkJobHandler for FeedbackWork {
    fn work_type(&self) -> &'static str {
        KIND
    }
    fn version(&self) -> u32 {
        VERSION
    }
    fn execution_owner(&self, _: &Value) -> Result<ControllerJobExecutionOwner> {
        // This job only reserves work. Any external child is owned by the
        // Cook's own execution intent, not this feedback job.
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
        field(request, "cook_id")?;
        if request["gates"].is_null() {
            field(request, "feedback_key")?;
        }
        Ok(())
    }
    fn prepare(&self, request: Value) -> Result<Value> {
        Ok(request)
    }
    fn initial_progress(&self, _: &Value) -> Result<Value> {
        Ok(json!({"state": "queued"}))
    }
    fn terminal_result(&self, _: &Value) -> Result<Option<Value>> {
        Ok(None)
    }
    fn advance(&self, checkpoint: Value, _: WorkJobInvocation) -> Result<WorkJobStep> {
        advance_feedback(checkpoint)
    }
    fn cancelled(&self, checkpoint: Value) -> Result<Value> {
        let lifecycle = AgentTaskLifecycleStore::from_environment()?;
        record_failure(
            &lifecycle,
            &checkpoint,
            "the feedback continuation job was cancelled",
        )?;
        Ok(json!({"state": "cancelled"}))
    }
    fn cancel(&self, _: &Value) -> Result<()> {
        Ok(())
    }
}

fn field<'a>(request: &'a Value, name: &str) -> Result<&'a str> {
    request[name]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Error::validation_invalid_argument(name, "missing feedback work identity", None, None)
        })
}

// Bound how long an admitted continuation can wait for a provider to receive
// its finding, including a successor stuck in admission with no live owner.
const FEEDBACK_DELIVERY_TIMEOUT: chrono::Duration = chrono::Duration::hours(24);

fn retry_feedback(mut checkpoint: Value, progress: Value) -> WorkJobStep {
    let retries = checkpoint["wait_retries"].as_u64().unwrap_or(0).min(4);
    checkpoint["wait_retries"] = json!((retries + 1).min(4));
    WorkJobStep::Continue {
        checkpoint,
        progress,
        wait: Duration::from_secs((2 << retries).min(30)),
    }
}

fn attempt_in_flight(
    lifecycle: &AgentTaskLifecycleStore,
    record: &crate::agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<bool> {
    Ok(!record.state().is_terminal()
        || crate::agent_task_lifecycle::CookRunState::is_live_attempt_in_store(lifecycle, record)
        || crate::agent_task_lifecycle::live_gate_owner(record).is_some()
        || super::recovery_step_in_flight(&record.run_id)?.is_some())
}

pub(super) fn advance_feedback(mut checkpoint: Value) -> Result<WorkJobStep> {
    let now = chrono::Utc::now().timestamp_millis();
    let deadline = checkpoint["delivery_deadline_ms"]
        .as_i64()
        .unwrap_or(now + FEEDBACK_DELIVERY_TIMEOUT.num_milliseconds());
    checkpoint["delivery_deadline_ms"] = json!(deadline);
    let cook_id = field(&checkpoint, "cook_id")?;
    let recipes = CookRecipeStore::from_current_data_root()?;
    let lifecycle = recipes.lifecycle_store();
    let driver = recipes.try_acquire_cook_driver(cook_id);
    let result = match &driver {
        Ok(None) => Ok(wait_for_attempt(checkpoint.clone())),
        Ok(Some(_)) => lifecycle.read_cook_index(cook_id).and_then(|index| {
            drive_feedback(checkpoint.clone(), &recipes, &index, now >= deadline)
        }),
        Err(error) => Err(error.clone()),
    };
    let result = match result {
        Ok(WorkJobStep::Continue { .. }) if now >= deadline => {
            Err(refusal(cook_id, "timed out waiting to deliver the finding"))
        }
        result => result,
    };
    drop(driver);
    if let Err(error) = &result {
        record_failure(&lifecycle, &checkpoint, &error.message)?;
    }
    result
}

fn record_failure(
    lifecycle: &AgentTaskLifecycleStore,
    checkpoint: &Value,
    reason: &str,
) -> Result<()> {
    let cook_id = field(checkpoint, "cook_id")?;
    let intent_id = field(checkpoint, "intent_id")?;
    let ledger_result = if let Some(key) = checkpoint["feedback_key"].as_str() {
        let index = lifecycle.read_cook_index(cook_id).ok();
        let run_id = index
            .as_ref()
            .map_or("", |index| index.latest_run_id.as_str());
        CookFeedbackStore::new(lifecycle.data_root())
            .record_continuation_refusal(cook_id, key, run_id, reason)
    } else {
        Ok(())
    };
    lifecycle
        .open_observation_initialized()?
        .record_work_intent_error(intent_id, reason)?;
    ledger_result?;
    if checkpoint["feedback_key"]
        .as_str()
        .is_some_and(|key| key.starts_with("delivery-repair-"))
    {
        super::finish_cook_terminal(lifecycle, cook_id)?;
    }
    Ok(())
}

fn wait_for_attempt(checkpoint: Value) -> WorkJobStep {
    retry_feedback(checkpoint, json!({"state": "waiting_for_attempt"}))
}

fn drive_feedback(
    mut checkpoint: Value,
    recipes: &CookRecipeStore,
    index: &crate::agent_task_lifecycle::AgentTaskCookIndex,
    expired: bool,
) -> Result<WorkJobStep> {
    let cook_id = index.cook_id.as_str();
    let lifecycle = recipes.lifecycle_store();
    let feedback = match checkpoint["feedback_key"].as_str() {
        Some(key) => CookFeedbackStore::new(lifecycle.data_root())
            .list(cook_id)?
            .into_iter()
            .find(|item| item.idempotency_key == key),
        None => None,
    };
    let pending = match &feedback {
        Some(item) if item.state == FeedbackState::Stale => {
            return Err(Error::new(
                homeboy_core::ErrorCode::ValidationInvalidArgument,
                item.stale_reason
                    .as_deref()
                    .unwrap_or("the finding is stale"),
                json!({"field": "cook_feedback", "cook_id": cook_id}),
            ));
        }
        Some(item) => item.state == FeedbackState::Pending,
        None => false,
    };
    if checkpoint["gates"].is_null() && !pending {
        let consumer = feedback.and_then(|item| item.consumed_by_attempt_id);
        // A running attempt can still return its findings to pending if it
        // ends unpublished. Observe its settlement before completing.
        if !expired {
            if let Some(run_id) = consumer.as_deref() {
                let record = lifecycle.read_record_bounded(run_id)?;
                if attempt_in_flight(&lifecycle, &record)? {
                    return Ok(wait_for_attempt(checkpoint));
                }
            }
        }
        return Ok(WorkJobStep::Complete(
            json!({"state": "settled", "run_id": consumer}),
        ));
    }
    // The original delivery job has done its handoff. Leave a returned
    // finding pending for the next attempt or explicit recovery, even if
    // the Cook index has advanced since it was returned.
    if let Some(run_id) = feedback
        .as_ref()
        .and_then(|item| item.consumed_by_attempt_id.as_deref())
    {
        return Ok(WorkJobStep::Complete(
            json!({"state": "settled", "run_id": run_id}),
        ));
    }
    if index.cancellation_fence.is_some() {
        return Err(refusal(cook_id, "the Cook mission was cancelled"));
    }
    if expired {
        return Err(refusal(cook_id, "timed out waiting to deliver the finding"));
    }
    if let Some(run_id) = checkpoint["delivery_run_id"].as_str() {
        let delivery = lifecycle.read_record_bounded(run_id)?;
        if attempt_in_flight(&lifecycle, &delivery)? {
            return Ok(wait_for_attempt(checkpoint));
        }
        return Err(refusal(
            cook_id,
            &format!(
                "attempt {run_id} finished with the finding still pending: {}",
                crate::agent_task_feedback::attempt_diagnostic(&delivery)
            ),
        ));
    }
    let record = lifecycle.read_record_bounded(&index.latest_run_id)?;
    if attempt_in_flight(&lifecycle, &record)? {
        return Ok(wait_for_attempt(checkpoint));
    }
    if !checkpoint["gates"].is_null() {
        let inputs = super::CookRegateInputs {
            gates: Some(
                serde_json::from_value(checkpoint["gates"].clone())
                    .map_err(|error| Error::internal_json(error.to_string(), None))?,
            ),
            ..Default::default()
        };
        recipes.amend_gate_policy(cook_id, &inputs, field(&checkpoint, "reason")?)?;
        if !pending {
            let plan = super::plan_cook_recovery(cook_id)?;
            let regate =
                matches!(
                    plan.step,
                    CookRecoveryStep::Regate | CookRecoveryStep::Repair
                ) || super::cook_promotion::applied_candidate_awaits_verification(&plan.run_id);
            if regate {
                let report = execute_recovery(
                    cook_id,
                    json!({"regate": true, "corrected_gates": inputs.gates}),
                )?;
                return Ok(WorkJobStep::Complete(report));
            }
            return Ok(WorkJobStep::Complete(json!({"state": "amended"})));
        }
        checkpoint["gates"] = Value::Null;
    }
    match admit_continuation(cook_id) {
        Ok(report) => {
            checkpoint["delivery_run_id"] = report["run_id"].clone();
            Ok(retry_feedback(checkpoint, report))
        }
        Err(error) => {
            // Ownership can change between the check and recovery admission.
            // Re-observe it instead of deciding from the refusal's prose.
            let current = lifecycle.read_cook_index(cook_id)?;
            if current.cancellation_fence.is_none()
                && (current.latest_run_id != index.latest_run_id
                    || attempt_in_flight(
                        &lifecycle,
                        &lifecycle.read_record_bounded(&current.latest_run_id)?,
                    )?)
            {
                return Ok(wait_for_attempt(checkpoint));
            }
            Err(error)
        }
    }
}

fn admit_continuation(cook_id: &str) -> Result<Value> {
    let recipes = CookRecipeStore::from_current_data_root()?;
    let lifecycle = recipes.lifecycle_store();
    let recipe = recipes.load_recipe(cook_id)?;
    let index = lifecycle.read_cook_index(cook_id)?;
    let source = &index.latest_run_id;
    // Feedback needs a new prompt, not a replay of a terminal recovery step.
    // Retry admission still enforces the Cook's lineage, budget and placement.
    super::cook_recovery::published_feedback_decision(&lifecycle, &recipe, true)?;
    let (result, code) = crate::recovery_action::ControlPlaneRecoveryPerformer.retry(source)?;
    let successor = result["run_id"].as_str().filter(|run_id| *run_id != source);
    if code != 0 || successor.is_none() {
        return Err(refusal(
            cook_id,
            result["failure"]["message"]
                .as_str()
                .unwrap_or("retry did not admit a new attempt"),
        ));
    }
    Ok(json!({
        "schema": super::cook_recovery::COOK_RECOVERY_SCHEMA,
        "preflight": false,
        "cook_id": cook_id,
        "run_id": successor,
        "status": result["state"],
        "step": {"kind": "retry", "replaces_checkpoint": false},
        "result": result,
    }))
}

fn execute_recovery(cook_id: &str, parameters: Value) -> Result<Value> {
    let parameters = serde_json::from_value(parameters)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let (report, code) = crate::recovery_action::execute(cook_id, parameters)?;
    if code != 0 {
        let failure = &report["failure"];
        let mut error = refusal(
            cook_id,
            failure["message"]
                .as_str()
                .unwrap_or("recovery did not admit work"),
        );
        error.details["recovery_failure"] = failure.clone();
        return Err(error);
    }
    Ok(report)
}
