//! Durable submission of Cook feedback and asynchronous recovery.

use serde_json::{json, Value};

use crate::agent_task_feedback::{CookFeedback, CookFeedbackStore, FeedbackState};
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
    /// Reviewed candidate. Defaults to the published head, selected candidate,
    /// or recorded base when an in-flight Cook has not produced a candidate.
    pub candidate: Option<String>,
    pub author: String,
    pub source: String,
    pub text: String,
    /// Stable retry key. Defaults to a key derived from the finding.
    pub idempotency_key: Option<String>,
}

/// Record the finding and publish its work intent without planning recovery,
/// probing a runner, or waiting for the daemon to start or accept the job.
pub fn submit_cook_feedback(submission: CookFeedbackSubmission) -> Result<Value> {
    record_feedback(
        &super::CookRecipeStore::from_current_data_root()?,
        submission,
        None,
    )
}

/// Snapshot and validate a replacement before handing it to the feedback worker.
/// Without a finding, this changes only gate policy and rescues a red candidate.
pub fn submit_cook_gate_feedback(
    cook_id: &str,
    submission: Option<CookFeedbackSubmission>,
    gates: crate::agent_task_gate::VerifyGateOptions,
) -> Result<Value> {
    let recipes = super::CookRecipeStore::from_current_data_root()?;
    let recipe = feedback_recipe(&recipes, cook_id)?;
    let lifecycle = recipes.lifecycle_store();
    let cook_id = &recipe.cook_id;
    if lifecycle
        .read_cook_index(cook_id)?
        .cancellation_fence
        .is_some()
    {
        return Err(refusal(cook_id, "the Cook mission was cancelled"));
    }
    let replacement = super::CookRegateInputs {
        gates: Some(gates.clone()),
        ..Default::default()
    }
    .recipe_gates(&recipe)?;
    if replacement.has_npm_run_declaration() {
        let workspace = recipe.finalization["source_worktree_path"]
            .as_str()
            .map(std::path::Path::new)
            .ok_or_else(|| {
                Error::invalid_argument_for(
                    "workspace",
                    "Cook requires a workspace before gate declaration preflight",
                    cook_id,
                )
            })?;
        replacement.preflight_declarations(workspace)?;
    }
    let reason = submission
        .as_ref()
        .map(|finding| finding.text.clone())
        .unwrap_or_else(|| "cook-feedback --verify".into());
    let mut payload = json!({"gates": gates, "reason": reason});
    if let Some(submission) = submission {
        return record_feedback(&recipes, submission, Some(payload));
    }
    let id = format!("cook-gate-policy-{}", uuid::Uuid::new_v4());
    let id = super::cook_feedback_work::queue_work(&lifecycle, cook_id, id, payload.take())?;
    Ok(json!({
        "schema": COOK_FEEDBACK_RESULT_SCHEMA,
        "cook_id": cook_id,
        "state": "queued",
        "recovery": {"intent_id": id, "status": "queued"},
        "next_action": format!("homeboy agent-task status {cook_id} --watch"),
    }))
}

