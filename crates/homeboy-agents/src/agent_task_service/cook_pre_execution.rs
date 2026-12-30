//! Cook attempt materialization, pre-execution failure classification, and
//! terminal-executor identity.
//!
//! Extracted from `cook.rs`: `materialize_initial_cook_attempt` (durable first
//! attempt submission), the pre-execution failure boundary
//! (`retryable_pre_execution_failure`/`with_pre_execution_phase`/
//! `pre_execution_failure_*`/`record_pre_execution_failure`) that keeps a
//! lifecycle-owned failure distinct from a provider result, and the
//! terminal-executor identity helpers (`terminal_executor_matches`/
//! `provider_rotation_attempts`/`terminal_executor_identity`) used to decide
//! follow-up rotation. These are attempt-setup and terminal-classification
//! helpers around the `run_cook` loop; grouping them out of the loop keeps the
//! spine focused. This is one of the clusters the recent cook-retry fixes grew.

use serde_json::Value;

use crate::agent_task::AgentTaskExecutor;
use crate::agent_task_lifecycle::{
    self, AgentTaskLifecycleStore, ProviderExecutionEntry, ProviderExecutionState,
};
use crate::agent_task_scheduler::AgentTaskPlan;
use homeboy_core::cook_status::CookDisposition;
use homeboy_core::{Error, Result};

use super::cook::{
    AgentTaskCookAttemptDispatcher, AgentTaskCookAttemptReport, AgentTaskCookReport, CookRequest,
};
use super::cook_promotion::{CookReportInput, CookStores};
use super::cook_recipe::CookRecipeStore;
use super::AgentTaskRunResult;

/// Durable preparation boundary for one Cook execution attempt.
///
/// Recipe and lifecycle authority travel together so callers cannot
/// materialize a recipe in one root while publishing its run in another.
pub(crate) struct CookExecutionPreparation<'a> {
    recipe_store: &'a CookRecipeStore,
    lifecycle_store: &'a AgentTaskLifecycleStore,
}

impl<'a> CookExecutionPreparation<'a> {
    pub(crate) fn new(
        recipe_store: &'a CookRecipeStore,
        lifecycle_store: &'a AgentTaskLifecycleStore,
    ) -> Self {
        Self {
            recipe_store,
            lifecycle_store,
        }
    }

    #[cfg(test)]
    pub(crate) fn materialize_with_admission(
        &self,
        cook_id: &str,
        run_id: &str,
        plan: &AgentTaskPlan,
        admit_runtime: impl FnOnce(&str) -> Result<Value>,
        reconcile_reserved_cancellation: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        self.materialize_with_runtime(
            cook_id,
            run_id,
            plan,
            None,
            admit_runtime,
            reconcile_reserved_cancellation,
        )
    }

    fn materialize_with_runtime(
        &self,
        cook_id: &str,
        run_id: &str,
        plan: &AgentTaskPlan,
        execution_runner_id: Option<String>,
        admit_runtime: impl FnOnce(&str) -> Result<Value>,
        reconcile_reserved_cancellation: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        materialize_cook_attempt_with_stores_and_runtime(
            self.recipe_store,
            self.lifecycle_store,
            cook_id,
            run_id,
            plan,
            execution_runner_id,
            admit_runtime,
            reconcile_reserved_cancellation,
        )
    }

    pub(crate) fn record_pre_execution_failure(
        &self,
        cook_id: &str,
        run_id: &str,
        phase: &str,
        error: &Error,
    ) -> Result<agent_task_lifecycle::AgentTaskRunRecord> {
        record_materialized_cook_pre_execution_failure(
            self.recipe_store,
            self.lifecycle_store,
            cook_id,
            run_id,
            phase,
            error,
        )
    }

    #[cfg(test)]
    pub(crate) fn recover_with_admission(
        &self,
        cook_or_attempt_id: &str,
        admit_runtime: impl FnOnce(&str) -> Result<Value>,
        reconcile_reserved_cancellation: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Option<agent_task_lifecycle::AgentTaskRunRecord>> {
        self.recover_with_runtime(
            cook_or_attempt_id,
            None,
            admit_runtime,
            reconcile_reserved_cancellation,
        )
    }

    pub(crate) fn recover_for_adoption_with_runtime(
        &self,
        cook_id: &str,
        run_id: &str,
        execution_runner_id: Option<String>,
        admit_runtime: impl FnOnce(&str) -> Result<Value>,
        reconcile_reserved_cancellation: impl FnOnce(&str) -> Result<()>,
    ) -> Result<agent_task_lifecycle::AgentTaskRunRecord> {
        let recipe = self.recipe_store.load_recipe(cook_id)?;
        self.recover_attempt_with_runtime(
            recipe,
            run_id.to_string(),
            execution_runner_id,
            admit_runtime,
            reconcile_reserved_cancellation,
        )?
        .ok_or_else(|| Error::internal_unexpected("Cook adoption recovery returned no record"))?;
        self.record_pre_execution_failure(
            cook_id,
            run_id,
            "transport_dispatcher_prepare",
            &Error::internal_unexpected(
                "recovered orphaned durable cook recipe before provider dispatch".to_string(),
            ),
        )
    }

    fn recover_with_runtime(
        &self,
        cook_or_attempt_id: &str,
        execution_runner_id: Option<String>,
        admit_runtime: impl FnOnce(&str) -> Result<Value>,
        reconcile_reserved_cancellation: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Option<agent_task_lifecycle::AgentTaskRunRecord>> {
        let recipe = match self.recipe_store.load_recipe(cook_or_attempt_id) {
            Ok(recipe) => recipe,
            Err(recipe_error) => match self
                .recipe_store
                .load_recipe_for_attempt(cook_or_attempt_id, None)?
            {
                Some(recipe) => recipe,
                None => return Err(recipe_error),
            },
        };
        let run_id = if recipe.cook_id == cook_or_attempt_id {
            recipe
                .attempts
                .last()
                .expect("validated recipe has an attempt")
                .run_id
                .clone()
        } else {
            cook_or_attempt_id.to_string()
        };
        self.recover_attempt_with_runtime(
            recipe,
            run_id,
            execution_runner_id,
            admit_runtime,
            reconcile_reserved_cancellation,
        )
    }

    fn recover_attempt_with_runtime(
        &self,
        recipe: super::AgentTaskCookRecipe,
        run_id: String,
        execution_runner_id: Option<String>,
        admit_runtime: impl FnOnce(&str) -> Result<Value>,
        reconcile_reserved_cancellation: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Option<agent_task_lifecycle::AgentTaskRunRecord>> {
        let attempt = recipe
            .attempts
            .iter()
            .find(|attempt| attempt.run_id == run_id)
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "cook_or_attempt_id",
                    "requested run is absent from its immutable Cook recipe",
                    Some(run_id.clone()),
                    None,
                )
            })?;

        self.materialize_with_runtime(
            &recipe.cook_id,
            &attempt.run_id,
            &attempt.plan,
            execution_runner_id,
            admit_runtime,
            reconcile_reserved_cancellation,
        )?;
        let record = self.lifecycle_store.read_record(&attempt.run_id)?;
        let controller_plan = self.lifecycle_store.read_controller_plan(&attempt.run_id)?;
        super::cook_recipe::validate_recipe_attempt_record_with_controller_plan(
            &recipe,
            &attempt.run_id,
            &record,
            &controller_plan,
        )?;
        Ok(Some(record))
    }
}

/// Persist the controller-owned initial attempt before transport preparation so
/// runner eligibility failures remain addressable through the cook alias.
#[cfg(test)]
pub(crate) fn materialize_initial_cook_attempt(options: &CookRequest) -> Result<()> {
    let recipe_store = CookRecipeStore::from_current_data_root()?;
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    materialize_initial_cook_attempt_with_stores(&recipe_store, &lifecycle_store, options)
}

/// Persist the controller-owned initial attempt through explicit recipe and
/// lifecycle stores so the run record and Cook index always land beside the
/// recipe's authority instead of the ambient environment.
#[cfg(test)]
pub(crate) fn materialize_initial_cook_attempt_with_stores(
    recipe_store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
) -> Result<()> {
    materialize_initial_cook_attempt_with_store_and_lifecycle(
        recipe_store,
        lifecycle_store,
        options,
        false,
    )
    .map(|_| ())
}

pub(crate) fn materialize_initial_cook_attempt_with_stores_outcome(
    recipe_store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
    recipe_created_by_invocation: bool,
) -> Result<bool> {
    materialize_initial_cook_attempt_with_store_and_lifecycle(
        recipe_store,
        lifecycle_store,
        options,
        recipe_created_by_invocation,
    )
}

fn materialize_initial_cook_attempt_with_store_and_lifecycle(
    recipe_store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    options: &CookRequest,
    recipe_created_by_invocation: bool,
) -> Result<bool> {
    CookExecutionPreparation::new(recipe_store, lifecycle_store).materialize_with_runtime(
        &options.identity.cook_id,
        &options.identity.initial_run_id,
        &options.identity.initial_plan,
        agent_task_lifecycle::execution_runner_id(),
        |_| Ok(homeboy_core::controller_runtime::current()),
        |cook_id| reconcile_reserved_cancellation_in_store(lifecycle_store, cook_id),
    )?;
    Ok(recipe_created_by_invocation)
}

/// Complete recipe, run-record, and index registration through explicit recipe
/// and lifecycle stores so the record and Cook index always land beside the
/// recipe's authority instead of the ambient environment.
pub(crate) fn materialize_cook_attempt_with_stores(
    recipe_store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
    plan: &AgentTaskPlan,
) -> Result<()> {
    materialize_cook_attempt_with_stores_and_runtime(
        recipe_store,
        lifecycle_store,
        cook_id,
        run_id,
        plan,
        agent_task_lifecycle::execution_runner_id(),
        |_| Ok(homeboy_core::controller_runtime::current()),
        |cook_id| reconcile_reserved_cancellation_in_store(lifecycle_store, cook_id),
    )
}

