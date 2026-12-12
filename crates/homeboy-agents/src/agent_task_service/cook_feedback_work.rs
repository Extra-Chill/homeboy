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
use super::{CookRecipeStore, CookRecoveryStep, WorkJobHandler, WorkJobInvocation, WorkJobStep};
use crate::agent_task_feedback::{CookFeedback, CookFeedbackStore, FeedbackState};
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;

const KIND: &str = "cook-feedback-continuation";
const VERSION: u32 = 1;

pub(super) fn enqueue(
    lifecycle: &AgentTaskLifecycleStore,
    feedback: &CookFeedback,
    gates: Option<Value>,
) -> Result<String> {
    let id = format!(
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
    );
    let mut payload = gates.unwrap_or_else(|| json!({}));
    payload["feedback_key"] = json!(feedback.idempotency_key);
    queue_work(lifecycle, &feedback.cook_id, id, payload)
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
    fn cancelled(&self, _: Value) -> Result<Value> {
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

fn retry_feedback(mut checkpoint: Value) -> WorkJobStep {
    let retries = checkpoint["wait_retries"].as_u64().unwrap_or(0).min(4);
    checkpoint["wait_retries"] = json!((retries + 1).min(4));
    WorkJobStep::Continue {
        checkpoint,
        progress: json!({"state": "waiting_for_attempt"}),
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

pub(super) fn advance_feedback(checkpoint: Value) -> Result<WorkJobStep> {
    let cook_id = field(&checkpoint, "cook_id")?;
    let key = checkpoint["feedback_key"].as_str();
    let recipes = CookRecipeStore::from_current_data_root()?;
    let lifecycle = recipes.lifecycle_store();
    let store = CookFeedbackStore::new(lifecycle.data_root());
    let pending = match key {
        Some(key) => store
            .list(cook_id)?
            .iter()
            .any(|item| item.idempotency_key == key && item.state == FeedbackState::Pending),
        None => false,
    };
    if checkpoint["gates"].is_null() && !pending {
        return Ok(WorkJobStep::Complete(json!({"state": "settled"})));
    }
    let Some(_driver) = recipes.try_acquire_cook_driver(cook_id)? else {
        return Ok(retry_feedback(checkpoint));
    };
    let index = lifecycle.read_cook_index(cook_id)?;
    let record_refusal = |error: Error, run_id: &str| {
        if let Some(key) = key {
            store.record_continuation_refusal(cook_id, key, run_id, &error.message)?;
        }
        Err(error)
    };
    if index.cancellation_fence.is_some() {
        return record_refusal(
            refusal(cook_id, "the Cook mission was cancelled"),
            &index.latest_run_id,
        );
    }
    let record = lifecycle.read_record_bounded(&index.latest_run_id)?;
    if attempt_in_flight(&lifecycle, &record)? {
        return Ok(retry_feedback(checkpoint));
    }
    if !checkpoint["gates"].is_null() {
        let inputs = super::CookRegateInputs {
            gates: Some(
                serde_json::from_value(checkpoint["gates"].clone())
                    .map_err(|error| Error::internal_json(error.to_string(), None))?,
            ),
            ..Default::default()
        };
        // A retained red candidate needs no provider revision. Amend first so
        // the same policy is also used if recovery needs a later attempt.
        recipes.amend_gate_policy(cook_id, &inputs, field(&checkpoint, "reason")?)?;
        let plan = super::plan_cook_recovery(cook_id)?;
        let regate =
            matches!(
                plan.step,
                CookRecoveryStep::Regate
                    | CookRecoveryStep::BaselineRed { .. }
                    | CookRecoveryStep::Repair
            ) || super::cook_promotion::applied_candidate_awaits_verification(&plan.run_id);
        if regate {
            let report = execute_recovery(
                cook_id,
                json!({"regate": true, "corrected_gates": inputs.gates}),
            )?;
            return Ok(WorkJobStep::Complete(report));
        }
        if !pending {
            return Ok(WorkJobStep::Complete(json!({"state": "amended"})));
        }
    }
    if !crate::agent_task_feedback::has_pending(&lifecycle, cook_id) {
        return Ok(WorkJobStep::Complete(json!({"state": "settled"})));
    }
    match admit_continuation(cook_id) {
        Ok(report) if recovery_in_flight(&report) => Ok(retry_feedback(checkpoint)),
        Ok(report) => Ok(WorkJobStep::Complete(report)),
        Err(error) => {
            // Ownership can change between the check and recovery admission.
            // Re-observe it instead of deciding from the refusal's prose.
            let current = lifecycle.read_cook_index(cook_id)?;
            if current.cancellation_fence.is_none()
                && (current.latest_run_id != index.latest_run_id
                    || homeboy_core::admission_verdict::AdmissionVerdict::for_error(&error)
                        .is_wait()
                    || super::cook_recovery::is_transient_recovery_failure(
                        &error.details["recovery_failure"],
                    )
                    || attempt_in_flight(
                        &lifecycle,
                        &lifecycle.read_record_bounded(&current.latest_run_id)?,
                    )?)
            {
                return Ok(retry_feedback(checkpoint));
            }
            record_refusal(error, &current.latest_run_id)
        }
    }
}

pub(super) fn admit_continuation(cook_id: &str) -> Result<Value> {
    let plan = super::plan_cook_recovery(cook_id)?;
    match plan.step {
        CookRecoveryStep::Retry {
            replaces_checkpoint: false,
        }
        | CookRecoveryStep::Continue { .. } => {}
        CookRecoveryStep::None { reason }
        | CookRecoveryStep::BaselineRed { reason }
        | CookRecoveryStep::NotRecoverable { reason, .. }
        | CookRecoveryStep::DependencyHydrationFailed { reason, .. } => {
            return Err(refusal(cook_id, &reason));
        }
        CookRecoveryStep::Blocked { blocker, .. } => return Err(refusal(cook_id, &blocker)),
        step => {
            return Err(refusal(
                cook_id,
                &format!(
                    "recovery requires `{}` first",
                    step.action_name().unwrap_or("none")
                ),
            ))
        }
    }
    let report = execute_recovery(cook_id, json!({}))?;
    if !matches!(report["step"]["kind"].as_str(), Some("retry" | "continue"))
        && !recovery_in_flight(&report)
    {
        return Err(refusal(cook_id, "recovery did not admit a continuation"));
    }
    Ok(report)
}

fn recovery_in_flight(report: &Value) -> bool {
    matches!(
        report["status"].as_str(),
        Some("step_in_flight" | "in_flight")
    )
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