/// Retire a pending finding the Cook's latest candidate already satisfies, so
/// that candidate can publish without another provider attempt (#19739). The
/// caller names the candidate, so a vouch never applies to a commit the
/// operator did not review.
pub fn resolve_cook_feedback(
    cook_id: &str,
    feedback_id: &str,
    candidate: &str,
    author: &str,
) -> Result<Value> {
    let recipes = super::CookRecipeStore::from_current_data_root()?;
    let recipe = feedback_recipe(&recipes, cook_id)?;
    let lifecycle = recipes.lifecycle_store();
    let cook_id = &recipe.cook_id;
    let index = lifecycle.read_cook_index(cook_id)?;
    if index.cancellation_fence.is_some() {
        return Err(refusal(cook_id, "the Cook mission was cancelled"));
    }
    let record = lifecycle.read_record(&index.latest_run_id)?;
    if !record.state().is_terminal() {
        return Err(refusal(
            cook_id,
            "its latest attempt is still running and may consume the finding",
        ));
    }
    let latest = delivery_candidate(&record)
        .ok_or_else(|| refusal(cook_id, "its latest attempt has no candidate"))?;
    if latest != candidate && (candidate.len() < 7 || !latest.starts_with(candidate)) {
        return Err(refusal(
            cook_id,
            &format!("`{candidate}` is not its latest candidate `{latest}`"),
        ));
    }
    let feedback = CookFeedbackStore::new(lifecycle.data_root()).resolve(
        cook_id,
        feedback_id,
        &latest,
        author,
    )?;
    let mut result = receipt(&feedback, false);
    result["next_action"] = json!(format!(
        "homeboy agent-task recover {}",
        homeboy_core::error::posix_quote_arg(cook_id)
    ));
    Ok(result)
}

fn feedback_recipe(
    recipes: &super::CookRecipeStore,
    id: &str,
) -> Result<super::AgentTaskCookRecipe> {
    recipes
        .load_recipe(id)
        .or_else(|error| recipes.load_recipe_for_attempt(id, None)?.ok_or(error))
}

fn record_feedback(
    recipes: &super::CookRecipeStore,
    submission: CookFeedbackSubmission,
    gates: Option<Value>,
) -> Result<Value> {
    let lifecycle = recipes.lifecycle_store();
    let recipe = feedback_recipe(recipes, &submission.cook_id)?;
    let cook_id = &recipe.cook_id;
    let index = lifecycle.read_cook_index(cook_id)?;
    let store = CookFeedbackStore::new(lifecycle.data_root());
    let text = submission.text.replace("\r\n", "\n").replace('\r', "\n");
    // An implicit replay still names the original finding if publication has
    // since moved the default candidate. Explicit candidates can submit the
    // same text as a new finding on a different review target.
    let findings = store.list(cook_id)?;
    let existing = findings
        .iter()
        .rev()
        .find(|item| match submission.idempotency_key.as_deref() {
            Some(key) => item.idempotency_key == key,
            None => {
                submission.candidate.is_none()
                    && item.text == text
                    && item.author == submission.author
                    && item.source == submission.source
            }
        });
    let candidate = match (submission.candidate, existing) {
        (Some(candidate), _) => candidate,
        (None, Some(item)) => item.candidate_sha.clone(),
        (None, None) => default_candidate(&lifecycle, &recipe, &index.latest_run_id)?,
    };
    let key = submission
        .idempotency_key
        .or_else(|| existing.map(|item| item.idempotency_key.clone()))
        .unwrap_or_else(|| {
            let material = json!({
                "schema": "homeboy/cook-feedback-idempotency/v1",
                "cook_id": cook_id, "candidate": candidate,
                "author": submission.author, "source": submission.source, "text": text,
            });
            format!("feedback-{}", digest(&material.to_string()))
        });
    if !findings.iter().any(|item| item.idempotency_key == key) {
        if index.cancellation_fence.is_some() {
            return Err(refusal(cook_id, "the Cook mission was cancelled"));
        }
        // A live attempt may consume the finding itself or publish a new
        // head with a fresh rework budget. Its current budget is not final.
        if lifecycle
            .read_run_state(&index.latest_run_id)?
            .is_terminal()
        {
            super::cook_recovery::published_feedback_decision(&lifecycle, &recipe, false)?;
        }
    }
    let (feedback, created) = store.submit(
        cook_id,
        &candidate,
        &submission.author,
        &submission.source,
        &text,
        &key,
    )?;
    if created {
        // Operator feedback is the new input a no-progress `continue` asked
        // for; the next recovery consumes it instead of staying blocked.
        super::cook_recovery::clear_no_progress_marker(&lifecycle, cook_id);
    }
    let mut result = receipt(&feedback, created);
    if feedback.state == FeedbackState::Pending {
        match super::cook_feedback_work::enqueue(&lifecycle, &feedback, gates) {
            Ok(id) => result["recovery"] = json!({"intent_id": id, "status": "queued"}),
            Err(error) => {
                store.record_continuation_refusal(
                    cook_id,
                    &key,
                    &index.latest_run_id,
                    &error.message,
                )?;
                return Err(error);
            }
        }
    }
    Ok(result)
}

