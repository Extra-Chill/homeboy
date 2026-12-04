//! Independently scheduled feedback work. It never replaces a live attempt's
//! execution intent and can be resumed from the ledger after a daemon restart.

use std::sync::Arc;
use std::time::Duration;

use homeboy_core::daemon::controller_job_driver::ControllerJobExecutionOwner;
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
) -> Result<String> {
    let id = format!(
        "{KIND}-{}",
        digest(
            &json!([
                feedback.cook_id,
                feedback.idempotency_key,
                feedback.submitted_at
            ])
            .to_string()
        )
    );
    let store = lifecycle.open_observation_initialized()?;
    if store.work_intent_by_id(&id)?.is_none() {
        // Anchor to the immutable first attempt, not whichever retry is
        // current when a caller resubmits the same finding.
        let recipes = CookRecipeStore::for_lifecycle_store(lifecycle);
        let recipe = recipes.load_recipe(&feedback.cook_id)?;
        let source = recipe.attempts.first().expect("validated Cook recipe");
        store.enqueue_work_intent(&WorkIntent {
            id: id.clone(),
            run_id: source.run_id.clone(),
            kind: KIND.into(),
            version: VERSION,
            payload: json!({"cook_id": feedback.cook_id, "feedback_key": feedback.idempotency_key, "intent_id": id}),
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
                let client = LocalControllerJobClient::connect_current_build()?;
                Ok(json!({"job_id": client.submit(submission)?.id.to_string()}))
            }),
        )
        .expect("register feedback work scheduler");
    });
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
        field(request, "feedback_key")?;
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

pub(super) fn advance_feedback(checkpoint: Value) -> Result<WorkJobStep> {
    let cook_id = field(&checkpoint, "cook_id")?;
    let key = field(&checkpoint, "feedback_key")?;
    let recipes = CookRecipeStore::from_current_data_root()?;
    let lifecycle = recipes.lifecycle_store();
    let store = CookFeedbackStore::new(lifecycle.data_root());
    let waiting = || WorkJobStep::Continue {
        checkpoint: checkpoint.clone(),
        progress: json!({"state": "waiting_for_attempt"}),
        wait: Duration::from_secs(2),
    };
    if !store
        .list(cook_id)?
        .iter()
        .any(|item| item.idempotency_key == key && item.state == FeedbackState::Pending)
    {
        return Ok(WorkJobStep::Complete(json!({"state": "settled"})));
    }
    let Some(_driver) = recipes.try_acquire_cook_driver(cook_id)? else {
        return Ok(waiting());
    };
    let index = lifecycle.read_cook_index(cook_id)?;
    if index.cancellation_fence.is_some() {
        return Err(refusal(cook_id, "the Cook mission was cancelled"));
    }
    let record = lifecycle.read_record_bounded(&index.latest_run_id)?;
    if !record.state().is_terminal()
        || crate::agent_task_lifecycle::live_gate_owner(&record).is_some()
        || super::live_cook_continuation(&record).is_some()
    {
        return Ok(waiting());
    }
    if !crate::agent_task_feedback::has_pending(&lifecycle, cook_id) {
        return Ok(WorkJobStep::Complete(json!({"state": "settled"})));
    }
    admit_continuation(cook_id).map(WorkJobStep::Complete)
}

pub(super) fn admit_continuation(cook_id: &str) -> Result<Value> {
    let plan = super::plan_cook_recovery(cook_id)?;
    match plan.step {
        CookRecoveryStep::Retry {
            replaces_checkpoint: false,
        }
        | CookRecoveryStep::Continue { .. } => {}
        CookRecoveryStep::None { reason } => return Err(refusal(cook_id, &reason)),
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
    let parameters = serde_json::from_value(json!({}))
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let (report, code) = crate::recovery_action::execute(cook_id, parameters)?;
    if code != 0 {
        return Err(refusal(
            cook_id,
            report["failure"]["message"]
                .as_str()
                .unwrap_or("recovery did not admit a continuation"),
        ));
    }
    if !matches!(report["step"]["kind"].as_str(), Some("retry" | "continue"))
        && report["status"] != "step_in_flight"
    {
        return Err(refusal(cook_id, "recovery did not admit a continuation"));
    }
    Ok(report)
}
