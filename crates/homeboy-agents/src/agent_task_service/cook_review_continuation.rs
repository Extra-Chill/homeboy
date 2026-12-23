//! The review-only continuation for a gate-green candidate whose agent
//! session ended before it wrote its review form (#20482).
//!
//! The continuation is one tool-restricted provider turn on the retained
//! destination worktree: it may read the candidate but not write, and it
//! declares only the `review_form` output. Its form is recorded as the run's
//! supplied review form, which publication already reads ahead of the agent's
//! own. When it supplies no usable form, publication stops with the typed
//! `review_missing` delivery blocker, and a flagless `agent-task recover`
//! runs the continuation again.

use serde_json::{json, Value};

use super::CookRequest;
use crate::agent_task::AgentTaskWorkspaceMode;
use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
use crate::agent_task_promotion::AgentTaskPromotionReport;
use crate::agent_task_review_dossier::{
    AiFilledReviewForm, PrTitlePolicy, AI_REVIEW_FORM_OUTPUT_KEY,
};
use crate::agent_task_scheduler::{AgentTaskScheduler, SharedAgentTaskExecutor};
use homeboy_core::Result;

/// Provenance `source` of a form the review continuation recorded.
pub(super) const REVIEW_CONTINUATION_SOURCE: &str = "review_continuation";

