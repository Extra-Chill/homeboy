//! Resolve provider placement before a pending Cook workspace is ensured.

use super::cook::*;
use crate::agent_task_lifecycle::{
    LabPreacceptanceFallback, LabPreacceptanceFallbackReason, LabPreacceptanceReceipt,
    LabPreacceptanceState,
};
use homeboy_lab_contract::{EffectiveExecutionPlacement, Placement, RunnerSelectionSource};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LabPreacceptance {
    Proceed,
    Queued,
}

pub(super) fn resolve_before_provisioning(
    recipe_store: &CookRecipeStore,
    lifecycle: &AgentTaskLifecycleStore,
    recipe: &mut super::AgentTaskCookRecipe,
    options: &mut CookRequest,
    observer: Option<&CookProgressObserver<'_>>,
    deadline: std::time::Duration,
) -> Result<LabPreacceptance> {
    let run_id = &options.identity.initial_run_id;
    if let Some(fallback) = &recipe.preacceptance_fallback {
        if fallback.run_id != *run_id {
            return Ok(LabPreacceptance::Proceed);
        }
        // Replay after a recorded fallback repairs the lifecycle projection
        // from the recipe without contacting Lab again.
        lifecycle.record_lab_preacceptance(run_id, fallback.clone())?;
        lifecycle.adopt_execution_placement(
            run_id,
            &fallback.decision,
            agent_task_lifecycle::ExecutionPlacementSource::CookMission,
        )?;
        record_local_outcome(lifecycle, run_id, &fallback.decision)?;
        return Ok(LabPreacceptance::Proceed);
    }
    let Some(dispatcher) = &options.provider_transport.attempt_dispatcher else {
        return Ok(LabPreacceptance::Proceed);
    };
    let Some(live_decision) = dispatcher.placement_decision() else {
        return Ok(LabPreacceptance::Proceed);
    };
    let decision = super::cook_pre_execution::recipe_attempt_dispatch_placement(recipe)
        .ok_or_else(|| {
            Error::internal_unexpected("Lab preacceptance requires a durable placement decision")
        })?;
    let record = lifecycle.read_record(run_id)?;
    if live_decision != &decision
        || record
            .execution_placement_decision()
            .is_none_or(|recorded| recorded.decision_id != decision.decision_id)
    {
        return Err(Error::validation_invalid_argument(
            "execution_placement_decision",
            "Lab dispatcher does not match the durable Cook placement decision",
            Some(run_id.to_string()),
            None,
        ));
    }
    if record.lab_preacceptance().is_some_and(|prior| {
        prior.state == LabPreacceptanceState::Ready
            && prior.decision.decision_id == decision.decision_id
    }) {
        return Ok(LabPreacceptance::Proceed);
    }
    let runner = decision.runner.as_ref().ok_or_else(|| {
        Error::internal_unexpected("Lab preacceptance requires a durable runner selection")
    })?;
    let cook_id = &options.identity.cook_id;
    let cancelled = || super::cook_spine::provider_lookup_cancelled(lifecycle, cook_id, run_id);
    let result = run_cook_startup_phase(
        lifecycle,
        observer,
        cook_id,
        run_id,
        "lab_preacceptance",
        || {
            // A runner momentarily full of short-lived gate jobs is busy, not
            // broken: wait through transient refusals the way the Lab handoff
            // does instead of terminalizing the Cook (#19733). Hard refusals
            // still fail on the first attempt.
            Ok(homeboy_core::substrate_wait::wait_through(
                "Cook Lab preacceptance",
                deadline,
                cancelled,
                |error, waited| {
                    let _ = report_cook_progress(
                        lifecycle,
                        observer,
                        cook_id,
                        run_id,
                        "lab_preacceptance",
                        1,
                        Some(&format!(
                            "waiting through retryable runner condition (waited {}s): {}",
                            waited.as_secs(),
                            error.message
                        )),
                    );
                },
                || dispatcher.prepare_for_cook(),
            ))
        },
    )?;
    let mut receipt = LabPreacceptanceReceipt {
        state: LabPreacceptanceState::Ready,
        decision: decision.clone(),
        runner_id: runner.runner_id.clone(),
        run_id: run_id.clone(),
        error_code: None,
        fallback: None,
    };
    let error = match result {
        Ok(()) => {
            lifecycle.record_lab_preacceptance(run_id, receipt)?;
            return Ok(LabPreacceptance::Proceed);
        }
        Err(error) => error,
    };
    if homeboy_core::substrate_wait::is_transient_error(&error) {
        // The bounded probe loop ended. Hand the same attempt back to the
        // durable scheduler rather than pinning this child or falling back.
        if !cancelled()
            && agent_task_lifecycle::defer_cook_lab_admission_in_store(
                lifecycle,
                run_id,
                &runner.runner_id,
                homeboy_core::substrate_wait::admission_blocking_reason(&error),
            )?
        {
            return Ok(LabPreacceptance::Queued);
        }
        // Cancellation or a changed execution owner must not be overwritten
        // by a stale preacceptance result.
        return Err(error);
    }
    receipt.state = LabPreacceptanceState::Failed;
    receipt.error_code = Some(error.code.as_str().to_string());
    let record = lifecycle.read_record(run_id)?;
    if !matches!(decision.requested, Placement::Auto | Placement::LabOrLocal)
        || !decision.permits_local_fallback()
        || runner.source != RunnerSelectionSource::Policy
        || !dispatcher.allows_preacceptance_fallback()
        || !super::cook_recipe::has_unambiguous_zero_execution(&record)
        || cook_has_provider_execution_in_store(lifecycle, &options.identity.cook_id)?
    {
        lifecycle.record_lab_preacceptance(run_id, receipt)?;
        lifecycle.record_pre_execution_failure(
            run_id,
            &options.identity.initial_plan,
            dispatcher.pre_execution_failure_phase(),
            &error,
        )?;
        return Err(error);
    }
    receipt.fallback = Some(LabPreacceptanceFallback {
        effective: EffectiveExecutionPlacement::Local,
        reason: LabPreacceptanceFallbackReason::LabPreacceptanceFailed,
        provider_executions_consumed: record.provider_executions_consumed(),
    });
    // The recipe pins local before the lifecycle projection or workspace
    // lookup. Replay repairs the projection without contacting Lab.
    if recipe.defaulted_gate_runner {
        options.gates.gate_environment.lab_runner = None;
        recipe.gate_policy["gate_environment"]["lab_runner"] = Value::Null;
    }
    recipe.promotion_transport["attempt_dispatch"] = serde_json::json!({ "kind": "local" });
    recipe.preacceptance_fallback = Some(receipt.clone());
    recipe_store.persist_recipe(recipe)?;
    options.provider_transport.attempt_dispatcher = None;
    lifecycle.record_lab_preacceptance(run_id, receipt)?;
    record_local_outcome(lifecycle, run_id, &decision)?;
    Ok(LabPreacceptance::Proceed)
}

fn record_local_outcome(
    lifecycle: &AgentTaskLifecycleStore,
    run_id: &str,
    decision: &homeboy_lab_contract::ExecutionPlacementDecision,
) -> Result<()> {
    let outcome = decision
        .outcome(EffectiveExecutionPlacement::Local, None)
        .ok_or_else(|| {
            Error::internal_unexpected("persisted Cook policy does not allow local fallback")
        })?;
    agent_task_lifecycle::record_execution_placement_outcome_in_store(
        lifecycle, run_id, decision, outcome,
    )
}