pub(super) fn digest(value: &str) -> String {
    homeboy_engine_primitives::content_hash::sha256_hex(value.as_bytes())
}

fn receipt(feedback: &CookFeedback, created: bool) -> Value {
    let cook_id = &feedback.cook_id;
    let state = match feedback.state {
        FeedbackState::Pending => "queued",
        FeedbackState::Consumed => "consumed",
        FeedbackState::Stale => "stale",
        FeedbackState::Superseded => "superseded",
    };
    json!({
        "schema": COOK_FEEDBACK_RESULT_SCHEMA,
        "cook_id": cook_id,
        "run_id": feedback.consumed_by_attempt_id,
        "created": created,
        // The ledger uses the idempotency key as the finding's durable ID.
        "feedback_id": feedback.idempotency_key,
        "idempotency_key": feedback.idempotency_key,
        "state": state,
        "next_action": format!("homeboy agent-task status {} --watch", homeboy_core::error::posix_quote_arg(cook_id)),
        "deduplication": "Re-submitting the same text for this review returns the existing record by its idempotency key.",
        "recovery": null,
        "feedback": feedback,
    })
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

/// Queue the repair a delivery verdict calls for. A verdict queues one repair;
/// `retry_refused` lets an operator queue another after that one could not start.
pub(super) fn submit_delivery_feedback(
    recipes: &super::CookRecipeStore,
    cook_id: &str,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    blocker: Option<&super::CookDeliveryBlocker>,
    retry_refused: bool,
) -> Result<Value> {
    let run_id = &record.run_id;
    let lifecycle = recipes.lifecycle_store();
    let (candidate, source, text, key) = if let Some(blocker) = blocker {
        blocker.require_target_tip(cook_id)?;
        let verdict = blocker.target_move.as_ref();
        let candidate = verdict
            .map(|verdict| verdict.candidate_sha.clone())
            .or_else(|| delivery_candidate(record))
            .ok_or_else(|| refusal(cook_id, "no retained delivery candidate"))?;
        let mut text = format!(
            "Rework candidate {candidate} to resolve this delivery blocker:\n{}",
            blocker.message
        );
        if let Some(verdict) = verdict {
            text.push_str(&format!("\nTarget `{}` at {}", verdict.branch, verdict.tip));
        }
        if !blocker.paths.is_empty() {
            text.push_str(&format!(
                "\nConflicting paths: {}",
                blocker.paths.join(", ")
            ));
        }
        if let Some(output) = &blocker.output {
            text.push_str(&format!("\nRe-verification output:\n{output}"));
        }
        (
            candidate,
            "delivery_blocker",
            text,
            delivery_repair_key(blocker),
        )
    } else {
        let missing = || refusal(cook_id, "no retained candidate gate verdict");
        let promotion =
            super::persisted_promotion_from_record(run_id, record)?.ok_or_else(missing)?;
        let candidate = crate::agent_task_feedback::candidate_sha(record).ok_or_else(missing)?;
        let gates = repairable_gates(&promotion)
            .map(|gate| crate::agent_task_cook_loop::visible_gate_failure(gate, run_id))
            .collect::<Vec<_>>();
        if gates.is_empty() {
            return Err(missing());
        }
        let evidence = serde_json::to_string_pretty(&gates)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        (
            candidate,
            "deterministic_gate",
            format!(
                "Repair the candidate using the retained deterministic gate failure:\n{evidence}"
            ),
            None,
        )
    };
    let mut text = homeboy_core::redaction::redact_string(&text);
    let base = key.unwrap_or_else(|| {
        format!(
            "gate-repair-{}",
            digest(&json!([candidate, text]).to_string())
        )
    });
    let mut key = base.clone();
    let findings = CookFeedbackStore::new(lifecycle.data_root()).list(cook_id)?;
    let earlier: Vec<_> = findings
        .iter()
        .filter(|finding| finding.idempotency_key.starts_with(&base))
        .collect();
    if let Some(last) = earlier.last() {
        // The same verdict may be rendered with different diagnostics. Keep
        // the first finding rather than binding the key to the new wording.
        text = last.text.clone();
        key = if retry_refused && last.continuation_refusal.is_some() {
            format!("{base}-{}", earlier.len() + 1)
        } else {
            last.idempotency_key.clone()
        };
    }
    let recipe = recipes.load_recipe(cook_id)?;
    let next = recipe
        .attempts
        .last()
        .expect("validated Cook recipe")
        .attempt
        .saturating_add(1);
    super::cook_recovery::require_cook_attempt_budget(&lifecycle, &recipe, next)?;
    record_feedback(
        recipes,
        CookFeedbackSubmission {
            cook_id: cook_id.to_string(),
            candidate: Some(candidate),
            author: "homeboy".into(),
            source: source.into(),
            text,
            idempotency_key: Some(key),
        },
        None,
    )
}

pub(super) fn delivery_repair_key(blocker: &super::CookDeliveryBlocker) -> Option<String> {
    if blocker.recovery_step() != Some(super::CookRecoveryStep::RepairTarget) {
        return None;
    }
    let verdict = blocker.target_move.as_ref()?;
    Some(format!(
        "delivery-repair-{}",
        digest(
            &json!([
                blocker.code.as_str(),
                verdict.cause,
                verdict.branch,
                verdict.tip,
                verdict.candidate_sha,
            ])
            .to_string()
        )
    ))
}

pub(super) fn delivery_candidate(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<String> {
    crate::agent_task_feedback::candidate_sha(record).or_else(|| {
        record
            .candidate()
            .map(|candidate| candidate.candidate_sha.clone())
    })
}

fn default_candidate(
    lifecycle: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::AgentTaskCookRecipe,
    latest_run_id: &str,
) -> Result<String> {
    let cook_id = &recipe.cook_id;
    if let Some(candidate) = super::published_feedback_candidate(cook_id)? {
        return Ok(candidate);
    }
    if let Ok(selection) = agent_task_lifecycle::select_cook_candidate_in_store(lifecycle, cook_id)
    {
        if let Some(candidate) = selection.selected_candidate_sha.or_else(|| {
            lifecycle
                .read_record_bounded(&selection.run_id)
                .ok()
                .and_then(|record| crate::agent_task_feedback::candidate_sha(&record))
        }) {
            return Ok(candidate);
        }
    }
    if let Some(base) = recipe.finalization["task_base_sha"].as_str() {
        return Ok(base.to_owned());
    }
    if !lifecycle.read_run_state(latest_run_id)?.is_terminal() {
        // Before the first workspace is pinned, bind the finding to the
        // exact attempt the operator reviewed rather than inventing a SHA.
        return Ok(format!("attempt:{latest_run_id}"));
    }
    Err(refusal(
        cook_id,
        "no candidate or pinned base is recorded; pass --candidate explicitly",
    ))
}

pub(super) fn refusal(cook_id: &str, reason: &str) -> Error {
    Error::validation_invalid_argument(
        "cook_feedback",
        format!("Cannot continue feedback for Cook {cook_id}: {reason}"),
        Some(cook_id.to_string()),
        Some(vec![format!(
            "homeboy agent-task status {} --watch",
            homeboy_core::error::posix_quote_arg(cook_id)
        )]),
    )
}
