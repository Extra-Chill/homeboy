//! Resolve provider placement before a pending Cook workspace is ensured.

use super::cook::*;
use crate::agent_task_lifecycle::{
    LabPreacceptanceFallback, LabPreacceptanceFallbackReason, LabPreacceptanceReceipt,
    LabPreacceptanceState,
};
use homeboy_lab_contract::{EffectiveExecutionPlacement, Placement, RunnerSelectionSource};

pub(super) fn resolve_before_provisioning(
    recipe_store: &CookRecipeStore,
    lifecycle: &AgentTaskLifecycleStore,
    recipe: &mut super::AgentTaskCookRecipe,
    options: &mut CookRequest,
    observer: Option<&CookProgressObserver<'_>>,
    wait_budget: std::time::Duration,
) -> Result<ControlFlow<()>> {
    let run_id = &options.identity.initial_run_id;
    if let Some(fallback) = &recipe.preacceptance_fallback {
        if fallback.run_id != *run_id {
            return Ok(ControlFlow::Continue(()));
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
        return Ok(ControlFlow::Continue(()));
    }
    let Some(dispatcher) = &options.provider_transport.attempt_dispatcher else {
        return Ok(ControlFlow::Continue(()));
    };
    let Some(live_decision) = dispatcher.placement_decision() else {
        return Ok(ControlFlow::Continue(()));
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
        return Ok(ControlFlow::Continue(()));
    }
    let runner = decision.runner.as_ref().ok_or_else(|| {
        Error::internal_unexpected("Lab preacceptance requires a durable runner selection")
    })?;
    let cook_id = &options.identity.cook_id;
    let result = run_cook_startup_phase(
        lifecycle,
        observer,
        cook_id,
        run_id,
        "lab_preacceptance",
        || {
            Ok(prepare_through_admission(
                lifecycle,
                observer,
                cook_id,
                run_id,
                dispatcher.as_ref(),
                wait_budget,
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
        Ok(ControlFlow::Continue(())) => {
            lifecycle.record_lab_preacceptance(run_id, receipt)?;
            return Ok(ControlFlow::Continue(()));
        }
        Ok(ControlFlow::Break(())) => return Ok(ControlFlow::Break(())),
        Err(error) => error,
    };
    receipt.state = LabPreacceptanceState::Failed;
    receipt.error_code = Some(error.code.as_str().to_string());
    let record = lifecycle.read_record(run_id)?;
    if !matches!(decision.requested, Placement::Auto | Placement::LabOrLocal)
        || homeboy_core::admission_verdict::AdmissionVerdict::for_error(&error).is_wait()
        || !decision.permits_local_fallback()
        || runner.source != RunnerSelectionSource::Policy
        || !dispatcher.allows_preacceptance_fallback()
        || !super::cook_recipe::has_unambiguous_zero_execution(&record)
        || cook_has_provider_execution_in_store(lifecycle, &options.identity.cook_id)?
    {
        lifecycle.record_lab_preacceptance(run_id, receipt)?;
        if error.code == homeboy_core::ErrorCode::GitTransientTransport
            && error.retryable == Some(true)
        {
            // The Cook driver owns the durable retry before terminalizing.
            return Err(super::cook_pre_execution::with_pre_execution_phase(
                error,
                dispatcher.pre_execution_failure_phase(),
            ));
        }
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
    Ok(ControlFlow::Continue(()))
}

/// Prepare transport while the Cook still owns the queued attempt. Both
/// dispatcher paths use the same Lab admission wait and backoff.
///
/// A runner that is only out of capacity when `wait_budget` expires is busy,
/// not broken: the same zero-provider attempt returns to resource admission
/// (`Break`) without spending provider or recovery budget (#19828). Every
/// other refusal is returned to the caller to record.
pub(super) fn prepare_through_admission(
    lifecycle: &AgentTaskLifecycleStore,
    observer: Option<&CookProgressObserver<'_>>,
    cook_id: &str,
    run_id: &str,
    dispatcher: &dyn AgentTaskCookAttemptDispatcher,
    wait_budget: std::time::Duration,
) -> Result<ControlFlow<()>> {
    let started_at = chrono::Utc::now().to_rfc3339();
    let mut waited = false;
    let result = homeboy_core::substrate_wait::wait_through(
        "Cook Lab admission",
        wait_budget,
        || super::cook_spine::provider_lookup_cancelled(lifecycle, cook_id, run_id),
        |error, _| {
            waited = true;
            let _ = lifecycle.mutate_record(run_id, |record| {
                record.metadata["lab_admission_wait"] =
                    crate::agent_task_lifecycle::pending_admission_wait(
                        &started_at,
                        &error.message,
                    );
                true
            });
            let _ = report_cook_progress(
                lifecycle,
                observer,
                cook_id,
                run_id,
                "lab_preacceptance",
                1,
                Some(&error.message),
            );
        },
        || dispatcher.prepare_for_cook(),
    );
    if waited {
        let _ = lifecycle.mutate_record(run_id, |record| {
            record
                .metadata
                .as_object_mut()
                .is_some_and(|metadata| metadata.remove("lab_admission_wait").is_some())
        });
    }
    match result {
        Ok(()) => Ok(ControlFlow::Continue(())),
        Err(error)
            if homeboy_core::admission_verdict::AdmissionVerdict::for_error(&error).is_wait()
                && !super::cook_spine::provider_lookup_cancelled(lifecycle, cook_id, run_id)
                && agent_task_lifecycle::defer_cook_runtime_admission_in_store(
                    lifecycle, run_id, None,
                )? =>
        {
            Ok(ControlFlow::Break(()))
        }
        Err(error) => Err(error),
    }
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