fn materialize_cook_attempt_with_stores_and_runtime(
    recipe_store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
    plan: &AgentTaskPlan,
    execution_runner_id: Option<String>,
    admit_runtime: impl FnOnce(&str) -> Result<Value>,
    reconcile_reserved_cancellation: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let record_exists = lifecycle_store.record_exists(run_id)?;
    let handoff_cook_id = if record_exists {
        None
    } else {
        // The detached handoff placeholder only owns first-attempt admission.
        // Once indexed, later attempts derive ownership from the Cook index.
        let handoff_cook_id =
            (!agent_task_lifecycle::cook_index_exists_in_store(lifecycle_store, cook_id)?)
                .then_some(cook_id);
        if let Some(cook_id) = handoff_cook_id {
            agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
                lifecycle_store,
                cook_id,
                run_id,
            )?;
        }
        #[cfg(feature = "test-support")]
        homeboy_core::test_support::wait_at_file_gate("HOMEBOY_TEST_COOK_ATTEMPT_COMMIT_GATE")?;
        handoff_cook_id
    };
    let recipe = recipe_store.load_recipe(cook_id)?;
    submit_and_index_recipe_attempt(
        lifecycle_store,
        &recipe,
        run_id,
        plan,
        RecipeAttemptSubmission::Materialization {
            record_exists,
            handoff_cook_id,
        },
        execution_runner_id,
        admit_runtime,
    )?;
    // If cancellation won while this first attempt was being submitted, index
    // it before cancelling so the durable child remains reachable by Cook ID.
    reconcile_reserved_cancellation(cook_id)?;
    Ok(())
}

pub(crate) fn reconcile_reserved_cancellation_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<()> {
    lifecycle_store
        .cancel_reserved_detached_cook_handoff_attempt_if_cancelled(cook_id)
        .map(|_| ())
}

enum RecipeAttemptSubmission<'a> {
    Materialization {
        record_exists: bool,
        handoff_cook_id: Option<&'a str>,
    },
    BoundFollowUp,
}

/// A bound follow-up submits the dispatch plan (not the recipe's logical plan)
/// before dispatch claims or provider work. Placement remains with dispatch.
pub(super) fn materialize_bound_cook_follow_up(
    lifecycle_store: &AgentTaskLifecycleStore,
    recipe: &super::AgentTaskCookRecipe,
    run_id: &str,
    plan: &AgentTaskPlan,
) -> Result<()> {
    submit_and_index_recipe_attempt(
        lifecycle_store,
        recipe,
        run_id,
        plan,
        RecipeAttemptSubmission::BoundFollowUp,
        agent_task_lifecycle::execution_runner_id(),
        |_| Ok(homeboy_core::controller_runtime::current()),
    )
}

/// Create the lifecycle record and index it using the recipe's admission,
/// regardless of which plan is being submitted for execution.
fn submit_and_index_recipe_attempt(
    lifecycle_store: &AgentTaskLifecycleStore,
    recipe: &super::AgentTaskCookRecipe,
    run_id: &str,
    plan: &AgentTaskPlan,
    submission: RecipeAttemptSubmission<'_>,
    execution_runner_id: Option<String>,
    admit_runtime: impl FnOnce(&str) -> Result<Value>,
) -> Result<()> {
    let attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "durable cook recipe does not declare the run id",
                Some(run_id.to_string()),
                None,
            )
        })?;
    let (publish_durable_identity, record_exists, handoff_cook_id) = match submission {
        RecipeAttemptSubmission::Materialization {
            record_exists,
            handoff_cook_id,
        } => (true, record_exists, handoff_cook_id),
        RecipeAttemptSubmission::BoundFollowUp => (false, false, None),
    };
    let mission_placement = publish_durable_identity
        .then(|| recipe_attempt_dispatch_placement(recipe))
        .flatten();
    let mut submit_result = Ok(());
    if !record_exists {
        // A transport replacement changes execution, not the semantic attempt
        // or the run it retries. Use the recipe's existing replacement edge.
        let replaced = attempt
            .lineage
            .as_ref()
            .filter(|edge| {
                publish_durable_identity && edge.kind == super::CookLineageKind::Replacement
            })
            .and_then(|edge| {
                recipe.attempts.iter().find(|source| {
                    source.run_id == edge.source_run_id && source.attempt == attempt.attempt
                })
            });
        let retry_lineage = replaced
            .map(|source| lifecycle_store.read_record(&source.run_id))
            .transpose()?
            .and_then(|record| {
                let mut lineage = record.retry_lineage()?.clone();
                lineage.retry_of.as_ref()?;
                lineage.retries.clear();
                Some(lineage)
            });
        let submit = || {
            agent_task_lifecycle::submit_cook_attempt_in_store(
                lifecycle_store,
                plan,
                run_id,
                handoff_cook_id,
                execution_runner_id,
                mission_placement.as_ref(),
                retry_lineage,
                recipe.admitted_repository_component(),
                publish_durable_identity,
                admit_runtime,
            )
            .map(|_| ())
        };
        submit_result = if publish_durable_identity {
            lifecycle_store
                .open_observation_initialized()?
                .phase_timer(run_id)
                .time("admit", submit)
        } else {
            submit()
        };
        // First-attempt materialization also indexes a durable admission
        // failure. Follow-up dispatch stops on submission error as before.
        if submit_result.is_err()
            && (!publish_durable_identity || !lifecycle_store.record_exists(run_id)?)
        {
            return submit_result;
        }
    }
    if publish_durable_identity {
        validate_materialized_attempt(lifecycle_store, recipe, run_id, attempt.attempt)?;
        if let Some(mission) = mission_placement {
            // An already submitted attempt inherits its mission's routed
            // decision instead of a controller-local default (#19181).
            lifecycle_store.adopt_execution_placement(
                run_id,
                &mission,
                agent_task_lifecycle::ExecutionPlacementSource::CookMission,
            )?;
        }
    }
    lifecycle_store.record_cook_attempt(&recipe.cook_id, attempt.attempt, run_id)?;
    submit_result
}

/// The recipe and run record are independent durable writes. Check identity
/// before repairing an existing attempt's alias/index projection.
fn validate_materialized_attempt(
    lifecycle_store: &AgentTaskLifecycleStore,
    recipe: &super::AgentTaskCookRecipe,
    run_id: &str,
    attempt: u32,
) -> Result<()> {
    let record = lifecycle_store.read_record(run_id)?;
    if let Some(cook_id) = record.cook_id() {
        if cook_id != recipe.cook_id {
            return Err(Error::validation_invalid_argument(
                "cook_id",
                "durable run record belongs to a different Cook",
                Some(run_id.to_string()),
                None,
            ));
        }
    }
    if let Some(recorded_attempt) = record.cook_attempt() {
        if recorded_attempt != attempt {
            return Err(Error::validation_invalid_argument(
                "cook_attempt",
                "durable run record belongs to a different Cook attempt",
                Some(run_id.to_string()),
                None,
            ));
        }
    }
    let controller_plan = lifecycle_store.read_controller_plan(run_id)?;
    super::cook_recipe::validate_recipe_attempt_record_with_controller_plan(
        recipe,
        run_id,
        &record,
        &controller_plan,
    )
}

pub(crate) fn recipe_attempt_dispatch_placement(
    recipe: &super::AgentTaskCookRecipe,
) -> Option<homeboy_lab_contract::ExecutionPlacementDecision> {
    let dispatch = &recipe.promotion_transport["attempt_dispatch"];
    if dispatch["kind"] != "lab" {
        return None;
    }
    serde_json::from_value::<homeboy_lab_contract::ExecutionPlacementDecision>(
        dispatch["execution_placement_decision"].clone(),
    )
    .ok()
    .filter(|decision| {
        decision.is_valid()
            && decision.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
    })
}

/// Record a failure for an already materialized Cook attempt using its exact
/// recipe and lifecycle roots.
///
/// `agent_task_lifecycle::reconcile_status` is not a pure rooted read,
/// so it is intentionally outside this exact-store seam.
fn record_materialized_cook_pre_execution_failure(
    recipe_store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
    phase: &str,
    error: &Error,
) -> Result<agent_task_lifecycle::AgentTaskRunRecord> {
    let recipe = recipe_store.load_recipe(cook_id)?;
    let attempt = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "durable cook recipe does not declare the run id",
                Some(run_id.to_string()),
                None,
            )
        })?;
    let record = lifecycle_store.read_record(run_id)?;
    let controller_plan = lifecycle_store.read_controller_plan(run_id)?;
    super::cook_recipe::validate_recipe_attempt_record_with_controller_plan(
        &recipe,
        run_id,
        &record,
        &controller_plan,
    )?;
    lifecycle_store.record_pre_execution_failure(run_id, &attempt.plan, phase, error)
}

/// Recover the latest immutable recipe attempt into its lifecycle record and
/// Cook index. This controller-only saga never prepares or dispatches a
/// provider; it only makes a recipe that survived an interrupted initial write
/// status-addressable again.
pub fn recover_recipe_attempt(
    cook_or_attempt_id: &str,
) -> Result<Option<agent_task_lifecycle::AgentTaskRunRecord>> {
    let recipe_store = CookRecipeStore::from_current_data_root()?;
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    recover_recipe_attempt_with_stores(&recipe_store, &lifecycle_store, cook_or_attempt_id)
}

/// Recover the latest immutable recipe attempt through explicit recipe and
/// lifecycle stores so the recovered record always lands beside the recipe's
/// authority instead of the ambient environment.
pub(crate) fn recover_recipe_attempt_with_stores(
    recipe_store: &CookRecipeStore,
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_or_attempt_id: &str,
) -> Result<Option<agent_task_lifecycle::AgentTaskRunRecord>> {
    CookExecutionPreparation::new(recipe_store, lifecycle_store).recover_with_runtime(
        cook_or_attempt_id,
        agent_task_lifecycle::execution_runner_id(),
        |_| Ok(homeboy_core::controller_runtime::current()),
        |cook_id| reconcile_reserved_cancellation_in_store(lifecycle_store, cook_id),
    )
}

/// Whether a terminal Cook failure may reserve a successor without replaying
/// provider work from the failed record.
pub(super) fn can_replace_pre_execution_attempt(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> bool {
    record.runner_phase().failure().is_object() && record.provider_executions_consumed() == 0
}

pub fn retryable_pre_execution_failure(record: &agent_task_lifecycle::AgentTaskRunRecord) -> bool {
    let failure = record.runner_phase().failure();
    !record.has_cook_agent_progress()
        && (failure["retryable"] == Value::Bool(true)
            || (can_replace_pre_execution_attempt(record)
                && homeboy_core::admission_verdict::AdmissionVerdict::for_refusal(
                    failure["error_code"].as_str().unwrap_or_default(),
                    &failure["details"],
                )
                .is_wait()))
}

#[derive(Debug)]
pub(crate) struct PreExecutionFailureDetails {
    pub(crate) retryable: bool,
    /// The recorded failure's error code, else the live error's: the class
    /// the transport-retry decision reads (#18454).
    pub(crate) error_code: String,
    pub(crate) phase: Option<String>,
    pub(crate) classification: Option<String>,
    /// The underlying cause's own message when `phase`/`classification` were
    /// derived from a run's outcome diagnostics rather than dispatch-boundary
    /// metadata (see `pre_provider_outcome_failure_cause`). For a
    /// `committed_harvest_*` reason code this already carries the exact git
    /// invocation, its exit status, and its stderr; the dispatch-boundary
    /// error alone (e.g. a Lab transport's bare exit code) never does.
    pub(crate) detail: Option<String>,
}

pub(crate) fn with_pre_execution_phase(mut error: Error, phase: &str) -> Error {
    if !error.details.is_object() {
        error.details = serde_json::json!({});
    }
    error.details["pre_execution_phase"] = Value::String(phase.to_string());
    error
}

pub(crate) fn pre_execution_failure_phase<'a>(
    error: &'a Error,
    dispatcher: Option<&dyn AgentTaskCookAttemptDispatcher>,
) -> &'a str {
    error
        .details
        .get("pre_execution_phase")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            dispatcher
                .map(|dispatcher| dispatcher.pre_execution_failure_phase())
                .unwrap_or("cook_pre_execution")
        })
}

