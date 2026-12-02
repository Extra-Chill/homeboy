//! `agent-task cook-feedback`: record review feedback and admit the
//! continuation that consumes it, or refuse.
//!
//! Feedback is never left pending without a consumer: a Cook driver waiting
//! on required CI takes it on its next poll, or the recovery planner admits a
//! continuation and its run ID is returned, or the finding is withdrawn and
//! the submission fails with the planner's refusal.

use serde_json::Value;

use crate::agent_task_feedback::{CookFeedbackStore, FeedbackState};
use crate::agent_task_gate::{
    AgentTaskGateFailureClassification, AgentTaskGateReport, AgentTaskGateStatus,
    AgentTaskGateTermination,
};
use crate::agent_task_lifecycle;
use crate::agent_task_promotion::AgentTaskPromotionReport;
use homeboy_core::{Error, Result};

pub const COOK_FEEDBACK_RESULT_SCHEMA: &str = "homeboy/agent-task-cook-feedback-result/v1";

/// One operator finding for a Cook.
#[derive(Debug, Clone, Default)]
pub struct CookFeedbackSubmission {
    pub cook_id: String,
    /// Reviewed candidate. Defaults to the Cook's published PR head, else its
    /// selected candidate.
    pub candidate: Option<String>,
    pub author: String,
    pub source: String,
    pub text: String,
    /// Stable retry key. Defaults to a key derived from the finding.
    pub idempotency_key: Option<String>,
}

/// Record `submission` and admit the continuation that consumes it.
pub fn submit_cook_feedback(submission: CookFeedbackSubmission) -> Result<Value> {
    let cook_id = submission.cook_id.as_str();
    let candidate = match submission.candidate.clone() {
        Some(candidate) => candidate,
        None => default_candidate(cook_id)?,
    };
    let text = submission.text.replace("\r\n", "\n").replace('\r', "\n");
    let idempotency_key = submission.idempotency_key.clone().unwrap_or_else(|| {
        let material = serde_json::json!({
            "schema": "homeboy/cook-feedback-idempotency/v1",
            "cook_id": cook_id,
            "candidate": candidate,
            "author": submission.author,
            "source": submission.source,
            "text": text,
        });
        format!(
            "feedback-{}",
            homeboy_engine_primitives::content_hash::sha256_hex(
                serde_json::to_string(&material)
                    .unwrap_or_default()
                    .as_bytes()
            )
        )
    });
    super::published_feedback_admission(cook_id)?;
    let store = CookFeedbackStore::from_current_data_root()?;
    let (feedback, created) = store.submit(
        cook_id,
        &candidate,
        &submission.author,
        &submission.source,
        &text,
        &idempotency_key,
    )?;
    let result = |run_id: Option<String>, recovery: Value, feedback| {
        serde_json::json!({
            "schema": COOK_FEEDBACK_RESULT_SCHEMA,
            "cook_id": cook_id,
            "run_id": run_id,
            "created": created,
            "recovery": recovery,
            "feedback": feedback,
        })
    };
    match feedback.state {
        FeedbackState::Pending => {}
        // A replay of feedback an attempt already consumed names that attempt.
        FeedbackState::Consumed => {
            return Ok(result(
                feedback.consumed_by_attempt_id.clone(),
                Value::Null,
                feedback,
            ))
        }
        FeedbackState::Stale | FeedbackState::Superseded => {
            return Err(refusal(
                cook_id,
                format!(
                    "Feedback `{idempotency_key}` is already {}; submit new feedback for the current candidate",
                    serde_json::to_value(&feedback.state)
                        .ok()
                        .and_then(|state| state.as_str().map(str::to_string))
                        .unwrap_or_default()
                ),
                Value::Null,
            ))
        }
    }
    // A driver waiting on CI holds the continuation claim for the whole wait;
    // the wait yields to the feedback and dispatches the next attempt itself.
    let recipes = super::CookRecipeStore::from_current_data_root()?;
    if super::cook_ci::driver_awaits_ci(&recipes, cook_id)? {
        let watch = format!(
            "homeboy agent-task status {} --watch",
            homeboy_core::error::posix_quote_arg(cook_id)
        );
        return Ok(result(
            None,
            serde_json::json!({
                "step": {
                    "kind": "none",
                    "reason": "The Cook driver is waiting on required CI; it stops waiting on its next poll and dispatches the next attempt with this feedback",
                },
                "next_action": watch,
            }),
            feedback,
        ));
    }
    match admit_continuation(cook_id) {
        Ok((run_id, recovery)) => Ok(result(Some(run_id), recovery, feedback)),
        // Withdraw only feedback this submission recorded. A replay of
        // pending feedback belongs to the continuation its first submission
        // admitted; withdrawing it leaves that rework nothing to apply.
        Err(error) => {
            if created {
                store.withdraw(cook_id, &idempotency_key)?;
            }
            Err(error)
        }
    }
}