/// Run the review continuation for `run_id` when its green candidate has no
/// usable review, and record the form it returns. Returns whether the run now
/// has a usable review. The continuation is a provider session on this host, so
/// a host that denies local placement refuses it. A refused or failed
/// continuation is not an error: publication reports the missing review as
/// `review_missing`.
pub(super) fn continue_missing_review(
    lifecycle_store: &AgentTaskLifecycleStore,
    executor: SharedAgentTaskExecutor,
    options: &CookRequest,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> bool {
    match run_review_continuation(lifecycle_store, executor, options, run_id, promotion) {
        Ok(reviewed) => reviewed,
        Err(error) => {
            homeboy_core::log_status!(
                "review",
                "review continuation for {run_id} failed: {}",
                error.message
            );
            false
        }
    }
}

fn run_review_continuation(
    lifecycle_store: &AgentTaskLifecycleStore,
    executor: SharedAgentTaskExecutor,
    options: &CookRequest,
    run_id: &str,
    promotion: &AgentTaskPromotionReport,
) -> Result<bool> {
    if !promotion.applied_with_passing_verdict() {
        return Ok(false);
    }
    let title_policy = PrTitlePolicy::from_plan(&options.identity.initial_plan);
    let record = lifecycle_store.read_record(run_id)?;
    if super::cook_promotion::supplied_review_form_from_metadata(&record.metadata, run_id)?
        .is_some()
    {
        return Ok(true);
    }
    let aggregate = lifecycle_store.read_aggregate(run_id)?;
    if matches!(
        super::cook::review_form_from_aggregate(&aggregate),
        Ok(Some(form)) if form.validate(title_policy).is_ok()
    ) {
        return Ok(true);
    }
    // A read-only turn cannot restore what a stopped agent left broken, so it
    // must not vouch for that candidate (#21118).
    if super::cook::unconfirmed_timeout_candidate(&aggregate).is_some() {
        return Ok(false);
    }
    let plan = lifecycle_store.read_controller_plan(run_id)?;
    let selected = aggregate
        .selected_outcome()
        .map(|outcome| outcome.task_id.as_str());
    let Some(source) = selected
        .and_then(|task_id| plan.tasks.iter().find(|task| task.task_id == task_id))
        .or_else(|| plan.tasks.first())
    else {
        return Ok(false);
    };
    let Some(worktree) = promotion
        .provenance
        .get("worktree_path")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| promotion.target.path.clone())
    else {
        return Ok(false);
    };

    crate::agent_task_provider::enforce_agent_task_local_execution_policy(
        homeboy_core::placement_policy::local_denial().as_ref(),
        None,
    )?;

    let mut request = source.clone();
    request.task_id = format!("{}-review", source.task_id);
    request.parent_plan_id = Some(run_id.to_string());
    request.workspace.mode = AgentTaskWorkspaceMode::Existing;
    request.workspace.root = Some(worktree);
    request.policy.write = "none".to_string();
    request.policy.grant_workspace_read_tool();
    request.expected_artifacts.clear();
    request.artifact_declarations.clear();
    request
        .output_declarations
        .retain(|declaration| declaration.name == AI_REVIEW_FORM_OUTPUT_KEY);
    // The Cook's execution deadline is what ended the session; the
    // continuation keeps the per-turn limits, not the spent deadline.
    request.limits.execution_deadline_unix_ms = None;
    if !request.inputs.is_object() {
        request.inputs = json!({});
    }
    // The facts travel as data; wording stays the task's own (#15818).
    request.inputs["cook_loop"] = json!({
        "review_continuation": true,
        "source_run_id": run_id,
        "candidate": promotion.candidate,
        "changed_files": promotion.changed_files,
        "verified_commands": crate::agent_task_review_dossier::verified_commands_from_promotion(promotion),
        "review_form_feedback": AiFilledReviewForm::requirement_feedback(),
    });

    let mut review_plan = plan.clone();
    review_plan.plan_id = format!("{}-review", plan.plan_id);
    review_plan.tasks = vec![request.clone()];
    review_plan.services.clear();
    review_plan.postprocess_steps.clear();
    review_plan.artifact_outputs.clear();
    let used_rotations = super::cook_budget::execution_budget_usage(&aggregate).provider_rotations;
    let budget = &mut review_plan.options.execution_budget;
    budget.deadline_unix_ms = None;
    // One continuation: no same-provider retry. It may rotate provider only
    // within the rotations the Cook has left.
    budget.max_same_provider_retries = 0;
    budget.max_provider_rotations = budget.max_provider_rotations.saturating_sub(used_rotations);
    budget.max_provider_executions = budget.max_provider_rotations.saturating_add(1);
    review_plan.options.retry.max_retries_total = Some(0);

    homeboy_core::log_status!(
        "review",
        "candidate passed its gates without a review; running the review continuation for {run_id}"
    );
    let reviewed = AgentTaskScheduler::new(executor)
        .with_lifecycle_store(lifecycle_store.clone())
        .run(review_plan);
    let Some(outcome) = reviewed.outcomes.first() else {
        return Ok(false);
    };
    let form = match AiFilledReviewForm::from_outcome_outputs(&outcome.outputs) {
        Ok(Some(form)) => form,
        Ok(None) => return Ok(false),
        Err(error) => {
            homeboy_core::log_status!(
                "review",
                "review continuation form refused: {}",
                error.message
            );
            return Ok(false);
        }
    };
    if let Err(error) = form.validate(title_policy).and(form.ensure_publishable()) {
        homeboy_core::log_status!(
            "review",
            "review continuation form refused: {}",
            error.message
        );
        return Ok(false);
    }
    let model = outcome
        .metadata
        .get("model")
        .and_then(Value::as_str)
        .or(request.executor.model())
        .filter(|model| !model.trim().is_empty())
        .unwrap_or(&request.executor.backend)
        .to_string();
    let submission = super::cook_promotion::AgentTaskSuppliedReviewForm {
        form,
        tool: request.executor.backend.clone(),
        model,
        operator: "the Homeboy review continuation".to_string(),
    };
    super::cook_promotion::persist_supplied_review_form(
        lifecycle_store,
        run_id,
        &submission,
        promotion,
        options,
        REVIEW_CONTINUATION_SOURCE,
    )?;
    Ok(true)
}

/// The review continuation a flagless `agent-task recover` runs before it
/// publishes a gate-green candidate whose review is missing.
pub(super) fn continue_missing_review_for_recovery(
    cook_id: &str,
    run_id: &str,
    executor: SharedAgentTaskExecutor,
) -> bool {
    let attempt = || -> Result<bool> {
        let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
        let Some(promotion) = super::cook_promotion::persisted_promotion_for_attempt_in_store(
            &lifecycle_store,
            run_id,
        )?
        else {
            return Ok(false);
        };
        let recipe = super::load_recipe(cook_id)?;
        let options = super::reconstruct_options_without_dispatcher(&recipe)?;
        Ok(continue_missing_review(
            &lifecycle_store,
            executor,
            &options,
            run_id,
            &promotion,
        ))
    };
    attempt().unwrap_or_else(|error| {
        homeboy_core::log_status!(
            "review",
            "review continuation for {run_id} could not start: {}",
            error.message
        );
        false
    })
}