pub(crate) fn pre_execution_failure_details(
    record: Option<&agent_task_lifecycle::AgentTaskRunRecord>,
    error: &Error,
) -> PreExecutionFailureDetails {
    let failure = record.and_then(|record| record.runner_phase().pre_execution_failure.as_ref());
    let retryable = failure
        .and_then(|failure| failure.get("retryable"))
        .and_then(Value::as_bool)
        .unwrap_or(error.retryable == Some(true));
    let error_code = failure
        .and_then(|failure| failure.get("error_code"))
        .and_then(Value::as_str)
        .unwrap_or(error.code.as_str())
        .to_string();
    let phase = failure
        .and_then(|failure| failure.get("phase"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let classification = error
        .details
        .get("failure_class")
        .and_then(Value::as_str)
        .or_else(|| {
            failure
                .and_then(|failure| failure.pointer("/details/failure_class"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            failure
                .and_then(|failure| failure.get("failure_classification"))
                .and_then(Value::as_str)
        })
        .map(str::to_string);
    if phase.is_some() && classification.is_some() {
        return PreExecutionFailureDetails {
            retryable,
            error_code,
            phase,
            classification,
            detail: None,
        };
    }
    // A dispatched attempt can fail before any provider ran without ever
    // passing through `record_pre_execution_failure` — a Lab-offloaded
    // attempt whose remote runner refused the run in `committed_harvest_preflight`
    // terminalizes through the scheduler's own outcome aggregate, not the
    // `pre_execution_failure` metadata field record_pre_execution_failure_locked
    // writes. That aggregate still carries a specific reason code,
    // classification, and (for a git-backed harvest failure) the exact
    // command and stderr; without this fallback the report would say
    // `unknown` next to a cause that is already durable (#14678).
    let derived = record.and_then(pre_provider_outcome_failure_cause);
    PreExecutionFailureDetails {
        retryable,
        error_code,
        phase: phase.or_else(|| derived.as_ref().map(|cause| cause.0.clone())),
        classification: classification.or_else(|| derived.as_ref().map(|cause| cause.1.clone())),
        detail: derived.and_then(|cause| cause.2),
    }
}

/// Derive a pre-provider `(phase, classification, detail_message)` triple
/// from a run's own outcome aggregate when its terminal failure never went
/// through [`record_pre_execution_failure`]. See the fallback in
/// [`pre_execution_failure_details`] for why this is needed. This mirrors the
/// same `pre_provider_diagnostic_cause` enrichment the local (non-Lab)
/// provider failure report already applies once its aggregate is durable.
fn pre_provider_outcome_failure_cause(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Option<(String, String, Option<String>)> {
    let provider_executions_consumed = record.provider_executions_consumed();
    let aggregate = agent_task_lifecycle::read_attempt_aggregate(&record.run_id).ok()?;
    let (phase, classification, diagnostic) = super::cook_promotion::pre_provider_diagnostic_cause(
        provider_executions_consumed,
        aggregate
            .outcomes
            .iter()
            .flat_map(|outcome| &outcome.diagnostics),
    )?;
    let detail = diagnostic
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some((phase, classification, detail))
}

/// Lab may not project execution counters before terminal continuation fails.
/// A successful outcome or a harvested commit is stronger evidence than a
/// missing counter: neither can be a failure before provider execution.
fn has_post_provider_result(aggregate: &crate::agent_task_scheduler::AgentTaskAggregate) -> bool {
    aggregate.outcomes.iter().any(|outcome| {
        outcome.status == crate::agent_task::AgentTaskOutcomeStatus::Succeeded
            || outcome
                .candidate
                .as_ref()
                .is_some_and(|candidate| candidate.candidate_sha != candidate.base_sha)
    })
}

pub(crate) fn cook_attempt_reached_agent(
    lifecycle: &AgentTaskLifecycleStore,
    run_id: &str,
) -> bool {
    lifecycle
        .read_record(run_id)
        .is_ok_and(|record| record.has_cook_agent_progress())
        || lifecycle
            .read_aggregate(run_id)
            .is_ok_and(|aggregate| has_post_provider_result(&aggregate))
}

/// Use the underlying problem rather than validation's field-name prefix.
pub(super) fn refusal_message(error: &Error) -> std::borrow::Cow<'_, str> {
    error.details["problem"]
        .as_str()
        .filter(|_| error.code == homeboy_core::ErrorCode::ValidationInvalidArgument)
        .map(std::borrow::Cow::Borrowed)
        .unwrap_or_else(|| error.attributed_message().into())
}

/// Operator prose is separate from the phase and classification in the report.
pub(super) fn cook_stop_reason(outcome: &str, cause: &str, next: &str) -> String {
    format!(
        "{outcome}: {}. {}.",
        cause.trim().trim_end_matches('.'),
        next.trim().trim_end_matches('.')
    )
}

pub(super) fn cook_failure_next_action(error: &Error, cook_id: &str) -> String {
    let mut actions: Vec<String> = error
        .hints
        .iter()
        .map(|hint| hint.message.clone())
        .collect();
    if error.code == homeboy_core::ErrorCode::CookAdmissionExhausted {
        actions.push(format!(
            "Once the runner or controller is ready, run `homeboy agent-task recover {cook_id}`"
        ));
    }
    if actions.is_empty() {
        return format!("Inspect the failure with `homeboy agent-task diagnose {cook_id}`");
    }
    actions
        .iter()
        .map(|action| action.trim().trim_end_matches('.'))
        .collect::<Vec<_>>()
        .join(". ")
}

pub(super) fn environment_repair(error: &Error) -> Option<&'static str> {
    use homeboy_core::ErrorCode;
    match error.code {
        ErrorCode::BrokerAuthDenied => {
            Some("repair runner credentials with `homeboy runner connect --help`")
        }
        ErrorCode::SshAuthFailed => {
            Some("repair SSH credentials and check the runner with `homeboy runner connect`")
        }
        _ if crate::agent_task_gate::gate_materialization_block(&error.details) => {
            Some("repair the runner workspace and check connectivity with `homeboy runner connect`")
        }
        _ => crate::agent_task_gate::environment_repair_command(&error.message),
    }
}

pub(crate) fn pre_execution_failure_report(
    stores: CookStores<'_>,
    cook_id: String,
    attempts: Vec<AgentTaskCookAttemptReport>,
    failure: PreExecutionFailureDetails,
    error: Error,
    invocation_latest_run_id: Option<&str>,
) -> AgentTaskRunResult<AgentTaskCookReport> {
    // The task's pull request merged or closed: nothing failed (#20363).
    if let (Some(resolution), Some(run_id)) = (
        super::cook_external_resolution::ExternalResolution::from_refusal(&error),
        invocation_latest_run_id,
    ) {
        if let Ok(report) = super::cook_external_resolution::supersede(
            stores,
            cook_id.clone(),
            run_id,
            attempts.clone(),
            &resolution,
        ) {
            return report;
        }
    }
    // Base repro still decides whether the Cook can proceed, even when the
    // overlapping provider attempt has already run.
    let post_provider = failure.phase.as_deref() != Some(super::cook_repro::REPRO_BASE_CHECK)
        && invocation_latest_run_id
            .is_some_and(|run_id| cook_attempt_reached_agent(stores.lifecycle, run_id));
    // A dispatch-boundary error (e.g. a Lab transport reporting only "exit
    // code 1") is a generic wrapper. When the run's own outcome diagnostics
    // already carry the specific cause — the git command, its exit status,
    // and its stderr, for a `committed_harvest_*` reason code — report that
    // instead of the wrapper alone.
    let admission_exhausted = error.code == homeboy_core::ErrorCode::CookAdmissionExhausted
        || super::cook_admission::lab_admission_wait_exhausted(&error.details);
    let stop_reason = {
        let cause = if admission_exhausted {
            // The exhausted budget is the stop; the attempt still owns the
            // underlying refusal and its structured evidence.
            std::borrow::Cow::Borrowed(error.message.as_str())
        } else {
            failure
                .detail
                .as_deref()
                .map_or_else(|| refusal_message(&error), std::borrow::Cow::Borrowed)
        };
        cook_stop_reason(
            if post_provider {
                "Cook stopped after the agent ran"
            } else {
                "Stopped before the agent started"
            },
            &cause,
            &cook_failure_next_action(&error, &cook_id),
        )
    };
    let repair = environment_repair(&error);
    let stop_reason = match repair {
        Some(repair) => cook_stop_reason(
            "Cook paused for an environment repair",
            &super::cook_gate_setup::redact_diagnostic_text(&refusal_message(&error)),
            &format!("Repair the environment ({repair}), then run `homeboy agent-task recover {cook_id}`"),
        ),
        None => stop_reason,
    };
    let mut report = stores.report(CookReportInput {
        status: if repair.is_some() {
            homeboy_core::cook_status::CookStatus::BlockedEnvironment
        } else if post_provider {
            homeboy_core::cook_status::CookStatus::Failed
        } else if error.code == homeboy_core::ErrorCode::DependencyHydrationFailed {
            homeboy_core::cook_status::CookStatus::DependencyHydrationFailed
        } else {
            homeboy_core::cook_status::CookStatus::PreExecutionFailure
        },
        disposition: CookDisposition::Terminal,
        attempts,
        finalization: None,
        stop_reason: Some(stop_reason),
        cook_id,
        exit_code: 1,
        invocation_latest_run_id,
    });
    report.value.terminal_phase = if post_provider {
        Some("controller".to_string())
    } else {
        failure.phase
    };
    report.value.terminal_failure_classification = if repair.is_some() {
        Some("environment".to_string())
    } else if admission_exhausted {
        Some(error.code.as_str().to_string())
    } else if post_provider {
        Some("controller_failure".to_string())
    } else {
        failure.classification
    };
    report
}

/// Queue the same Cook attempt before publishing any failure. A fresh step
/// key is required because the previous daemon submission is idempotent.
pub(super) fn defer_transient_transport_failure(
    stores: CookStores<'_>,
    cook_id: &str,
    run_id: &str,
    error: &mut Error,
) -> Result<Option<AgentTaskRunResult<AgentTaskCookReport>>> {
    use super::execution_step::{
        transport_exhausted_message, transport_retry_after_failure, TRANSPORT_ATTEMPT_LIMIT,
    };
    if error.code != homeboy_core::ErrorCode::GitTransientTransport
        || error.retryable != Some(true)
        || stores.recipe.data_root() != stores.lifecycle.data_root()
        || !stores.lifecycle.record_exists(run_id)?
    {
        return Ok(None);
    }
    let record = stores.lifecycle.read_record(run_id)?;
    if record.state().is_terminal() || !super::cook_recipe::has_unambiguous_zero_execution(&record)
    {
        return Ok(None);
    }
    let retry = transport_retry_after_failure(&record);
    if retry.attempts >= TRANSPORT_ATTEMPT_LIMIT {
        error.message = transport_exhausted_message(&error.message, retry.attempts);
        error.details["attempts"] = serde_json::json!(retry.attempts);
        error.details["failure_class"] = Value::String("transient".into());
        return Ok(None);
    }
    if !agent_task_lifecycle::requeue_cook_runtime_admission(
        stores.lifecycle,
        run_id,
        None,
        Some(retry),
    )? {
        return Ok(None);
    }
    Ok(Some(queued_for_transport_retry(stores, cook_id, run_id)))
}

pub(super) fn queued_for_transport_retry(
    stores: CookStores<'_>,
    cook_id: &str,
    run_id: &str,
) -> AgentTaskRunResult<AgentTaskCookReport> {
    stores.report(CookReportInput {
        cook_id: cook_id.to_string(),
        status: homeboy_core::cook_status::CookStatus::Queued,
        disposition: CookDisposition::InFlight,
        attempts: Vec::new(),
        finalization: None,
        stop_reason: Some("queued to retry transient Git transport failure".into()),
        exit_code: 75,
        invocation_latest_run_id: Some(run_id),
    })
}

/// Pre-execution failures happen before a provider can receive work. Persist a
/// normal terminal run so the Cook alias can expose its complete retry history.
pub(crate) fn record_pre_execution_failure(
    stores: CookStores<'_>,
    cook_id: &str,
    plan: &AgentTaskPlan,
    run_id: &str,
    error: &Error,
    phase: &str,
) -> Result<()> {
    if !stores.lifecycle.record_exists(run_id)? {
        materialize_cook_attempt_with_stores(
            stores.recipe,
            stores.lifecycle,
            cook_id,
            run_id,
            plan,
        )?;
    }
    stores
        .lifecycle
        .record_pre_execution_failure(run_id, plan, phase, error)?;
    Ok(())
}

pub(crate) fn terminal_executor_matches(
    aggregate: &crate::agent_task_scheduler::AgentTaskAggregate,
    plan: &AgentTaskPlan,
    durable_provider_executions: &[ProviderExecutionEntry],
    follow_up: &AgentTaskExecutor,
) -> Option<bool> {
    let outcome = aggregate.selected_outcome().or_else(|| {
        (aggregate.outcomes.len() == 1)
            .then(|| aggregate.outcomes.first())
            .flatten()
    })?;
    let terminal = terminal_executor_identity(outcome, plan, durable_provider_executions)?;
    Some(
        terminal.backend == follow_up.backend
            && terminal.selector == follow_up.selector
            && terminal.model.as_deref() == follow_up.model(),
    )
}

pub(crate) fn provider_rotation_attempts(
    outcome: &crate::agent_task::AgentTaskOutcome,
) -> Option<Vec<crate::agent_task_scheduler::AgentTaskProviderRotationAttempt>> {
    serde_json::from_value(
        outcome
            .metadata
            .pointer("/provider_rotation/attempts")?
            .clone(),
    )
    .ok()
}

pub(crate) struct TerminalExecutorIdentity {
    pub(crate) backend: String,
    pub(crate) selector: Option<String>,
    pub(crate) model: Option<String>,
}

pub(crate) fn terminal_executor_identity(
    outcome: &crate::agent_task::AgentTaskOutcome,
    plan: &AgentTaskPlan,
    durable_provider_executions: &[ProviderExecutionEntry],
) -> Option<TerminalExecutorIdentity> {
    // Rotation evidence is the only persisted source with all three executor
    // fields after a provider swap. A durable execution ledger, when present,
    // must corroborate its backend/model rather than silently selecting the
    // initial plan executor.
    if outcome
        .metadata
        .pointer("/provider_rotation/attempts")
        .is_some()
    {
        let attempt = provider_rotation_attempts(outcome)?.last()?.clone();
        let terminal = TerminalExecutorIdentity {
            backend: attempt.backend,
            selector: attempt.selector,
            model: attempt
                .candidate_producing_model
                .or(attempt.attempted_model)
                .or(attempt.model),
        };
        if !durable_provider_executions.is_empty() {
            let durable = terminal_provider_execution(outcome, durable_provider_executions)?;
            return (durable.backend == terminal.backend && durable.model == terminal.model)
                .then_some(terminal);
        }
        return Some(terminal);
    }

    // Preserve the normalized outcome identity used before durable execution
    // evidence was introduced. When both sources exist they must agree.
    if let Some(executor) = outcome.metadata.get("executor") {
        let terminal = TerminalExecutorIdentity {
            backend: executor.get("backend")?.as_str()?.to_string(),
            selector: executor
                .get("selector")
                .and_then(Value::as_str)
                .map(str::to_string),
            model: executor
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        if !durable_provider_executions.is_empty() {
            let durable = terminal_provider_execution(outcome, durable_provider_executions)?;
            return (durable.backend == terminal.backend && durable.model == terminal.model)
                .then_some(terminal);
        }
        return Some(terminal);
    }

    // Without rotation, the source task is authoritative for the selector only
    // if the durable terminal execution proves it remained the executor.
    let task = plan
        .tasks
        .iter()
        .find(|task| task.task_id == outcome.task_id)?;
    let durable = terminal_provider_execution(outcome, durable_provider_executions)?;
    (durable.backend == task.executor.backend && durable.model.as_deref() == task.executor.model())
        .then_some(TerminalExecutorIdentity {
            backend: task.executor.backend.clone(),
            selector: task.executor.selector.clone(),
            model: task.executor.model().map(str::to_string),
        })
}

fn terminal_provider_execution<'a>(
    outcome: &crate::agent_task::AgentTaskOutcome,
    durable_provider_executions: &'a [ProviderExecutionEntry],
) -> Option<&'a ProviderExecutionEntry> {
    // The ledger holds one entry per task and attempt, so the latest attempt
    // that ran to an end names one executor.
    durable_provider_executions
        .iter()
        .filter(|entry| {
            entry.task_id == outcome.task_id
                && !matches!(
                    entry.state,
                    ProviderExecutionState::Running | ProviderExecutionState::AdmissionRefused
                )
        })
        .max_by_key(|entry| entry.attempt)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};

    use super::*;
    use crate::agent_task::{
        AgentTaskExecutor, AgentTaskLimits, AgentTaskPolicy, AgentTaskRequest, AgentTaskWorkspace,
        AGENT_TASK_REQUEST_SCHEMA,
    };
    use crate::agent_task_lifecycle::AgentTaskLifecycleStore;
    use crate::agent_task_service::cook::{
        CookFinalization, CookIdentity, CookProviderTransport, CookRetryPolicy, CookWorkspace,
    };
    use crate::agent_task_service::cook_recipe::{
        AgentTaskCookRecipe, AgentTaskCookRecipeAttempt, COOK_RECIPE_SCHEMA,
    };

    #[test]
    fn initial_cook_materialization_publishes_pre_provider_heartbeat_with_run() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let lifecycle_store =
                AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
            let recipe_store = CookRecipeStore::from_current_data_root().expect("recipe store");
            let cook_id = "atomic-cook-progress";
            let run_id = "atomic-cook-progress-attempt-1";
            let plan = plan("atomic-cook-progress-plan", "materialize Cook");
            recipe_store
                .persist_recipe(&recipe(cook_id, run_id, plan.clone()))
                .expect("persist Cook recipe");

            materialize_initial_cook_attempt_with_stores(
                &recipe_store,
                &lifecycle_store,
                &options_for(cook_id, run_id, plan),
            )
            .expect("materialize initial attempt");

            let record = lifecycle_store.read_record(run_id).expect("read attempt");
            assert_eq!(record.cook_progress_phase(), Some("durable_identity"));
            assert!(record.has_fresh_controller_pre_provider_heartbeat());
        });
    }

    #[test]
    fn successful_lab_provider_with_failed_continuation_is_post_provider() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
            let recipe =
                super::super::cook_recipe::CookRecipeStore::for_lifecycle_store(&lifecycle);
            let run_id = "lab-success-failed-continuation";
            let plan = plan(run_id, "provider-success");
            lifecycle
                .submit_plan_for_control_plane(&plan, run_id, None)
                .unwrap();
            let aggregate = crate::agent_task_scheduler::AgentTaskAggregate {
                schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
                plan_id: plan.plan_id.clone(),
                totals: crate::agent_task_scheduler::AgentTaskAggregateTotals::default(),
                outcomes: vec![crate::agent_task::AgentTaskOutcome {
                    task_id: plan.tasks[0].task_id.clone(),
                    status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
                    candidate: Some(crate::agent_task::AgentTaskCandidate {
                        excluded_dependency_paths: 0,
                        base_sha: "base".into(),
                        candidate_sha: "commit".into(),
                        tree_sha: "tree".into(),
                    }),
                    diagnostics: vec![crate::agent_task::AgentTaskDiagnostic {
                        class: "provider".into(),
                        message: "Pi finished after 21 turn(s) and 47 tool call(s).".into(),
                        data: serde_json::json!({}),
                    }],
                    ..Default::default()
                }],
                events: Vec::new(),
                artifact_lineage: Vec::new(),
                child_runs: Vec::new(),
                artifact_bindings: Vec::new(),
                queue: crate::agent_task_scheduler::AgentTaskQueueStatus::default(),
            };
            lifecycle.write_aggregate(run_id, &aggregate).unwrap();
            assert!(super::super::cook_promotion::pre_provider_diagnostic_cause(
                0,
                aggregate
                    .outcomes
                    .iter()
                    .flat_map(|outcome| &outcome.diagnostics)
            )
            .is_none());
            let report = pre_execution_failure_report(
                CookStores {
                    recipe: &recipe,
                    lifecycle: &lifecycle,
                },
                run_id.into(),
                Vec::new(),
                PreExecutionFailureDetails {
                    retryable: false,
                    error_code: "internal.unexpected".into(),
                    phase: Some("pre_provider".into()),
                    classification: Some("provider".into()),
                    detail: None,
                },
                Error::internal_unexpected("terminal Cook continuation exited with status 1"),
                Some(run_id),
            );
            assert_eq!(report.value.status.as_str(), "failed");
            assert_eq!(report.value.terminal_phase.as_deref(), Some("controller"));
            assert_eq!(
                report.value.terminal_failure_classification.as_deref(),
                Some("controller_failure")
            );
        });
    }

    #[test]
    fn post_agent_failure_without_provider_outcome_reports_blocker_and_next_action() {
        homeboy_core::test_support::with_isolated_home(|_| {
            use homeboy_lifecycle_contract::RunExecutionState;

            let lifecycle = AgentTaskLifecycleStore::from_environment().unwrap();
            let recipes = CookRecipeStore::for_lifecycle_store(&lifecycle);
            let cook_id = "cook-missing-provider-outcome";
            let run_id = "attempt-missing-provider-outcome";
            let plan = plan(run_id, "provider-started");
            recipes
                .persist_initial_recipe(&options_for(cook_id, run_id, plan.clone()))
                .unwrap();
            materialize_cook_attempt_with_stores(&recipes, &lifecycle, cook_id, run_id, &plan)
                .unwrap();
            lifecycle
                .mutate_record(run_id, |record| {
                    record.set_state_for_test(RunExecutionState::Failed);
                    true
                })
                .unwrap();
            lifecycle
                .rewrite_record_for_test(run_id, |record| {
                    record.set_provider_execution_for_test(ProviderExecutionState::Failed)
                })
                .unwrap();
            let blocker =
                "install runner exec signal handler: Ctrl-C signal handler already registered";
            let error = Error::internal_unexpected(blocker);
            let record = lifecycle
                .record_pre_execution_failure(run_id, &plan, "transport_dispatch", &error)
                .unwrap();
            assert!(record.runner_phase().pre_execution_failure.is_none());
            assert_eq!(
                record
                    .runner_phase()
                    .transport_follow_up_failure
                    .as_ref()
                    .unwrap()["message"],
                blocker
            );
            assert_eq!(record.provider_executions_consumed(), 1);

            let report = pre_execution_failure_report(
                CookStores {
                    recipe: &recipes,
                    lifecycle: &lifecycle,
                },
                cook_id.into(),
                Vec::new(),
                pre_execution_failure_details(Some(&record), &error),
                error,
                Some(run_id),
            );
            assert_eq!(report.value.status.as_str(), "failed");
            assert_eq!(report.value.terminal_phase.as_deref(), Some("controller"));
            let (recovery, exit) = super::super::recover_cook(
                run_id,
                super::super::CookRecoveryRequest::default(),
                &crate::recovery_action::ControlPlaneRecoveryPerformer,
            )
            .unwrap();
            assert_eq!(exit, 1, "{recovery:?}");
            assert_eq!(recovery.status, "failed");
            assert!(matches!(
                recovery.step,
                super::super::CookRecoveryStep::None { .. }
            ));
            let failure = recovery.failure.unwrap();
            assert!(failure["message"].as_str().unwrap().contains(blocker));
            assert_eq!(
                failure["next_command"],
                format!("homeboy agent-task diagnose {run_id}")
            );
        });
    }

    /// #14678: a Lab-dispatched attempt whose remote runner fails
    /// `committed_harvest_preflight` before any provider runs terminalizes
    /// through the scheduler's own outcome aggregate — never through
    /// `record_pre_execution_failure` — so `pre_execution_failure` metadata is
    /// absent. The dispatch boundary itself only ever observes a generic Lab
    /// transport error ("failed with exit code 1"). Without deriving from the
    /// aggregate's own diagnostic, the report would say `unknown` next to a
    /// specific, already-durable reason code and never surface the git
    /// command or its stderr.
    #[test]
    fn pre_execution_failure_details_derives_committed_harvest_cause_from_outcome_aggregate() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let lifecycle_store =
                AgentTaskLifecycleStore::from_environment().expect("lifecycle store");
            let run_id = "lab-dispatch-committed-harvest-failure";
            let plan = plan("lab-dispatch-committed-harvest-plan", "harvest");
            lifecycle_store
                .submit_plan_for_control_plane(&plan, run_id, None)
                .expect("submit plan");

            let diagnostic = crate::agent_task::AgentTaskDiagnostic {
                class: "agent_task.committed_harvest_git_failed".to_string(),
                message: "committed-change harvest failed while running git status --porcelain: fatal: not a git repository".to_string(),
                data: serde_json::json!({
                    "command": "git status --porcelain",
                    "cwd": "/work/lab-dispatch-committed-harvest-failure",
                    "stderr": "fatal: not a git repository",
                }),
            };
            let outcome = crate::agent_task::AgentTaskOutcome {
                task_id: plan.tasks[0].task_id.clone(),
                status: crate::agent_task::AgentTaskOutcomeStatus::Failed,
                failure_classification: Some(
                    crate::agent_task::AgentTaskFailureClassification::ExecutionFailed,
                ),
                diagnostics: vec![diagnostic],
                ..Default::default()
            };
            let aggregate = crate::agent_task_scheduler::AgentTaskAggregate {
                plan_id: plan.plan_id.clone(),
                totals: crate::agent_task_scheduler::AgentTaskAggregateTotals {
                    failed: 1,
                    ..Default::default()
                },
                outcomes: vec![outcome],
                events: Vec::new(),
                artifact_lineage: Vec::new(),
                child_runs: Vec::new(),
                artifact_bindings: Vec::new(),
                queue: crate::agent_task_scheduler::AgentTaskQueueStatus::default(),
                schema: crate::agent_task::AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            };
            lifecycle_store
                .write_aggregate(run_id, &aggregate)
                .expect("write scheduler aggregate");
            let record = lifecycle_store
                .mutate_record(run_id, |record| {
                    record
                        .set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
                    true
                })
                .expect("mutate record")
                .expect("record mutated");

            // The dispatch boundary saw only the generic Lab transport error.
            let wrapping_error = Error::validation_invalid_argument(
                "agent-task cook attempt",
                format!("Lab provider attempt {run_id} failed with exit code 1"),
                Some(run_id.to_string()),
                None,
            );

            let failure = pre_execution_failure_details(Some(&record), &wrapping_error);

            assert_eq!(
                failure.phase.as_deref(),
                Some("committed_harvest_preflight")
            );
            assert_eq!(
                failure.classification.as_deref(),
                Some("agent_task.committed_harvest_git_failed")
            );
            let detail = failure.detail.as_deref().expect("derived detail message");
            assert!(detail.contains("git status --porcelain"));
            assert!(detail.contains("fatal: not a git repository"));
        });
    }

    fn recipe(cook_id: &str, run_id: &str, plan: AgentTaskPlan) -> AgentTaskCookRecipe {
        AgentTaskCookRecipe {
            schema: COOK_RECIPE_SCHEMA.to_string(),
            cook_id: cook_id.to_string(),
            attempts: vec![AgentTaskCookRecipeAttempt {
                lineage: None,
                attempt: 1,
                run_id: run_id.to_string(),
                plan: plan.clone(),
            }],
            promotion_transport: serde_json::json!({}),
            gate_policy: serde_json::json!({}),
            retry_budget: serde_json::json!({}),
            finalization: serde_json::json!({}),
            source_refs: vec![format!("{cook_id}-source")],
            runtime_generation: "test".to_string(),
            sensitive_mappings: Vec::new(),
            harvest_context: Default::default(),
            defaulted_gate_runner: false,
            preacceptance_fallback: None,
        }
    }

    fn plan(plan_id: &str, marker: &str) -> AgentTaskPlan {
        AgentTaskPlan::new(
            plan_id,
            vec![AgentTaskRequest {
                schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
                task_id: "task".to_string(),
                group_key: None,
                parent_plan_id: None,
                executor: AgentTaskExecutor {
                    backend: "test".to_string(),
                    selector: None,
                    runtime_selection: None,
                    required_capabilities: Vec::new(),
                    secret_env: Vec::new(),
                    model: None,
                    config: Value::Null,
                },
                instructions: marker.to_string(),
                inputs: Value::Null,
                source_refs: Vec::new(),
                workspace: AgentTaskWorkspace::default(),
                component_contracts: Vec::new(),
                policy: AgentTaskPolicy::default(),
                limits: AgentTaskLimits::default(),
                expected_artifacts: Vec::new(),
                artifact_declarations: Vec::new(),
                output_declarations: Vec::new(),
                runtime_tools: Vec::new(),
                metadata: Value::Null,
                provider_readiness_routing: None,
                cook_baseline: None,
            }],
        )
    }

    #[test]
    fn cook_component_is_recorded_on_mission_and_attempt_and_filters_hotspots() {
        use crate::agent_task_service::RetryPreparation;
        use homeboy_core::performance_hotspots::{phase_hotspots, PhaseHotspotQuery};
        use homeboy_engine_primitives::phase_timing::{PhaseSpan, PhaseStatus, PhaseTimingReport};

        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let recipes = CookRecipeStore::new(context.path_roots());
        let cook_id = "component-cook";
        let first_id = "component-cook-attempt-1-initial";
        let second_id = "component-cook-attempt-2-followup";
        let retry_id = "retry-00000000-0000-4000-8000-000000000001";
        agent_task_lifecycle::record_unmaterialized_cook_admission_in_store(
            &store,
            cook_id,
            serde_json::json!({"source": {
                "repository": "owning-repository",
                "repository_identity": {"component_id": "x", "component_registered": true}
            }}),
            "queued",
            "test",
        )
        .unwrap();
        let mut initial = plan("component-plan", "component attribution");
        initial.metadata["cook_repository_identity"] = serde_json::json!({
            "component_id": "x", "component_registered": true
        });
        let followup = plan("followup-plan", "no admission identity on derived plan");
        let mut recipe = recipe(cook_id, first_id, initial.clone());
        recipe.attempts.push(AgentTaskCookRecipeAttempt {
            attempt: 2,
            run_id: second_id.to_string(),
            plan: followup.clone(),
            lineage: None,
        });
        recipes.persist_recipe(&recipe).unwrap();
        for (id, attempt_plan) in [(first_id, &initial), (second_id, &followup)] {
            CookExecutionPreparation::new(&recipes, &store)
                .materialize_with_admission(
                    cook_id,
                    id,
                    attempt_plan,
                    |_| Ok(serde_json::json!({})),
                    |_| Ok(()),
                )
                .unwrap();
        }
        agent_task_lifecycle::retry_with_force_and_metadata_and_preflight_in_store(
            &store,
            second_id,
            Some(retry_id),
            true,
            agent_task_lifecycle::RetryReservation {
                cook_placement: None,
                preparation: RetryPreparation {
                    cook_id: cook_id.to_string(),
                    source_run_id: second_id.to_string(),
                    attempt: 3,
                    replaces_source_attempt: false,
                    source_recipe_revision: homeboy_engine_primitives::content_hash::sha256_hex(
                        &serde_json::to_vec(&recipe.attempts[1]).unwrap(),
                    ),
                    plan: followup,
                },
            },
            &|_| Ok(()),
        )
        .unwrap();

        let observation = store.open_observation_initialized().unwrap();
        for (id, mission, phase, second, duration_ms) in [
            (cook_id, None, "cook", 0, 4_000.0),
            (first_id, Some(cook_id), "provider.model", 1, 1_000.0),
            (second_id, Some(cook_id), "provider.model", 2, 1_000.0),
            (retry_id, Some(cook_id), "provider.model", 3, 1_000.0),
        ] {
            // Hotspots clips child coverage to the run's lifetime.
            store
                .rewrite_record_for_test(id, |record| {
                    record.submitted_at = "2026-01-01T00:00:00Z".to_string();
                    true
                })
                .unwrap();
            let run = observation.get_run(id).unwrap().unwrap();
            assert_eq!(run.component_id.as_deref(), Some("x"), "{id}");
            assert_eq!(
                observation.get_run_mission(id).unwrap().as_deref(),
                mission,
                "{id}"
            );
            if let Some(cook_id) = mission {
                let attempt = store.read_record(id).unwrap();
                assert_eq!(
                    attempt.repository_component().unwrap().admitted_id(),
                    Some("x")
                );
                assert_eq!(run.metadata_json["parent_run_id"], cook_id);
            }
            observation
                .record_phase_spans(
                    id,
                    "component-test",
                    &PhaseTimingReport {
                        spans: vec![PhaseSpan {
                            id: phase.to_string(),
                            attempt_id: None,
                            status: PhaseStatus::Ok,
                            duration_ms: Some(duration_ms),
                            started_at: format!("2026-01-01T00:00:0{second}Z"),
                            homeboy_version: String::new(),
                            usage: None,
                            blocking_reason: None,
                            child_run_id: None,
                            attributes: Default::default(),
                        }],
                    },
                )
                .unwrap();
        }
        let query = |component: &str| PhaseHotspotQuery {
            kind: Some("agent-task".into()),
            component: Some(component.into()),
            last: 10,
            ..Default::default()
        };
        let included = phase_hotspots(&observation, &query("x")).unwrap();
        assert_eq!(included.run_ids.len(), 4);
        assert_eq!(included.runs_with_spans, 4);
        let cook = included
            .phases
            .iter()
            .find(|phase| phase.phase == "cook")
            .unwrap();
        assert_eq!(cook.self_ms_total, 1_000.0);
        let excluded = phase_hotspots(&observation, &query("y")).unwrap();
        assert!(excluded.run_ids.is_empty());
        assert!(excluded.phases.is_empty());
        assert!(excluded.reliability.versions.is_empty());
    }

    fn options_for(cook_id: &str, run_id: &str, initial_plan: AgentTaskPlan) -> CookRequest {
        CookRequest {
            identity: CookIdentity {
                cook_id: cook_id.to_string(),
                initial_run_id: run_id.to_string(),
                initial_plan,
            },
            workspace: CookWorkspace {
                to_worktree: format!("fixture@{cook_id}"),
                source_worktree_path: None,
                task_base_sha: None,
                source_refs: Vec::new(),
            },
            provider_transport: CookProviderTransport {
                provider_invocation: None,
                attempt_dispatcher: None,
            },
            retry_policy: CookRetryPolicy { max_attempts: 1 },
            finalization: CookFinalization {
                publish_mode: Default::default(),
                publish_incomplete_draft: false,
                no_finalize: true,
                draft_pr: false,
                base: "main".to_string(),
                head: None,
                title: "Paired-store materialization".to_string(),
                commit_message: "test".to_string(),
                protected_branches: Vec::new(),
            },
            gates: crate::agent_task_gate::VerifyGateOptions::default(),
            harvest_context: Default::default(),
        }
    }

    #[test]
    fn explicit_preparations_recover_identical_recipe_ids_in_parallel() {
        let left_context = homeboy_core::test_support::HermeticTestContext::new();
        let right_context = homeboy_core::test_support::HermeticTestContext::new();
        let left_recipe_store = CookRecipeStore::new(left_context.path_roots());
        let right_recipe_store = CookRecipeStore::new(right_context.path_roots());
        let left_lifecycle_store = AgentTaskLifecycleStore::new(left_context.path_roots());
        let right_lifecycle_store = AgentTaskLifecycleStore::new(right_context.path_roots());
        let cook_id = "same-recovery-cook";
        let run_id = "same-recovery-cook-attempt-1-0c0ffee5";
        let barrier = Arc::new(Barrier::new(2));
        let mut left_plan = plan("left-recovery-plan", "left");
        left_plan.metadata = serde_json::json!({ "store": "left" });
        let mut right_plan = plan("right-recovery-plan", "right");
        right_plan.metadata = serde_json::json!({ "store": "right" });
        left_recipe_store
            .persist_recipe(&recipe(cook_id, run_id, left_plan))
            .expect("persist left recipe");
        right_recipe_store
            .persist_recipe(&recipe(cook_id, run_id, right_plan))
            .expect("persist right recipe");

        let (left_record, right_record) = std::thread::scope(|scope| {
            let left_barrier = Arc::clone(&barrier);
            let left_recipe_store = left_recipe_store.clone();
            let left_lifecycle_store = left_lifecycle_store.clone();
            let left = scope.spawn(move || {
                CookExecutionPreparation::new(&left_recipe_store, &left_lifecycle_store)
                    .recover_with_admission(
                        cook_id,
                        |_| {
                            left_barrier.wait();
                            Ok(serde_json::json!({ "store": "left" }))
                        },
                        |received_cook_id| {
                            assert_eq!(
                                left_lifecycle_store
                                    .read_cook_index(received_cook_id)
                                    .expect("left recovered index")
                                    .latest_run_id,
                                run_id
                            );
                            Ok(())
                        },
                    )
                    .expect("recover left")
                    .expect("left record")
            });
            let right_barrier = Arc::clone(&barrier);
            let right_recipe_store = right_recipe_store.clone();
            let right_lifecycle_store = right_lifecycle_store.clone();
            let right = scope.spawn(move || {
                CookExecutionPreparation::new(&right_recipe_store, &right_lifecycle_store)
                    .recover_with_admission(
                        run_id,
                        |_| {
                            right_barrier.wait();
                            Ok(serde_json::json!({ "store": "right" }))
                        },
                        |received_cook_id| {
                            assert_eq!(
                                right_lifecycle_store
                                    .read_cook_index(received_cook_id)
                                    .expect("right recovered index")
                                    .latest_run_id,
                                run_id
                            );
                            Ok(())
                        },
                    )
                    .expect("recover right")
                    .expect("right record")
            });
            (
                left.join().expect("left thread"),
                right.join().expect("right thread"),
            )
        });

        assert_eq!(left_record.run_id, run_id);
        assert_eq!(right_record.run_id, run_id);
        assert_eq!(
            left_record.metadata()["controller_runtime"]["store"],
            "left"
        );
        assert_eq!(
            right_record.metadata()["controller_runtime"]["store"],
            "right"
        );
        assert_eq!(
            left_lifecycle_store
                .read_controller_plan(run_id)
                .expect("left recovered plan")
                .plan_id,
            "left-recovery-plan"
        );
        assert_eq!(
            right_lifecycle_store
                .read_controller_plan(run_id)
                .expect("right recovered plan")
                .plan_id,
            "right-recovery-plan"
        );
    }

    #[test]
    fn reserved_cancellation_reconciliation_cancels_the_child_with_a_reason() {
        let left_context = homeboy_core::test_support::HermeticTestContext::new();
        let left_store = AgentTaskLifecycleStore::new(left_context.path_roots());
        let cook_id = "same-reserved-cancellation-cook";
        let run_id = "same-reserved-cancellation-run";

        {
            let (store, root) = (&left_store, "left");
            store
                .submit_plan_with_runtime_admission(
                    &AgentTaskPlan::new(format!("{root}-parent"), Vec::new()),
                    cook_id,
                    |_| Ok(serde_json::json!({ "root": root })),
                )
                .unwrap();
            store
                .rewrite_record_for_test(cook_id, |record| {
                    record.detached_handoff_for_test().admission =
                        agent_task_lifecycle::DetachedAdmission::PreSupervisor;
                })
                .unwrap();
            agent_task_lifecycle::reserve_detached_cook_handoff_materialization_in_store(
                store, cook_id, run_id,
            )
            .unwrap();
            store
                .mutate_record(cook_id, |record| {
                    record.set_state_for_test(
                        homeboy_lifecycle_contract::RunExecutionState::Cancelled,
                    );
                    true
                })
                .unwrap();
            store
                .submit_plan_with_runtime_admission(
                    &plan(&format!("{root}-child"), root),
                    run_id,
                    |_| Ok(serde_json::json!({ "root": root })),
                )
                .unwrap();
            store.record_cook_attempt(cook_id, 1, run_id).unwrap();
        }

        reconcile_reserved_cancellation_in_store(&left_store, cook_id).unwrap();

        let left = left_store.read_record(run_id).unwrap();
        assert_eq!(
            left.state(),
            homeboy_lifecycle_contract::RunExecutionState::Cancelled
        );
        assert_eq!(
            left.cancellation_reason(),
            Some("detached Cook handoff cancelled")
        );
    }

    #[test]
    fn explicit_stores_materialize_identical_cook_attempts_in_parallel() {
        let left_context = homeboy_core::test_support::HermeticTestContext::new();
        let right_context = homeboy_core::test_support::HermeticTestContext::new();
        let left_recipe_store = CookRecipeStore::new(left_context.path_roots());
        let right_recipe_store = CookRecipeStore::new(right_context.path_roots());
        let left_lifecycle_store = AgentTaskLifecycleStore::new(left_context.path_roots());
        let right_lifecycle_store = AgentTaskLifecycleStore::new(right_context.path_roots());
        let cook_id = "same-cook";
        let run_id = "same-run";
        let barrier = Arc::new(Barrier::new(2));
        let left_reconciled = Arc::new(AtomicBool::new(false));
        let right_reconciled = Arc::new(AtomicBool::new(false));

        let mut left_plan = plan("left-plan", "left");
        left_plan.metadata = serde_json::json!({ "store": "left" });
        let mut right_plan = plan("right-plan", "right");
        right_plan.metadata = serde_json::json!({ "store": "right" });
        left_recipe_store
            .persist_recipe(&recipe(cook_id, run_id, left_plan.clone()))
            .expect("persist left recipe");
        right_recipe_store
            .persist_recipe(&recipe(cook_id, run_id, right_plan.clone()))
            .expect("persist right recipe");

        std::thread::scope(|scope| {
            let left_barrier = Arc::clone(&barrier);
            let left_recipe_store = left_recipe_store.clone();
            let left_lifecycle_store = left_lifecycle_store.clone();
            let left_reconciled = Arc::clone(&left_reconciled);
            scope.spawn(move || {
                CookExecutionPreparation::new(&left_recipe_store, &left_lifecycle_store)
                    .materialize_with_admission(
                        cook_id,
                        run_id,
                        &left_plan,
                        |_| {
                            left_barrier.wait();
                            Ok(serde_json::json!({ "store": "left" }))
                        },
                        |received_cook_id| {
                            assert_eq!(received_cook_id, cook_id);
                            assert_eq!(
                                left_lifecycle_store
                                    .read_cook_index(received_cook_id)
                                    .expect("left index before cancellation reconciliation")
                                    .latest_run_id,
                                run_id
                            );
                            left_reconciled.store(true, Ordering::SeqCst);
                            Ok(())
                        },
                    )
                    .expect("materialize left");
            });
            let right_barrier = Arc::clone(&barrier);
            let right_recipe_store = right_recipe_store.clone();
            let right_lifecycle_store = right_lifecycle_store.clone();
            let right_reconciled = Arc::clone(&right_reconciled);
            scope.spawn(move || {
                CookExecutionPreparation::new(&right_recipe_store, &right_lifecycle_store)
                    .materialize_with_admission(
                        cook_id,
                        run_id,
                        &right_plan,
                        |_| {
                            right_barrier.wait();
                            Ok(serde_json::json!({ "store": "right" }))
                        },
                        |received_cook_id| {
                            assert_eq!(received_cook_id, cook_id);
                            assert_eq!(
                                right_lifecycle_store
                                    .read_cook_index(received_cook_id)
                                    .expect("right index before cancellation reconciliation")
                                    .latest_run_id,
                                run_id
                            );
                            right_reconciled.store(true, Ordering::SeqCst);
                            Ok(())
                        },
                    )
                    .expect("materialize right");
            });
        });

        assert!(left_reconciled.load(Ordering::SeqCst));
        assert!(right_reconciled.load(Ordering::SeqCst));

        assert_eq!(
            left_lifecycle_store
                .read_controller_plan(run_id)
                .unwrap()
                .plan_id,
            "left-plan"
        );
        assert_eq!(
            right_lifecycle_store
                .read_controller_plan(run_id)
                .unwrap()
                .plan_id,
            "right-plan"
        );
        assert_eq!(
            left_lifecycle_store.read_record(run_id).unwrap().metadata()["controller_runtime"]
                ["store"],
            "left"
        );
        assert_eq!(
            right_lifecycle_store
                .read_record(run_id)
                .unwrap()
                .metadata()["controller_runtime"]["store"],
            "right"
        );
        assert_eq!(
            left_lifecycle_store
                .read_cook_index(cook_id)
                .unwrap()
                .latest_run_id,
            run_id
        );
        assert_eq!(
            right_lifecycle_store
                .read_cook_index(cook_id)
                .unwrap()
                .latest_run_id,
            run_id
        );
        assert_eq!(
            left_recipe_store.load_recipe(cook_id).unwrap().attempts[0]
                .plan
                .plan_id,
            "left-plan"
        );
        assert_eq!(
            right_recipe_store.load_recipe(cook_id).unwrap().attempts[0]
                .plan
                .plan_id,
            "right-plan"
        );
    }

    #[test]
    fn explicit_stores_recover_adoption_failures_in_parallel() {
        let left_context = homeboy_core::test_support::HermeticTestContext::new();
        let right_context = homeboy_core::test_support::HermeticTestContext::new();
        let left_recipe_store = CookRecipeStore::new(left_context.path_roots());
        let right_recipe_store = CookRecipeStore::new(right_context.path_roots());
        let left_lifecycle_store = AgentTaskLifecycleStore::new(left_context.path_roots());
        let right_lifecycle_store = AgentTaskLifecycleStore::new(right_context.path_roots());
        let cook_id = "same-cook";
        let run_id = "same-run";
        let mut left_plan = plan("left-plan", "left");
        left_plan.metadata = serde_json::json!({ "store": "left" });
        let mut right_plan = plan("right-plan", "right");
        right_plan.metadata = serde_json::json!({ "store": "right" });
        left_recipe_store
            .persist_recipe(&recipe(cook_id, run_id, left_plan.clone()))
            .expect("persist left recipe");
        right_recipe_store
            .persist_recipe(&recipe(cook_id, run_id, right_plan.clone()))
            .expect("persist right recipe");
        let barrier = Arc::new(Barrier::new(2));

        std::thread::scope(|scope| {
            let left_barrier = Arc::clone(&barrier);
            let recipe_store = left_recipe_store.clone();
            let lifecycle_store = left_lifecycle_store.clone();
            scope.spawn(move || {
                CookExecutionPreparation::new(&recipe_store, &lifecycle_store)
                    .recover_for_adoption_with_runtime(
                        cook_id,
                        run_id,
                        Some("left-runner".to_string()),
                        |_| {
                            left_barrier.wait();
                            Ok(serde_json::json!({ "store": "left" }))
                        },
                        |_| Ok(()),
                    )
                    .expect("recover left adoption");
            });
            let right_barrier = Arc::clone(&barrier);
            let recipe_store = right_recipe_store.clone();
            let lifecycle_store = right_lifecycle_store.clone();
            scope.spawn(move || {
                CookExecutionPreparation::new(&recipe_store, &lifecycle_store)
                    .recover_for_adoption_with_runtime(
                        cook_id,
                        run_id,
                        Some("right-runner".to_string()),
                        |_| {
                            right_barrier.wait();
                            Ok(serde_json::json!({ "store": "right" }))
                        },
                        |_| Ok(()),
                    )
                    .expect("recover right adoption");
            });
        });

        for (lifecycle_store, expected_plan, expected_runner) in [
            (&left_lifecycle_store, "left-plan", "left-runner"),
            (&right_lifecycle_store, "right-plan", "right-runner"),
        ] {
            let record = lifecycle_store.read_record(run_id).expect("read record");
            let aggregate = lifecycle_store
                .read_aggregate(run_id)
                .expect("read aggregate");
            assert_eq!(
                record.runner_phase().failure()["phase"],
                "transport_dispatcher_prepare"
            );
            assert!(record.runner_phase().failure()["message"]
                .as_str()
                .expect("recovery message")
                .contains("recovered orphaned durable cook recipe"));
            assert_eq!(record.runner_id().unwrap_or_default(), expected_runner);
            assert!(record.execution_placement_decision().is_none());
            assert_eq!(aggregate.plan_id, expected_plan);
            assert_eq!(aggregate.totals.failed, 1);
            assert_eq!(
                lifecycle_store
                    .read_controller_plan(run_id)
                    .expect("read controller plan")
                    .plan_id,
                expected_plan
            );
        }
    }

    /// #16368: an attempt resolves its Cook from its own identity and reads
    /// only that Cook's recipe, whether it is a control-plane retry whose
    /// record names its Cook or a structural run id that has no record yet.
    #[test]
    fn attempt_recipe_lookup_reads_only_the_owning_recipe() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let recipe_store = CookRecipeStore::new(context.path_roots());
        let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
        let stamped = ("stamped-cook", "retry-9b2c2a1d-stamped");
        let structural = ("structural-cook", "structural-cook-attempt-1-abcd1234");
        for (cook_id, run_id) in [stamped, structural] {
            recipe_store
                .persist_recipe(&recipe(cook_id, run_id, plan(cook_id, "lookup")))
                .expect("persist recipe");
        }
        lifecycle_store
            .submit_plan_with_runtime_admission(&plan(stamped.0, "lookup"), stamped.1, |_| {
                Ok(serde_json::json!({}))
            })
            .expect("submit attempt");
        lifecycle_store
            .advance_cook_owner(stamped.1, stamped.0)
            .expect("name the owning Cook");

        for (cook_id, run_id) in [stamped, structural] {
            super::super::cook_recipe::RECIPE_READS.with(|reads| reads.set(0));
            let found = recipe_store
                .load_recipe_for_attempt(run_id, None)
                .expect("lookup")
                .expect("owning recipe");
            assert_eq!(found.cook_id, cook_id);
            assert_eq!(
                super::super::cook_recipe::RECIPE_READS.with(|reads| reads.get()),
                1,
                "{run_id}"
            );
        }
        // Declaring an attempt whose record already exists stamps its owner,
        // so a non-structural id resolves without any scan.
        let declared = "retry-declared";
        lifecycle_store
            .submit_plan_with_runtime_admission(&plan(stamped.0, "lookup"), declared, |_| {
                Ok(serde_json::json!({}))
            })
            .expect("submit declared attempt");
        recipe_store
            .record_recipe_retry_attempt(
                stamped.0,
                2,
                declared,
                &plan(stamped.0, "lookup"),
                stamped.1,
            )
            .expect("declare attempt");
        super::super::cook_recipe::RECIPE_READS.with(|reads| reads.set(0));
        let found = recipe_store
            .load_recipe_for_attempt(declared, None)
            .expect("lookup")
            .expect("owning recipe");
        assert_eq!(found.cook_id, stamped.0);
        assert_eq!(
            super::super::cook_recipe::RECIPE_READS.with(|reads| reads.get()),
            1
        );
        // A run its own identity cannot place belongs to no Cook, and finding
        // that out reads no recipe.
        super::super::cook_recipe::RECIPE_READS.with(|reads| reads.set(0));
        assert!(recipe_store
            .load_recipe_for_attempt("unowned-run", None)
            .expect("lookup")
            .is_none());
        assert_eq!(
            super::super::cook_recipe::RECIPE_READS.with(|reads| reads.get()),
            0
        );
    }

    #[test]
    fn retry_attempt_materialization_advances_the_cook_index() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let recipe_store = CookRecipeStore::new(context.path_roots());
        let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());

        let cook_id = "retry-cook";
        let run_id = "retry-run";
        let retry_plan = plan(cook_id, "retry-materialization");
        recipe_store
            .persist_recipe(&recipe(cook_id, run_id, retry_plan.clone()))
            .expect("persist retry recipe");
        lifecycle_store
            .submit_plan_with_runtime_admission(&retry_plan, run_id, |_| Ok(serde_json::json!({})))
            .expect("submit retry plan");

        materialize_cook_attempt_with_stores(
            &recipe_store,
            &lifecycle_store,
            cook_id,
            run_id,
            &retry_plan,
        )
        .expect("materialize retry attempt");

        assert_eq!(
            lifecycle_store
                .read_cook_index(cook_id)
                .expect("read retry cook index")
                .latest_run_id,
            run_id
        );
    }

    fn lab_required_mission_decision() -> homeboy_lab_contract::ExecutionPlacementDecision {
        use homeboy_lab_contract::*;
        ExecutionPlacementDecision::new(
            "cook-placement",
            "v1",
            ExecutionPlacementIdentity {
                repository: "extrachill".to_string(),
                workspace: "/tmp/extrachill".to_string(),
                task: "task".to_string(),
                candidate: None,
                base: None,
            },
            Placement::Lab,
            ExecutionPlacementRequirement::Lab,
            EffectiveExecutionPlacement::Lab,
            Some(ExecutionPlacementRunnerSelection {
                runner_id: "homeboy-lab".to_string(),
                source: RunnerSelectionSource::Explicit,
            }),
            ExecutionPlacementFallback {
                local_allowed: false,
                reason: None,
            },
            ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        )
    }

    #[test]
    fn auto_lab_transport_replacement_preserves_placement_before_runner_submission() {
        use homeboy_lab_contract::{
            ExecutionPlacementDecision, ExecutionPlacementRequirement, Placement,
        };
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let recipes = CookRecipeStore::new(context.path_roots());
        let lifecycle = AgentTaskLifecycleStore::new(context.path_roots());
        let cook_id = "auto-lab-cook";
        let run_id = "auto-lab-cook-attempt-1-transport-retry";
        let plan = plan(cook_id, "auto-lab-transport-retry");
        let prior = lab_required_mission_decision();
        let decision = ExecutionPlacementDecision::new(
            prior.policy_id,
            prior.policy_revision,
            prior.identity,
            Placement::Auto,
            ExecutionPlacementRequirement::Either,
            prior.selected,
            prior.runner,
            homeboy_lab_contract::ExecutionPlacementFallback {
                local_allowed: true,
                reason: Some("controller resource pressure".into()),
            },
            prior.override_authorization,
        );
        let mut recipe = recipe(cook_id, run_id, plan.clone());
        recipe.promotion_transport["attempt_dispatch"] = serde_json::json!({
            "kind": "lab", "runner_id": "homeboy-lab", "execution_placement_decision": decision,
        });
        recipes.persist_recipe(&recipe).unwrap();
        let seen = |run_id: &str| {
            let record = lifecycle.read_record(run_id).unwrap();
            assert_eq!(record.execution_placement_decision(), Some(&decision));
            assert_eq!(record.provider_executions_consumed(), 0);
            assert!(record.runner_job_id().is_none());
        };
        let result = materialize_cook_attempt_with_stores_and_runtime(
            &recipes,
            &lifecycle,
            cook_id,
            run_id,
            &plan,
            None,
            |run_id| {
                seen(run_id);
                Err(Error::new(
                    homeboy_core::ErrorCode::RunnerLabTransportFailure,
                    "runner submission failed before PID publication",
                    Value::Null,
                ))
            },
            |_| Ok(()),
        );
        assert!(result.is_err());
        seen(run_id);
    }

    /// #19729: the attempt record is the single owner of its placement
    /// decision. Materialization writes it once from the Cook mission, and
    /// every later offer goes through the record's one adoption rule.
    #[test]
    fn cook_attempt_record_owns_its_placement_decision() {
        use homeboy_lab_contract::{
            ExecutionPlacementDecision, ExecutionPlacementFallback, ExecutionPlacementRequirement,
            Placement,
        };

        enum Then {
            Nothing,
            Route(ExecutionPlacementDecision),
            LocalContinuation(ExecutionPlacementDecision),
        }
        enum Expect {
            Mission,
            Decision(ExecutionPlacementDecision),
        }

        let lab_required = lab_required_mission_decision();
        let auto_lab = ExecutionPlacementDecision::new(
            lab_required.policy_id.clone(),
            lab_required.policy_revision.clone(),
            lab_required.identity.clone(),
            Placement::Auto,
            ExecutionPlacementRequirement::Either,
            lab_required.selected,
            lab_required.runner.clone(),
            ExecutionPlacementFallback {
                local_allowed: true,
                reason: None,
            },
            lab_required.override_authorization.clone(),
        );
        let local_for = |mission: &ExecutionPlacementDecision| {
            ExecutionPlacementDecision::controller_local(
                mission.policy_id.clone(),
                mission.policy_revision.clone(),
                mission.identity.clone(),
                Placement::Local,
            )
        };
        let operator_local = ExecutionPlacementDecision::controller_local(
            homeboy_lab_contract::CONTROLLER_LOCAL_SUBMISSION_POLICY_ID,
            "v1",
            lab_required.identity.clone(),
            Placement::Local,
        );
        let mut rerouted_runner = lab_required.runner.clone().expect("Lab runner");
        rerouted_runner.runner_id = "homeboy-lab-2".to_string();
        let rerouted = ExecutionPlacementDecision::new(
            lab_required.policy_id.clone(),
            lab_required.policy_revision.clone(),
            lab_required.identity.clone(),
            lab_required.requested,
            lab_required.required,
            lab_required.selected,
            Some(rerouted_runner),
            lab_required.fallback.clone(),
            lab_required.override_authorization.clone(),
        );

        let cases = [
            // (name, mission, operator override stamp, then, expected owner)
            (
                "lab placement",
                lab_required.clone(),
                false,
                Then::Nothing,
                Expect::Mission,
            ),
            (
                "route may move a Lab attempt to another Lab runner",
                lab_required.clone(),
                false,
                Then::Route(rerouted.clone()),
                Expect::Decision(rerouted),
            ),
            (
                "Lab to local downgrade is refused",
                lab_required.clone(),
                false,
                Then::Route(local_for(&lab_required)),
                Expect::Mission,
            ),
            (
                "operator override keeps a non-Lab-required Cook local",
                auto_lab.clone(),
                true,
                Then::Nothing,
                Expect::Decision(operator_local.clone()),
            ),
            (
                "operator override cannot escape a Lab-required mission",
                lab_required.clone(),
                true,
                Then::Nothing,
                Expect::Mission,
            ),
            (
                "explicit local continuation replaces auto Lab placement once",
                auto_lab.clone(),
                false,
                Then::LocalContinuation(local_for(&auto_lab)),
                Expect::Decision(local_for(&auto_lab)),
            ),
        ];

        for (index, (name, mission, operator_override, then, expect)) in
            cases.into_iter().enumerate()
        {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let recipes = CookRecipeStore::new(context.path_roots());
            let lifecycle = AgentTaskLifecycleStore::new(context.path_roots());
            let cook_id = format!("placement-owner-{index}");
            let run_id = format!("{cook_id}-attempt-1");
            let attempt_plan = plan(&cook_id, "placement-owner");
            let mut cook = recipe(&cook_id, &run_id, attempt_plan.clone());
            cook.promotion_transport = serde_json::json!({
                "provider_invocation": null,
                "attempt_dispatch": {
                    "kind": "lab",
                    "runner_id": "homeboy-lab",
                    "execution_placement_decision": mission,
                },
            });
            recipes.persist_recipe(&cook).expect("persist recipe");
            lifecycle
                .submit_plan_with_runtime_admission(&attempt_plan, &run_id, |_| {
                    Ok(serde_json::json!({}))
                })
                .expect("submit attempt");
            if operator_override {
                assert!(lifecycle
                    .adopt_execution_placement(
                        &run_id,
                        &operator_local,
                        agent_task_lifecycle::ExecutionPlacementSource::Submission,
                    )
                    .expect("record operator --placement local"));
            }

            materialize_cook_attempt_with_stores(
                &recipes,
                &lifecycle,
                &cook_id,
                &run_id,
                &attempt_plan,
            )
            .expect("materialize attempt");

            match then {
                Then::Nothing => {}
                Then::Route(routed) => {
                    lifecycle
                        .adopt_execution_placement(
                            &run_id,
                            &routed,
                            agent_task_lifecycle::ExecutionPlacementSource::Route,
                        )
                        .expect("offer routed decision");
                }
                Then::LocalContinuation(local) => {
                    agent_task_lifecycle::record_pre_execution_failure_in_store(
                        &lifecycle,
                        &run_id,
                        &attempt_plan,
                        "lab_handoff_preacceptance",
                        &Error::internal_unexpected("Lab disconnected before provider start"),
                    )
                    .expect("record pre-provider failure");
                    agent_task_lifecycle::transition_execution_placement_for_continuation_in_store(
                        &lifecycle,
                        &run_id,
                        local.clone(),
                    )
                    .expect("explicit local continuation is authorized");
                    agent_task_lifecycle::transition_execution_placement_for_continuation_in_store(
                        &lifecycle, &run_id, local,
                    )
                    .expect_err("explicit local continuation is one-shot");
                    // The continuation re-materializes the same attempt; the
                    // mission cannot reclaim the transitioned decision.
                    materialize_cook_attempt_with_stores(
                        &recipes,
                        &lifecycle,
                        &cook_id,
                        &run_id,
                        &attempt_plan,
                    )
                    .expect("re-materialize continued attempt");
                }
            }

            let expected = match expect {
                Expect::Mission => mission,
                Expect::Decision(decision) => decision,
            };
            let record = lifecycle.read_record(&run_id).expect("read record");
            assert_eq!(
                record.execution_placement_decision(),
                Some(&expected),
                "{name}"
            );
            assert!(
                record
                    .metadata()
                    .get("execution_placement_decision")
                    .is_none(),
                "{name}: the record metadata carries no copy"
            );
            assert!(
                lifecycle
                    .read_controller_plan(&run_id)
                    .expect("read controller plan")
                    .metadata
                    .get("execution_placement_decision")
                    .is_none(),
                "{name}: the plan carries no copy"
            );
        }
    }
}