/// Select actual candidate verdicts, not failed gate setup or interrupted runs.
pub(super) fn repairable_gates(
    promotion: &AgentTaskPromotionReport,
) -> impl Iterator<Item = &AgentTaskGateReport> {
    promotion.finalization_blocking_gates().filter(|gate| {
        gate.status == AgentTaskGateStatus::Failed
            && gate.termination == AgentTaskGateTermination::Completed
            && gate.failure_evidence.as_ref().is_some_and(|evidence| {
                evidence.classification == AgentTaskGateFailureClassification::CandidateCode
            })
    })
}

pub(super) fn submit_gate_feedback(cook_id: &str, run_id: &str) -> Result<Value> {
    let record = agent_task_lifecycle::exact_record(run_id)?;
    let missing = || {
        refusal(
            cook_id,
            "No retained candidate gate verdict".into(),
            Value::Null,
        )
    };
    let promotion = super::persisted_promotion_from_record(run_id, &record)?.ok_or_else(missing)?;
    let candidate = crate::agent_task_feedback::candidate_sha(&record).ok_or_else(missing)?;
    let gates = repairable_gates(&promotion)
        .map(|gate| crate::agent_task_cook_loop::visible_gate_failure(gate, run_id))
        .collect::<Vec<_>>();
    if gates.is_empty() {
        return Err(missing());
    }
    let evidence = serde_json::to_string_pretty(&gates)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    submit_cook_feedback(CookFeedbackSubmission {
        cook_id: cook_id.to_string(),
        candidate: Some(candidate),
        author: "homeboy".into(),
        source: "deterministic_gate".into(),
        text: homeboy_core::redaction::redact_string(&format!(
            "Repair the candidate using the retained deterministic gate failure:\n{evidence}"
        )),
        ..Default::default()
    })
}

/// The published PR head, else the Cook's selected candidate.
fn default_candidate(cook_id: &str) -> Result<String> {
    if let Some(candidate) = super::published_feedback_candidate(cook_id)? {
        return Ok(candidate);
    }
    let selection = super::select_cook_candidate(cook_id)?;
    let details = || Some(serde_json::to_string(&selection).unwrap_or_default());
    if selection.incomplete || selection.run_id.is_empty() {
        return Err(Error::validation_invalid_argument(
            "candidate",
            "Cook candidate selection is incomplete; inspect `agent-task status` and retry",
            details(),
            None,
        ));
    }
    agent_task_lifecycle::exact_record(&selection.run_id)
        .ok()
        .and_then(|record| crate::agent_task_feedback::candidate_sha(&record))
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "candidate",
                "could not derive a canonical candidate identity; pass --candidate explicitly",
                details(),
                None,
            )
        })
}

/// Perform the recovery step that consumes pending feedback, returning the
/// continuation's run ID and the recovery receipt.
fn admit_continuation(cook_id: &str) -> Result<(String, Value)> {
    use super::CookRecoveryStep;
    let plan = super::plan_cook_recovery(cook_id)?;
    match &plan.step {
        CookRecoveryStep::Retry {
            replaces_checkpoint: false,
        }
        | CookRecoveryStep::Continue { .. } => {}
        CookRecoveryStep::None { reason } => {
            return Err(refusal(cook_id, reason.clone(), Value::Null))
        }
        CookRecoveryStep::Blocked { blocker, .. } => {
            return Err(refusal(cook_id, blocker.clone(), Value::Null))
        }
        step => {
            return Err(refusal(
                cook_id,
                format!(
                    "No continuation can consume feedback while recovery's next step is `{}`; run `homeboy agent-task recover {}` first",
                    step.action_name().unwrap_or("none"),
                    homeboy_core::error::posix_quote_arg(cook_id)
                ),
                Value::Null,
            ))
        }
    }
    let parameters = serde_json::from_value(serde_json::json!({}))
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let (recovery, exit_code) = crate::recovery_action::execute(cook_id, parameters)?;
    // Only a step that dispatched a continuation consumes the feedback.
    let dispatched = matches!(
        recovery["step"]["kind"].as_str(),
        Some("retry" | "continue")
    );
    let run_id = recovery["run_id"].as_str().map(str::to_string);
    match run_id {
        Some(run_id) if exit_code == 0 && dispatched => Ok((run_id, recovery)),
        _ => {
            let message = recovery["failure"]["message"]
                .as_str()
                .or_else(|| recovery["step"]["reason"].as_str())
                .unwrap_or("Recovery did not admit a continuation")
                .to_string();
            Err(refusal(cook_id, message, recovery))
        }
    }
}

fn refusal(cook_id: &str, reason: String, recovery: Value) -> Error {
    let mut error = Error::validation_invalid_argument(
        "cook_feedback",
        format!("Feedback refused because no continuation can consume it: {reason}"),
        Some(cook_id.to_string()),
        None,
    );
    if !recovery.is_null() {
        error.details["recovery"] = recovery;
    }
    error
}
