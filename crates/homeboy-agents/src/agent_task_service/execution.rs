//! Agent-task plan execution lifecycle: submit/run/resume/retry, workspace
//! preparation and component-worktree normalization, secret-env preflight,
//! and the shared `AgentTaskRunResult` envelope. Pure move out of the former
//! `agent_task_service.rs` god-file.

use crate::agent_task::WorkspaceEvidence;
use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};

use crate::agent_task::{
    AgentTaskFailureClassification, AgentTaskOutcomeStatus, AgentTaskRequest,
    AgentTaskWorkspaceMode,
};
use crate::agent_task_lifecycle::{self, AgentTaskRunRecord};
use crate::agent_task_scheduler::{
    AgentTaskAggregate, AgentTaskExecutionBudget, AgentTaskPlan, SharedAgentTaskExecutor,
};
use homeboy_core::parsed_command_preflight::PlacementDirective;
use homeboy_core::secret_env_plan::SecretEnvPlan;
use homeboy_core::{config, worktree, Error, Result};

pub const AGENT_TASK_PLAN_VALIDATION_SCHEMA: &str = "homeboy/agent-task-plan-validation/v1";

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTaskPlanValidationKind {
    InvalidInput,
    UnavailableCapability,
    TemporaryCapacity,
    MissingReadiness,
    PolicyDenied,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentTaskPlanValidationReport {
    pub schema: String,
    pub valid: bool,
    pub scope: String,
    pub plan_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<AgentTaskPlanValidationFailure>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentTaskPlanValidationFailure {
    pub kind: AgentTaskPlanValidationKind,
    pub code: String,
    pub reason: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub details: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
}

use super::cook_baseline::DerivedCookBaselineCapability;
use super::discovery::source_uri;

#[derive(Debug, Clone)]
pub struct AgentTaskRunResult<T> {
    pub value: T,
    pub exit_code: i32,
}

fn transport_proxy_recovery_error(recovery: agent_task_lifecycle::TransportProxyRecovery) -> Error {
    let recovery_message = match &recovery {
        agent_task_lifecycle::TransportProxyRecovery::Resumed { .. } => {
            "was resumed on its recorded runner; await its durable result"
        }
        _ => "is owned by runner transport recovery; provider execution was not attempted",
    };
    Error::validation_invalid_argument(
        "run_id",
        format!(
            "agent-task run '{}' {recovery_message}",
            recovery.record().run_id,
        ),
        Some(recovery.record().run_id.clone()),
        None,
    )
    .with_hint(format!("Next: {}", recovery.next_action()))
    .with_retryable(true)
}

pub fn read_plan(spec: &str) -> Result<AgentTaskPlan> {
    let raw = config::read_json_spec_to_string(spec)?;
    let mut plan: AgentTaskPlan = serde_json::from_str(&raw).map_err(|error| {
        Error::validation_invalid_json(
            error,
            Some("agent-task plan".to_string()),
            Some(raw.clone()),
        )
    })?;
    plan.validate_managed_services().map_err(|message| {
        Error::validation_invalid_argument("services.cleanup_deadline_ms", message, None, None)
    })?;
    normalize_plan_workspaces(&mut plan)?;
    Ok(plan)
}

/// Validate controller-visible plan syntax and provider readiness without
/// reserving a run, creating workspaces, or dispatching work.
pub fn validate_plan_spec(spec: &str) -> AgentTaskPlanValidationReport {
    let plan = match read_plan(spec) {
        Ok(plan) => plan,
        Err(error) => {
            return invalid_plan_report(None, AgentTaskPlanValidationKind::InvalidInput, error);
        }
    };
    let plan_id = Some(plan.plan_id.clone());
    if let Err(error) = validate_plan_structure(&plan) {
        return invalid_plan_report(plan_id, AgentTaskPlanValidationKind::InvalidInput, error);
    }
    let plan = plan;
    let catalog = crate::agent_task_provider::AgentTaskProviderCatalog::discover();
    let plan = match crate::agent_task_provider::admit_plan_provider_dispatchability(
        &plan,
        &catalog,
        &mut crate::agent_task_provider::ProviderRuntimeReadinessCache::process_local(),
        None,
    ) {
        Ok(plan) => plan,
        Err(error) => {
            let classifications = error.details["route_evidence"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|route| route["classification"].as_str())
                .collect::<Vec<_>>();
            let kind = if classifications.contains(&"capability") {
                AgentTaskPlanValidationKind::UnavailableCapability
            } else if classifications.contains(&"capacity") {
                AgentTaskPlanValidationKind::TemporaryCapacity
            } else {
                AgentTaskPlanValidationKind::MissingReadiness
            };
            return invalid_plan_report(plan_id, kind, error);
        }
    };
    if let Err(error) = validate_plan_provider_capabilities(&plan, &catalog) {
        return invalid_plan_report(
            plan_id,
            AgentTaskPlanValidationKind::UnavailableCapability,
            error,
        );
    }
    if let Err(error) = preflight_plan_secret_env(&plan) {
        return invalid_plan_report(
            plan_id,
            AgentTaskPlanValidationKind::MissingReadiness,
            error,
        );
    }
    AgentTaskPlanValidationReport {
        schema: AGENT_TASK_PLAN_VALIDATION_SCHEMA.to_string(),
        valid: true,
        scope: plan_validation_scope(),
        plan_id,
        failures: Vec::new(),
    }
}

fn invalid_plan_report(
    plan_id: Option<String>,
    kind: AgentTaskPlanValidationKind,
    error: Error,
) -> AgentTaskPlanValidationReport {
    AgentTaskPlanValidationReport {
        schema: AGENT_TASK_PLAN_VALIDATION_SCHEMA.to_string(),
        valid: false,
        scope: plan_validation_scope(),
        plan_id,
        failures: vec![AgentTaskPlanValidationFailure {
            kind,
            code: error.code.as_str().to_string(),
            reason: error.message,
            retryable: error.retryable.unwrap_or(false),
            details: error.details,
            hints: error.hints.into_iter().map(|hint| hint.message).collect(),
        }],
    }
}

fn plan_validation_scope() -> String {
    homeboy_core::resource_policy_context::lab_execution_runner_id()
        .map(|runner_id| format!("runner:{runner_id}"))
        .unwrap_or_else(|| "local_controller".to_string())
}

fn validate_plan_structure(plan: &AgentTaskPlan) -> Result<()> {
    use crate::agent_task::{AgentTaskWorkspaceMode, AGENT_TASK_REQUEST_SCHEMA};
    use crate::agent_task_schedule::AGENT_TASK_PLAN_SCHEMA;
    use std::collections::HashSet;

    if plan.schema != AGENT_TASK_PLAN_SCHEMA {
        return Err(Error::validation_invalid_argument(
            "schema",
            format!(
                "unsupported agent-task plan schema '{}'; supported schema is '{AGENT_TASK_PLAN_SCHEMA}'",
                plan.schema
            ),
            Some(plan.schema.clone()),
            None,
        ));
    }
    if plan.plan_id.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "plan_id",
            "agent-task plan_id must not be empty",
            Some(plan.plan_id.clone()),
            None,
        ));
    }
    if plan.tasks.is_empty() {
        return Err(Error::validation_invalid_argument(
            "tasks",
            "agent-task plan must contain at least one task",
            None,
            None,
        ));
    }

    let mut task_ids = HashSet::new();
    for task in &plan.tasks {
        if task.schema != AGENT_TASK_REQUEST_SCHEMA {
            return Err(Error::validation_invalid_argument(
                "tasks.schema",
                format!(
                    "task '{}' uses unsupported request schema '{}'; supported schema is '{AGENT_TASK_REQUEST_SCHEMA}'",
                    task.task_id, task.schema
                ),
                Some(task.schema.clone()),
                None,
            ));
        }
        if task.task_id.trim().is_empty() || !task_ids.insert(task.task_id.as_str()) {
            return Err(Error::validation_invalid_argument(
                "tasks.task_id",
                format!(
                    "task ids must be non-empty and unique; invalid id '{}';",
                    task.task_id
                ),
                Some(task.task_id.clone()),
                None,
            ));
        }
        if task.instructions.trim().is_empty() {
            return Err(Error::validation_invalid_argument(
                "tasks.instructions",
                format!("task '{}' has empty instructions", task.task_id),
                Some(task.task_id.clone()),
                None,
            ));
        }
        if task
            .source_refs
            .iter()
            .any(|source| source.kind.trim().is_empty() || source.uri.trim().is_empty())
        {
            return Err(Error::validation_invalid_argument(
                "tasks.source_refs",
                format!(
                    "task '{}' has a source reference with an empty kind or URI",
                    task.task_id
                ),
                Some(task.task_id.clone()),
                None,
            ));
        }
        if matches!(task.workspace.mode, AgentTaskWorkspaceMode::Existing)
            && task.workspace.root.as_deref().is_none_or(str::is_empty)
        {
            return Err(Error::validation_invalid_argument(
                "tasks.workspace.root",
                format!(
                    "task '{}' uses an existing workspace without a root",
                    task.task_id
                ),
                Some(task.task_id.clone()),
                None,
            ));
        }
        if task.workspace.kind.as_deref() == Some("component-worktree") {
            if task
                .workspace
                .component_id
                .as_deref()
                .is_none_or(str::is_empty)
            {
                return Err(Error::validation_invalid_argument(
                    "tasks.workspace.component_id",
                    format!(
                        "task '{}' component-worktree workspace requires component_id",
                        task.task_id
                    ),
                    Some(task.task_id.clone()),
                    None,
                ));
            }
            let has_root = task
                .workspace
                .root
                .as_deref()
                .is_some_and(|root| !root.is_empty())
                || materialization_string(&task.workspace.materialization, "root").is_some()
                || materialization_string(&task.workspace.materialization, "resolved_root")
                    .is_some();
            if !has_root && task.workspace.branch.as_deref().is_none_or(str::is_empty) {
                return Err(Error::validation_invalid_argument(
                    "tasks.workspace.branch",
                    format!(
                        "task '{}' component-worktree workspace requires branch before materialization",
                        task.task_id
                    ),
                    Some(task.task_id.clone()),
                    None,
                ));
            }
        }
        if task.limits.timeout_ms == Some(0)
            || task.limits.max_runtime_ms == Some(0)
            || task.limits.liveness_timeout_ms == Some(0)
            || task.limits.max_output_bytes == Some(0)
        {
            return Err(Error::validation_invalid_argument(
                "tasks.limits",
                format!("task '{}' has a zero-valued execution limit", task.task_id),
                Some(task.task_id.clone()),
                None,
            ));
        }
        task.capability_requirements().map_err(|problem| {
            Error::validation_invalid_argument(
                "tasks.required_capabilities",
                format!(
                    "task '{}' has invalid capability requirements: {problem}",
                    task.task_id
                ),
                Some(task.task_id.clone()),
                None,
            )
        })?;
    }
    plan.validate_managed_services()
        .map_err(|problem| Error::validation_invalid_argument("services", problem, None, None))
}

fn validate_plan_provider_capabilities(
    plan: &AgentTaskPlan,
    catalog: &crate::agent_task_provider::AgentTaskProviderCatalog,
) -> Result<()> {
    use crate::agent_task_provider::{resolve_provider_for_backend, ProviderResolution};

    for task in &plan.tasks {
        let provider = match resolve_provider_for_backend(
            catalog.providers(),
            &task.executor.backend,
            task.executor.selector.as_deref(),
        ) {
            ProviderResolution::Resolved(provider) => provider,
            ProviderResolution::NotFound => {
                return Err(Error::runner_capability_missing(
                    "local_controller",
                    &task.task_id,
                    Vec::new(),
                    vec![task.executor.backend.clone()],
                ));
            }
            ProviderResolution::SelectorMismatch { available_ids, .. } => {
                return Err(Error::validation_invalid_argument(
                    "tasks.executor.selector",
                    format!(
                        "task '{}' selector does not match backend '{}'; available providers: {}",
                        task.task_id,
                        task.executor.backend,
                        available_ids.join(", ")
                    ),
                    task.executor.selector.clone(),
                    None,
                ));
            }
        };
        let requirements = task.capability_requirements().map_err(|problem| {
            Error::validation_invalid_argument(
                "tasks.required_capabilities",
                problem,
                Some(task.task_id.clone()),
                None,
            )
        })?;
        let missing = requirements
            .provider
            .iter()
            .filter(|capability| !provider.capabilities.contains(capability))
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(Error::runner_capability_missing(
                &provider.id,
                &task.task_id,
                missing,
                Vec::new(),
            ));
        }
    }
    Ok(())
}

pub fn run_loaded_plan(
    plan: AgentTaskPlan,
    record_run_id: Option<&str>,
    executor: SharedAgentTaskExecutor,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    run_loaded_plan_with_derived_cook_baseline(plan, record_run_id, executor, None, None)
}

pub(crate) fn run_loaded_plan_with_derived_cook_baseline(
    plan: AgentTaskPlan,
    record_run_id: Option<&str>,
    executor: SharedAgentTaskExecutor,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    supplied_harvest_context: Option<crate::agent_task_scheduler::HarvestExecutionContext>,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    run_loaded_plan_with_derived_cook_baseline_in_optional_store(
        None,
        plan,
        record_run_id,
        executor,
        derived_cook_baseline,
        supplied_harvest_context,
        LoadedPlanExecution::NewDurable,
    )
}

pub(crate) fn run_loaded_plan_with_derived_cook_baseline_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    plan: AgentTaskPlan,
    record_run_id: Option<&str>,
    executor: SharedAgentTaskExecutor,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    supplied_harvest_context: Option<crate::agent_task_scheduler::HarvestExecutionContext>,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    run_loaded_plan_with_derived_cook_baseline_in_optional_store(
        Some(lifecycle_store),
        plan,
        record_run_id,
        executor,
        derived_cook_baseline,
        supplied_harvest_context,
        LoadedPlanExecution::NewDurable,
    )
}

/// Execute the durable attempt whose running claim is already owned by Cook.
pub(crate) fn run_claimed_loaded_plan_with_derived_cook_baseline_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    plan: AgentTaskPlan,
    run_id: &str,
    executor: SharedAgentTaskExecutor,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    supplied_harvest_context: Option<crate::agent_task_scheduler::HarvestExecutionContext>,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    run_loaded_plan_with_derived_cook_baseline_in_optional_store(
        Some(lifecycle_store),
        plan,
        Some(run_id),
        executor,
        derived_cook_baseline,
        supplied_harvest_context,
        LoadedPlanExecution::ClaimedCookAttempt,
    )
}

#[derive(Clone, Copy)]
enum LoadedPlanExecution {
    NewDurable,
    ClaimedCookAttempt,
}

fn run_loaded_plan_with_derived_cook_baseline_in_optional_store(
    lifecycle_store: Option<&agent_task_lifecycle::AgentTaskLifecycleStore>,
    mut plan: AgentTaskPlan,
    record_run_id: Option<&str>,
    executor: SharedAgentTaskExecutor,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    supplied_harvest_context: Option<crate::agent_task_scheduler::HarvestExecutionContext>,
    execution: LoadedPlanExecution,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    if record_run_id.is_none() {
        prepare_plan_for_execution(&mut plan, None)?;
        let mut prepared =
            crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan);
        if let Some(store) = lifecycle_store {
            prepared = prepared.with_lifecycle_store(store.clone());
        }
        if let Some(harvest_context) = supplied_harvest_context {
            prepared = prepared.with_harvest_context(harvest_context);
        }
        let aggregate = crate::agent_task_submission_service::execute_ephemeral_prepared_plan(
            prepared,
            executor,
            derived_cook_baseline,
        )?;
        return Ok(AgentTaskRunResult {
            exit_code: aggregate_exit_code(&aggregate),
            value: crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate),
        });
    }
    let run_id = record_run_id.expect("record run id is present after ephemeral execution");
    let request = crate::agent_task_submission_service::prepared_submission_request(
        Some(run_id),
        false,
        "homeboy-loaded-plan",
    )?;
    // Prepare before persistence so the lifecycle record and scheduler use the
    // same materialized workspace contract. In particular, Cook's derived
    // baseline capability must bind the persisted task workspace.
    if let Err(error) = prepare_plan_for_execution(&mut plan, Some(run_id)) {
        let mut prepared =
            crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan);
        if let Some(store) = lifecycle_store {
            prepared = prepared.with_lifecycle_store(store.clone());
        }
        crate::agent_task_submission_service::reject_prepared_plan(
            &request,
            prepared,
            "prepare_plan_for_execution",
            &error,
        )?;
        return Err(error);
    }
    let mut prepared = crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan);
    if let Some(store) = lifecycle_store {
        prepared = prepared.with_lifecycle_store(store.clone());
    }
    if let Some(harvest_context) = supplied_harvest_context {
        prepared = prepared.with_harvest_context(harvest_context);
    }
    let outcome = match execution {
        LoadedPlanExecution::NewDurable => {
            crate::agent_task_submission_service::submit_prepared_plan_with_cook_baseline(
                &request,
                prepared,
                executor,
                derived_cook_baseline,
            )?
        }
        // Cook marks its durable attempt running before entering this explicit
        // claimed-attempt path, so it must execute that existing ownership.
        LoadedPlanExecution::ClaimedCookAttempt => {
            crate::agent_task_submission_service::execute_claimed_plan(
                run_id,
                prepared,
                executor,
                derived_cook_baseline,
            )?
        }
    };
    let aggregate = outcome.aggregate.ok_or_else(|| {
        Error::internal_unexpected("durable loaded-plan submission produced no aggregate")
    })?;
    Ok(AgentTaskRunResult {
        exit_code: outcome.exit_code,
        value: crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate),
    })
}

/// A Lab plan carries its controller admission identity until its paths are
/// materialized on the runner. Bind that concrete runner snapshot before the
/// plan is persisted or executed; the predecessor remains audit provenance.
pub fn bind_runner_snapshot_workspace_attestations(plan: &mut AgentTaskPlan) -> Result<()> {
    for task in &mut plan.tasks {
        let Some(current_identity) = WorkspaceEvidence::Identity.get(&task.metadata).cloned()
        else {
            continue;
        };
        let root = task.workspace.root.as_deref().ok_or_else(|| {
            Error::validation_invalid_argument(
                "workspace",
                "Cook runner snapshot identity requires a workspace root",
                Some(task.task_id.clone()),
                None,
            )
        })?;
        let runner_identity =
            crate::agent_task_workspace_identity::attest_workspace(std::path::Path::new(root))?;
        WorkspaceEvidence::Identity.set(&mut task.metadata, runner_identity);
        if WorkspaceEvidence::Predecessor.get(&task.metadata).is_none() {
            WorkspaceEvidence::Predecessor.set(&mut task.metadata, current_identity);
        }
    }
    Ok(())
}

pub fn submit_plan_spec(spec: &str, run_id: Option<&str>) -> Result<AgentTaskRunRecord> {
    let plan = read_plan(spec)?;
    let request = crate::agent_task_submission_service::prepared_submission_request(
        run_id,
        true,
        "homeboy-submit",
    )?;
    Ok(*crate::agent_task_submission_service::queue_prepared_plan(
        &request,
        crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan),
    )?
    .submitted)
}

pub fn run_submitted(
    run_id: String,
    executor: SharedAgentTaskExecutor,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    run_submitted_with_timeout(run_id, None, executor)
}

pub fn run_submitted_with_timeout(
    run_id: String,
    timeout_ms: Option<u64>,
    executor: SharedAgentTaskExecutor,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    let catalog = crate::agent_task_provider::AgentTaskProviderCatalog::discover();
    run_submitted_with_timeout_and_catalog(run_id, timeout_ms, executor, &catalog)
}

pub(crate) fn run_submitted_with_timeout_and_catalog(
    run_id: String,
    timeout_ms: Option<u64>,
    executor: SharedAgentTaskExecutor,
    catalog: &crate::agent_task_provider::AgentTaskProviderCatalog,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    if let Some(result) = terminal_run_result(&run_id)? {
        return Ok(result);
    }
    if let Some(recovery) = agent_task_lifecycle::recover_transport_proxy(&run_id)? {
        if let Ok(aggregate) = agent_task_lifecycle::read_aggregate(&recovery.record().run_id) {
            return Ok(AgentTaskRunResult {
                exit_code: aggregate_exit_code(&aggregate),
                value: crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate),
            });
        }
        return Err(transport_proxy_recovery_error(recovery));
    }
    let mut plan = agent_task_lifecycle::load_plan_for_execution_in_store(
        &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
        &run_id,
    )?;
    if let Some(timeout_ms) = timeout_ms {
        plan.options.timeout_ms = Some(timeout_ms);
    }
    let request = crate::agent_task_submission_service::prepared_submission_request(
        Some(&run_id),
        false,
        "homeboy-submitted",
    )?;
    if let Err(error) = preflight_plan_provider_eligibility_with_catalog(&mut plan, catalog, None) {
        crate::agent_task_submission_service::reject_prepared_plan(
            &request,
            crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan)
                .with_queued_plan_enrichment(),
            "admit_plan_provider_dispatchability",
            &error,
        )?;
        return Err(error);
    }
    crate::agent_task_submission_service::stage_prepared_plan(
        &request,
        crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan.clone())
            .with_queued_plan_enrichment(),
    )?;
    if let Err(error) = prepare_plan_for_execution(&mut plan, Some(&run_id)) {
        crate::agent_task_submission_service::reject_prepared_plan(
            &request,
            crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan)
                .with_queued_plan_enrichment(),
            "prepare_plan_for_execution",
            &error,
        )?;
        return Err(error);
    }
    let outcome = crate::agent_task_submission_service::submit_prepared_plan(
        &request,
        crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan)
            .with_queued_plan_enrichment(),
        executor,
    )?;
    Ok(AgentTaskRunResult {
        exit_code: outcome.exit_code,
        value: outcome.aggregate.ok_or_else(|| {
            Error::internal_unexpected("submitted-run execution produced no aggregate")
        })?,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentTaskRunNextSkip {
    pub run_id: String,
    pub submitted_at: Option<String>,
    pub age_seconds: Option<i64>,
    pub dispatcher_kind: Option<String>,
    pub category: String,
    pub error_code: String,
    pub summary: String,
    pub provider_id: Option<String>,
    pub required_environment_variables: Vec<String>,
    pub reason: String,
    pub remediation: String,
}

#[derive(Debug)]
pub struct AgentTaskRunNextResult {
    pub value: Option<AgentTaskAggregate>,
    pub exit_code: i32,
    pub skipped: Vec<AgentTaskRunNextSkip>,
    pub queue_admission: AgentTaskQueueAdmission,
}

#[derive(Debug, Serialize)]
pub struct AgentTaskQueueAdmission {
    pub inspected: usize,
    pub limit_reached: bool,
}

pub fn run_next(executor: SharedAgentTaskExecutor) -> Result<AgentTaskRunNextResult> {
    run_next_with_cook_dispatcher(executor, |_| Ok(None), None)
}

pub fn run_next_with_cook_dispatcher(
    executor: SharedAgentTaskExecutor,
    dispatcher: impl Fn(
        &Value,
    ) -> Result<
        Option<std::sync::Arc<dyn super::cook::AgentTaskCookAttemptDispatcher>>,
    >,
    scoped_run_ids: Option<&HashSet<String>>,
) -> Result<AgentTaskRunNextResult> {
    run_next_with_cook_dispatcher_and_queue_preflight(
        executor,
        dispatcher,
        scoped_run_ids,
        |record, plan| {
            let placement = queued_cook_placement(record)?;
            preflight_plan_provider_eligibility(plan, placement.as_ref())
        },
    )
}

pub(crate) fn run_next_with_cook_dispatcher_and_queue_preflight(
    executor: SharedAgentTaskExecutor,
    dispatcher: impl Fn(
        &Value,
    ) -> Result<
        Option<std::sync::Arc<dyn super::cook::AgentTaskCookAttemptDispatcher>>,
    >,
    scoped_run_ids: Option<&HashSet<String>>,
    queue_preflight: impl Fn(&AgentTaskRunRecord, &mut AgentTaskPlan) -> Result<()>,
) -> Result<AgentTaskRunNextResult> {
    let mut skipped = Vec::new();
    let mut inspected = 0;
    if let Some(scoped_run_ids) = scoped_run_ids {
        let mut scoped_run_ids = scoped_run_ids.iter().collect::<Vec<_>>();
        scoped_run_ids.sort();
        for run_id in scoped_run_ids {
            let record = agent_task_lifecycle::exact_record(run_id)?;
            let Some(cook_id) = record.cook_id() else {
                continue;
            };
            let Some(claim) = super::claim_continuation_for(cook_id, run_id)? else {
                continue;
            };
            let result =
                consume_claimed_continuation(claim, executor.clone(), &dispatcher, skipped)?;
            if result.value.is_some() {
                return Ok(result);
            }
            skipped = result.skipped;
        }
    } else {
        loop {
            let continuation = super::claim_continuation_with_budget(
                agent_task_lifecycle::MAX_QUEUE_ADMISSION_RECORDS.saturating_sub(inspected),
            )?;
            inspected += continuation.inspected;
            if continuation.limit_reached {
                return Ok(AgentTaskRunNextResult {
                    value: None,
                    exit_code: 0,
                    skipped,
                    queue_admission: AgentTaskQueueAdmission {
                        inspected,
                        limit_reached: true,
                    },
                });
            }
            let Some(claim) = continuation.claim else {
                break;
            };
            let result =
                consume_claimed_continuation(claim, executor.clone(), &dispatcher, skipped)?;
            if result.value.is_some() {
                return Ok(AgentTaskRunNextResult {
                    queue_admission: AgentTaskQueueAdmission {
                        inspected,
                        limit_reached: false,
                    },
                    ..result
                });
            }
            skipped = result.skipped;
        }
    }
    let remaining_budget =
        agent_task_lifecycle::MAX_QUEUE_ADMISSION_RECORDS.saturating_sub(inspected);
    if remaining_budget == 0 {
        return Ok(AgentTaskRunNextResult {
            value: None,
            exit_code: 0,
            skipped,
            queue_admission: AgentTaskQueueAdmission {
                inspected,
                limit_reached: true,
            },
        });
    }
    let claim =
        agent_task_lifecycle::claim_next_eligible_queued_run_with_preflight_and_filter_and_limit_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
            |record| scoped_run_ids.is_none_or(|run_ids| run_ids.contains(&record.run_id)),
            remaining_budget,
            |record, plan| queue_preflight(record, plan),
        )?;
    let queue_admission = AgentTaskQueueAdmission {
        inspected: inspected + claim.inspected,
        limit_reached: claim.admission_limit_reached,
    };
    skipped.extend(claim.skipped.into_iter().map(|skip| AgentTaskRunNextSkip {
        run_id: skip.run_id,
        submitted_at: skip.submitted_at,
        age_seconds: skip.age_seconds,
        dispatcher_kind: skip.dispatcher_kind,
        category: skip.category,
        error_code: skip.error_code,
        summary: skip.summary,
        provider_id: skip.provider_id,
        required_environment_variables: skip.required_environment_variables,
        reason: skip.reason,
        remediation: skip.remediation,
    }));
    let Some(record) = claim.record else {
        return Ok(AgentTaskRunNextResult {
            value: None,
            exit_code: 0,
            skipped,
            queue_admission,
        });
    };

    execute_claimed_queue_record(record, executor, dispatcher, skipped, queue_admission)
}

fn execute_claimed_queue_record(
    record: AgentTaskRunRecord,
    executor: SharedAgentTaskExecutor,
    dispatcher: impl Fn(
        &Value,
    ) -> Result<
        Option<std::sync::Arc<dyn super::cook::AgentTaskCookAttemptDispatcher>>,
    >,
    skipped: Vec<AgentTaskRunNextSkip>,
    queue_admission: AgentTaskQueueAdmission,
) -> Result<AgentTaskRunNextResult> {
    if record.cook_id().is_some()
        && (record.retry_of().is_some()
            || record
                .execution_scheduling()
                .is_some_and(|scheduling| scheduling.runtime_deferred))
    {
        let store = super::CookRecipeStore::from_current_data_root()?;
        let cook_id = record.cook_id().expect("checked Cook membership");
        let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
        let cook = super::CookService::advance(
            cook_id,
            &record.run_id,
            &dispatcher,
            super::CookRuntime::production(executor.clone(), &store, &lifecycle_store),
        )?;
        let aggregate = agent_task_lifecycle::read_aggregate(&record.run_id).ok();
        return Ok(AgentTaskRunNextResult {
            value: aggregate.map(|aggregate| {
                crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate)
            }),
            exit_code: cook.exit_code,
            skipped,
            queue_admission,
        });
    }

    let result = run_claimed(record.run_id, executor)?;
    Ok(AgentTaskRunNextResult {
        value: Some(crate::agent_task_artifacts::reviewer_facing_aggregate(
            &result.value,
        )),
        exit_code: result.exit_code,
        skipped,
        queue_admission,
    })
}

/// Validate a queued Cook attempt against its durable recipe and return the
/// placement it was routed under. A Lab attempt dispatch owns provider
/// readiness on its runner, so resuming it from the queue (for example after a
/// runtime-admission deferral) must not probe the controller (#17528).
pub(super) fn queued_cook_placement(
    record: &AgentTaskRunRecord,
) -> Result<Option<PlacementDirective>> {
    let Some(cook_id) = record.cook_id() else {
        return Ok(None);
    };
    let recipe = super::load_recipe(cook_id)?;
    super::validate_recipe_attempt_record(&recipe, &record.run_id, record)?;
    let dispatch = &recipe.promotion_transport["attempt_dispatch"];
    if dispatch["kind"] != "lab" {
        return Ok(None);
    }
    Ok(
        serde_json::from_value::<homeboy_lab_contract::ExecutionPlacementDecision>(
            dispatch["execution_placement_decision"].clone(),
        )
        .ok()
        .map(|decision| PlacementDirective::from(&decision)),
    )
}

pub(super) fn execute_exact_queued_intent(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    intent: &super::ExecutionStepIntent,
    executor: SharedAgentTaskExecutor,
    dispatcher: impl Fn(
        &Value,
    ) -> Result<
        Option<std::sync::Arc<dyn super::cook::AgentTaskCookAttemptDispatcher>>,
    >,
    transport: &impl super::ExecutionStepTransport,
) -> Result<i32> {
    let record = agent_task_lifecycle::claim_exact_execution_intent_in_store(
        store,
        intent,
        |record, plan| {
            let placement = queued_cook_placement(record)?;
            transport.queued_preflight(record, plan, intent)?;
            preflight_plan_provider_eligibility(plan, placement.as_ref())
        },
    )?;
    let Some(record) = record else {
        return Ok(0);
    };
    if !record.cook_id().is_some() {
        let plan = agent_task_lifecycle::load_controller_plan_in_store(store, &record.run_id)?;
        if let Some(exit) = transport.dispatch_queued(&record, &plan, intent)? {
            return Ok(exit);
        }
    }
    Ok(execute_claimed_queue_record(
        record,
        executor,
        dispatcher,
        Vec::new(),
        AgentTaskQueueAdmission {
            inspected: 1,
            limit_reached: false,
        },
    )?
    .exit_code)
}

pub(super) fn prepare_reserved_cook_retry(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
    preparation: &super::RetryPreparation,
) -> Result<()> {
    let record = lifecycle_store.read_record(run_id)?;
    if record.retry_of() != Some(preparation.source_run_id.as_str())
        || record.cook_id() != Some(preparation.cook_id.as_str())
    {
        return Err(Error::validation_invalid_argument(
            "retry_preparation",
            "retry preparation does not match its reservation",
            Some(run_id.into()),
            None,
        ));
    }
    let result = lifecycle_store.with_store_lock(|| {
        let recipes = super::CookRecipeStore::for_lifecycle_store(lifecycle_store);
        if source_recipe_revision(&recipes, &preparation.cook_id, &preparation.source_run_id)?
            != preparation.source_recipe_revision
        {
            return Err(Error::validation_invalid_argument(
                "retry_preparation",
                "source recipe attempt changed after retry reservation",
                Some(run_id.into()),
                None,
            ));
        }
        // The first successor write already froze this plan. Repair must not
        // overwrite a conflicting durable plan before recipe/index validation.
        // Once the recipe binds this run, execution owns the controller plan
        // (workspace materialization rewrites it) and the recipe keeps the
        // frozen work, so a re-entered preparation validates against that.
        let bound = recipes
            .load_recipe(&preparation.cook_id)?
            .attempts
            .into_iter()
            .find(|attempt| attempt.run_id == run_id)
            .map(|attempt| attempt.plan);
        let plan_path_exists = lifecycle_store.controller_plan_path(run_id).exists();
        let already_bound = bound.is_some();
        let frozen = match bound {
            Some(plan) => Some(plan),
            None if plan_path_exists => Some(lifecycle_store.read_controller_plan(run_id)?),
            None => None,
        };
        if frozen.is_some_and(|plan| !cook_retry_plans_match(&preparation.plan, &plan)) {
            return Err(Error::validation_invalid_argument(
                "retry_preparation",
                "reserved controller plan differs from the frozen retry preparation",
                Some(run_id.into()),
                None,
            ));
        }
        if !plan_path_exists {
            agent_task_lifecycle::persist_controller_plan_in_store(
                lifecycle_store,
                run_id,
                &preparation.plan,
            )?;
        }
        // A bound attempt may since carry the Cook's pinned base; binding it
        // again would compare that against the unpinned preparation.
        if already_bound {
            return Ok(());
        }
        if preparation.replaces_source_attempt {
            recipes.record_recipe_attempt_replacement_with_plan(
                &preparation.cook_id,
                &preparation.source_run_id,
                run_id,
                &preparation.plan,
            )?;
        } else {
            recipes.record_recipe_retry_attempt(
                &preparation.cook_id,
                preparation.attempt,
                run_id,
                &preparation.plan,
                &preparation.source_run_id,
            )?;
        }
        Ok(())
    });
    if let Err(error) = &result {
        agent_task_lifecycle::record_pre_execution_failure_in_store(
            lifecycle_store,
            run_id,
            &preparation.plan,
            "retry_preparation",
            error,
        )?;
    }
    result?;
    // Publish only recipe-bound attempts to the Cook index. A rejected
    // reservation is still diagnosable by its own run ID.
    lifecycle_store.record_cook_attempt(&preparation.cook_id, preparation.attempt, run_id)?;
    Ok(())
}

/// The reservation freezing the retry's preparation against its source recipe
/// attempt.
fn retry_reservation(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    retry: &CookRetryAttempt,
    source_run_id: &str,
    replaces_source_attempt: bool,
) -> Result<agent_task_lifecycle::RetryReservation> {
    let recipes = super::CookRecipeStore::for_lifecycle_store(lifecycle_store);
    let preparation = super::RetryPreparation {
        cook_id: retry.cook_id.clone(),
        source_run_id: source_run_id.to_string(),
        attempt: retry.attempt,
        replaces_source_attempt,
        source_recipe_revision: source_recipe_revision(&recipes, &retry.cook_id, source_run_id)?,
        plan: retry.plan.clone(),
    };
    let recipe = recipes.load_recipe(&retry.cook_id)?;
    Ok(agent_task_lifecycle::RetryReservation {
        cook_placement: recipe
            .promotion_transport
            .get("attempt_dispatch")
            .filter(|dispatch| !dispatch.is_null())
            .cloned(),
        preparation,
    })
}

fn source_recipe_revision(
    recipes: &super::CookRecipeStore,
    cook_id: &str,
    source_run_id: &str,
) -> Result<String> {
    let recipe = recipes.load_recipe(cook_id)?;
    let source = recipe
        .attempts
        .iter()
        .find(|attempt| attempt.run_id == source_run_id)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "retry_preparation",
                "source attempt is absent from its recipe",
                Some(source_run_id.into()),
                None,
            )
        })?;
    let bytes = serde_json::to_vec(source)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    Ok(homeboy_engine_primitives::content_hash::sha256_hex(&bytes))
}

fn consume_claimed_continuation(
    claim: super::ClaimedCookContinuation,
    executor: SharedAgentTaskExecutor,
    dispatcher: &impl Fn(
        &Value,
    ) -> Result<
        Option<std::sync::Arc<dyn super::cook::AgentTaskCookAttemptDispatcher>>,
    >,
    mut skipped: Vec<AgentTaskRunNextSkip>,
) -> Result<AgentTaskRunNextResult> {
    let store = super::CookRecipeStore::from_current_data_root()?;
    let cook_id = claim.continuation().cook_id.clone();
    let run_id = claim.continuation().run_id.clone();
    let recipe = match store.load_recipe(&cook_id) {
        Ok(recipe) => recipe,
        Err(error) => {
            super::cook_recipe::settle_continuation(
                claim,
                super::cook_recipe::ContinuationDecision::Fail(redacted_continuation_failure(
                    &error,
                )),
            )?;
            skipped.push(continuation_skip(run_id, None, false, error));
            return Ok(unclaimed_continuation_result(skipped));
        }
    };
    let dispatcher_value = recipe.promotion_transport.pointer("/attempt_dispatch/kind");
    let dispatcher_kind = dispatcher_value
        .and_then(Value::as_str)
        .and_then(agent_task_lifecycle::trusted_dispatcher_kind);
    let unsupported_dispatcher_kind = dispatcher_value.is_some() && dispatcher_kind.is_none();
    if let Err(error) = super::cook_attempt_transport(&recipe, &run_id, None, dispatcher)
        .and_then(|transport| super::cook_attempt_request(&recipe, &run_id, &transport))
    {
        super::cook_recipe::settle_continuation(
            claim,
            super::cook_recipe::ContinuationDecision::Fail(redacted_continuation_failure(&error)),
        )?;
        skipped.push(continuation_skip(
            run_id,
            dispatcher_kind,
            unsupported_dispatcher_kind,
            error,
        ));
        return Ok(unclaimed_continuation_result(skipped));
    }
    let exit_code =
        store.consume_claimed_with_dispatcher(claim, dispatcher, |cook_id, run_id| {
            let lifecycle_store =
                crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
            super::CookService::advance(
                cook_id,
                run_id,
                dispatcher,
                super::CookRuntime::production(executor.clone(), &store, &lifecycle_store),
            )
            .map(|result| (result.exit_code, result.value.disposition))
        })?;
    let latest_run_id = agent_task_lifecycle::cook_index(&cook_id)
        .map(|index| index.latest_run_id)
        .unwrap_or(run_id);
    let aggregate = agent_task_lifecycle::read_aggregate(&latest_run_id).ok();
    Ok(AgentTaskRunNextResult {
        value: aggregate
            .map(|aggregate| crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate)),
        exit_code,
        skipped,
        queue_admission: AgentTaskQueueAdmission {
            inspected: 0,
            limit_reached: false,
        },
    })
}

fn unclaimed_continuation_result(skipped: Vec<AgentTaskRunNextSkip>) -> AgentTaskRunNextResult {
    AgentTaskRunNextResult {
        value: None,
        exit_code: 0,
        skipped,
        queue_admission: AgentTaskQueueAdmission {
            inspected: 0,
            limit_reached: false,
        },
    }
}

fn redacted_continuation_failure(error: &Error) -> String {
    format!(
        "Cook continuation admission failed ({})",
        error.code.as_str()
    )
}

fn continuation_skip(
    run_id: String,
    dispatcher_kind: Option<String>,
    unsupported_dispatcher_kind: bool,
    error: Error,
) -> AgentTaskRunNextSkip {
    let submitted_at = agent_task_lifecycle::exact_record(&run_id)
        .ok()
        .map(|record| record.submitted_at);
    let age_seconds = submitted_at.as_deref().and_then(|submitted_at| {
        DateTime::parse_from_rfc3339(submitted_at)
            .ok()
            .map(|submitted_at| {
                (Utc::now() - submitted_at.with_timezone(&Utc))
                    .num_seconds()
                    .max(0)
            })
    });
    AgentTaskRunNextSkip {
        remediation: format!(
            "inspect retained diagnostics with: homeboy agent-task diagnose {run_id} --full"
        ),
        run_id,
        submitted_at,
        age_seconds,
        dispatcher_kind,
        category: if unsupported_dispatcher_kind {
            "cook_continuation_unsupported_dispatcher"
        } else {
            "cook_continuation_preflight_failed"
        }
        .to_string(),
        error_code: error.code.as_str().to_string(),
        summary: "Cook continuation failed admission preflight".to_string(),
        provider_id: None,
        required_environment_variables: Vec::new(),
        reason: "Cook continuation failed admission preflight".to_string(),
    }
}

pub fn resume(
    run_id: String,
    executor: SharedAgentTaskExecutor,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    let recovery_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    agent_task_lifecycle::recover_disconnected_runner_in_store(&recovery_store, &run_id)?;
    if let Some(result) = terminal_run_result(&run_id)? {
        return Ok(result);
    }
    if let Some(recovery) = agent_task_lifecycle::recover_transport_proxy(&run_id)? {
        if let Ok(aggregate) = agent_task_lifecycle::read_aggregate(&recovery.record().run_id) {
            return Ok(AgentTaskRunResult {
                exit_code: aggregate_exit_code(&aggregate),
                value: crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate),
            });
        }
        return Err(transport_proxy_recovery_error(recovery));
    }
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    if let Some(owner) =
        agent_task_lifecycle::take_over_admission_waiting_owner_in_store(&lifecycle_store, &run_id)?
    {
        homeboy_core::log_status!(
            "recover",
            "took {run_id} over from its {}",
            owner.describe()
        );
    }
    agent_task_lifecycle::mark_resuming_in_store(&lifecycle_store, &run_id)?;
    run_claimed(run_id, executor)
}

/// Reconcile a completed run's controller-owned artifact projection without
/// resuming or redispatching provider execution.
pub use agent_task_lifecycle::reconcile_terminal_artifact_projection;

/// Replay an authenticated terminal runner snapshot without resuming provider work.
pub use agent_task_lifecycle::recover_terminal_transport_proxy_evidence;

pub fn terminal_transport_recovery_required(run_id: &str) -> bool {
    agent_task_lifecycle::read_aggregate(run_id).map_or(true, |aggregate| {
        aggregate.outcomes.is_empty()
            && (aggregate.totals.queued
                + aggregate.totals.running
                + aggregate.totals.blocked
                + aggregate.totals.skipped
                + aggregate.totals.succeeded
                + aggregate.totals.failed
                + aggregate.totals.cancelled
                + aggregate.totals.timed_out
                + aggregate.totals.candidate_recoverable
                + aggregate.totals.recoverable_candidates)
                > 0
    })
}

/// Return durable terminal evidence instead of attempting to transition a
/// completed child run back into execution during controller reconciliation.
pub fn terminal_run_result(run_id: &str) -> Result<Option<AgentTaskRunResult<AgentTaskAggregate>>> {
    let record = agent_task_lifecycle::reconcile_status(run_id)?;
    terminal_run_result_for_record(record, true)
}

/// Read terminal evidence without consulting runner authority. Daemon job
/// reconciliation calls this while runner status itself is being resolved.
pub(crate) fn persisted_terminal_run_result(
    run_id: &str,
) -> Result<Option<AgentTaskRunResult<AgentTaskAggregate>>> {
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    // Terminal-evidence reconciliation asks this of every active job; only a
    // run with a terminal result is worth the full record read.
    if !has_terminal_result(lifecycle_store.read_run_state(run_id)?) {
        return Ok(None);
    }
    let record = lifecycle_store.read_record_bounded(run_id)?;
    terminal_run_result_for_record(record, false)
}

pub(crate) fn has_terminal_result(state: homeboy_lifecycle_contract::RunExecutionState) -> bool {
    matches!(
        state,
        homeboy_lifecycle_contract::RunExecutionState::Succeeded
            | homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable
            | homeboy_lifecycle_contract::RunExecutionState::PartialFailure
            | homeboy_lifecycle_contract::RunExecutionState::Failed
            | homeboy_lifecycle_contract::RunExecutionState::Cancelled
    )
}

fn terminal_run_result_for_record(
    record: agent_task_lifecycle::AgentTaskRunRecord,
    recover_missing_aggregate: bool,
) -> Result<Option<AgentTaskRunResult<AgentTaskAggregate>>> {
    if !has_terminal_result(record.state()) {
        return Ok(None);
    }

    let aggregate = match agent_task_lifecycle::read_aggregate(&record.run_id) {
        Ok(aggregate) => aggregate,
        Err(_) if recover_missing_aggregate => {
            // A terminal Lab result may have been persisted before its typed
            // aggregate projection. Reconcile only that recorded terminal
            // evidence; never resume or rerun the provider for this path.
            agent_task_lifecycle::recover_terminal_transport_proxy_evidence(&record.run_id)?;
            agent_task_lifecycle::read_aggregate(&record.run_id).map_err(|_| {
        Error::validation_invalid_argument(
            "run_id",
            format!(
                "agent-task run '{}' is terminal with state {:?} but has no durable aggregate evidence",
                record.run_id, record.state()
            ),
            Some(record.run_id.clone()),
            Some(vec![format!(
                "retry the child with: homeboy agent-task retry {} --run",
                record.run_id
            )]),
        )
            })?
        }
        Err(error) => return Err(error),
    };
    Ok(Some(AgentTaskRunResult {
        exit_code: terminal_record_exit_code(&record.state(), &aggregate),
        value: crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate),
    }))
}

/// Exit code for a run that is already terminal. The run record's own state
/// is authoritative: every terminal state other than Succeeded is
/// unsuccessful by contract (see `RunExecutionState`), including the
/// recoverable ones that still hold a candidate or resumable work, even when
/// the stored aggregate tallies no failed outcome. Without this,
/// `agent-task recover` on a CandidateRecoverable run exited 0 and reported
/// success while nothing had been promoted (Extra-Chill/homeboy#15393).
fn terminal_record_exit_code(
    state: &homeboy_lifecycle_contract::RunExecutionState,
    aggregate: &AgentTaskAggregate,
) -> i32 {
    match state {
        homeboy_lifecycle_contract::RunExecutionState::Succeeded => aggregate_exit_code(aggregate),
        _ => 1,
    }
}

/// Refuse a retry that would silently move a Lab-required run onto the
/// controller.
///
/// A retry successor carries no routing decision of its own, so submission
/// stamps it controller-local and the queued run then admits the provider
/// route against this controller's catalog and credentials. For a run whose
/// durable decision *required* Lab with no local fallback, that both breaks
/// the recorded placement contract and fails with a misleading provider error
/// (for example a model the controller's runtime does not serve), after the
/// controller has already spent its readiness probe budget
/// (Extra-Chill/homeboy#15198). Refuse up front and name the runner instead.
///
/// This matches the explicit-local-continuation rule, which already refuses to
/// move a Lab-required placement onto the controller. A process that already
/// selected Lab placement is not moving the run, and generic Lab command
/// replays own their own Lab route, so neither is affected.
fn lab_placed_retry_refusal(
    source: &AgentTaskRunRecord,
    source_plan: &AgentTaskPlan,
    current_placement_is_lab: bool,
) -> Option<Error> {
    use homeboy_lab_contract::{EffectiveExecutionPlacement, ExecutionPlacementRequirement};

    if current_placement_is_lab
        || source_plan
            .metadata
            .get("generic_lab_command_replay")
            .is_some()
    {
        return None;
    }
    let decision = source.execution_placement_decision()?;
    if decision.selected != EffectiveExecutionPlacement::Lab
        || decision.required != ExecutionPlacementRequirement::Lab
        || decision.fallback.local_allowed
    {
        return None;
    }
    let runner = decision
        .runner
        .as_ref()
        .map(|runner| runner.runner_id.clone())
        .or_else(|| source.runner_id().map(str::to_string))
        .unwrap_or_else(|| "its Lab runner".to_string());
    let mut error = Error::validation_invalid_argument(
        "placement",
        format!(
            "run {} required Lab placement on `{runner}` with no local fallback; retrying it would re-admit and execute the provider route on this controller instead, so the retry was refused",
            source.run_id
        ),
        Some(source.run_id.clone()),
        None,
    )
    .with_hint(format!(
        "Start a fresh Lab Cook for the same task (`homeboy agent-task cook ... --placement lab`) so it is admitted and executed on `{runner}`."
    ));
    error.details["source_placement"] = serde_json::json!({
        "decision_id": decision.decision_id,
        "required": "lab",
        "selected": "lab",
        "runner_id": runner,
        "local_allowed": false,
    });
    Some(error)
}

/// An explicit, operator-authorized provider-route change for a new Cook
/// attempt. The original recipe remains the authority for every non-route input.
#[derive(Debug, Clone, Default)]
pub struct CookProviderRouteOverride {
    pub backend: Option<String>,
    pub selector: Option<String>,
    pub model: Option<String>,
    pub acknowledge_model_override: bool,
}

impl CookProviderRouteOverride {
    pub fn is_empty(&self) -> bool {
        self.backend.is_none()
            && self.selector.is_none()
            && self.model.is_none()
            && !self.acknowledge_model_override
    }
}

/// Optional inputs for [`retry`]. Every field defaults to the plain retry.
#[derive(Default)]
pub struct AgentTaskRetryOptions<'a> {
    /// Requested id for the reserved successor run.
    pub new_run_id: Option<&'a str>,
    /// Whether the caller intends to run the reserved successor.
    pub run: bool,
    /// Retry even when the source run is not in a retryable state.
    pub force: bool,
    /// Explicit operator-approved provider timeout increase. It is persisted in
    /// the append-only Cook recipe before the provider can be dispatched.
    pub timeout_override_ms: Option<u64>,
    /// Explicit provider-route change for the new Cook attempt. An empty
    /// override is the plain retry.
    pub provider_route_override: Option<CookProviderRouteOverride>,
    /// Revalidation of the persisted action before any retry reservation.
    ///
    /// Generic Lab replays need controller-owned workspace validation that this
    /// crate cannot perform. Without a preflight they are rejected; the Lab
    /// route supplies that validation here before any retry reservation or Cook
    /// recovery can mutate durable state.
    pub preflight: Option<&'a dyn Fn(&AgentTaskPlan) -> Result<()>>,
}

fn reject_generic_lab_command_replay(plan: &AgentTaskPlan) -> Result<()> {
    if plan.metadata.get("generic_lab_command_replay").is_some() {
        return Err(Error::validation_invalid_argument(
            "generic_lab_command_replay",
            "generic Lab replay requires controller workspace preflight",
            Some(plan.plan_id.clone()),
            None,
        ));
    }
    Ok(())
}

pub fn retry(
    run_id: &str,
    options: AgentTaskRetryOptions<'_>,
) -> Result<AgentTaskRetryServiceResult> {
    let AgentTaskRetryOptions {
        new_run_id,
        run,
        force,
        timeout_override_ms,
        provider_route_override,
        preflight,
    } = options;
    let preflight = preflight.unwrap_or(&reject_generic_lab_command_replay);
    let route_override = provider_route_override
        .as_ref()
        .filter(|route| !route.is_empty());
    if let Some(route) = route_override {
        if route
            .model
            .as_deref()
            .is_some_and(|model| model.trim().is_empty())
        {
            return Err(Error::validation_invalid_argument(
                "model",
                "a retry model override must be non-empty",
                None,
                None,
            ));
        }
        if route.model.is_some() != route.acknowledge_model_override {
            return Err(Error::validation_invalid_argument(
                "acknowledge-model-override",
                "a retry model override requires explicit --model and --acknowledge-model-override together",
                None,
                None,
            ));
        }
    }
    // One lifecycle store for the whole retry. Reserving the successor,
    // proving the reservation is exact, persisting the controller plan, and
    // binding the Cook attempt are one durable lineage: a successor reserved in
    // one installation and bound in another is a retry that cannot be proved to
    // own the work it replaces (#7505).
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let source = lifecycle_store.read_record(run_id)?;
    let mut source_plan =
        agent_task_lifecycle::load_controller_plan_in_store(&lifecycle_store, &source.run_id)?;
    let cook_retry = retry_admission_in_store(&lifecycle_store, &source, false, false)?;
    // A published Cook whose controller worktree was reaped is rebuilt for the
    // successor below; its source checkout cannot be restored or preflighted.
    let rebuilds_published = match &cook_retry {
        Some(retry) => super::cook_published_workspace::rebuilds_for_retry(
            &lifecycle_store,
            &retry.cook_id,
            &retry.plan,
        )?,
        None => false,
    };
    if !rebuilds_published {
        agent_task_lifecycle::restore_retry_plan_workspace_in_store(
            &lifecycle_store,
            &mut source_plan,
        )?;
        preflight(&source_plan)?;
    }
    let unmaterialized_admission = source.state().is_terminal()
        && agent_task_lifecycle::is_unmaterialized_cook_admission(&source);
    // Recipe-owned retries freeze their admitted dispatch in the execution
    // intent. Only generic retries still risk silently executing locally.
    if !unmaterialized_admission && cook_retry.is_none() {
        if let Some(error) = lab_placed_retry_refusal(
            &source,
            &source_plan,
            homeboy_core::parsed_command_preflight::captured_result().is_some_and(|result| {
                result.placement.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab
            }),
        ) {
            return Err(error);
        }
    }
    if unmaterialized_admission {
        return Err(agent_task_lifecycle::unmaterialized_cook_retry_error(
            &source,
        ));
    }
    let recovered_replacement = lifecycle_store.with_store_lock(|| {
        let Some(mut cook_retry) = retryable_cook_attempt(&lifecycle_store, &source)? else {
            return Ok(None);
        };
        if let Some(replay) = source_plan.metadata.get("generic_lab_command_replay") {
            cook_retry.plan.metadata["generic_lab_command_replay"] = replay.clone();
        }
        if route_override.is_some() && cook_retry.recipe_replacement {
            return Err(Error::validation_invalid_argument(
                "provider-route",
                "provider-route override cannot alter an already persisted Cook retry recipe entry",
                Some(source.run_id.clone()),
                None,
            ));
        }
        if let Some(timeout_ms) = timeout_override_ms {
            apply_cook_timeout_override(&lifecycle_store, &source, &mut cook_retry, timeout_ms)?;
        }
        if let Some(route_override) = route_override {
            apply_cook_provider_route_override(&source, &mut cook_retry.plan, route_override)?;
        }
        if !cook_retry.recipe_replacement {
            return Ok(None);
        }
        let retry_run_id = cook_retry
            .pending_run_id
            .as_deref()
            .expect("recipe replacement has a run id");
        let lifecycle_missing =
            !agent_task_lifecycle::run_record_exists_in_store(&lifecycle_store, retry_run_id)?;
        if lifecycle_missing {
            let recipes = super::CookRecipeStore::for_lifecycle_store(&lifecycle_store);
            let recipe = recipes.load_recipe(&cook_retry.cook_id)?;
            let edge = recipe
                .attempts
                .iter()
                .find(|attempt| attempt.run_id == retry_run_id)
                .and_then(|attempt| attempt.lineage.as_ref())
                .ok_or_else(|| {
                    Error::validation_invalid_argument(
                        "retry_preparation",
                        "recipe-owned replacement has no durable source edge",
                        Some(retry_run_id.to_string()),
                        None,
                    )
                })?;
            let reservation_source = lifecycle_store.read_record(&edge.source_run_id)?;
            let reservation = retry_reservation(
                &lifecycle_store,
                &cook_retry,
                &reservation_source.run_id,
                edge.kind == super::CookLineageKind::Replacement,
            )?;
            let preparation = reservation.preparation.clone();
            agent_task_lifecycle::retry_with_force_and_metadata_and_preflight_in_store(
                &lifecycle_store,
                &reservation_source.run_id,
                Some(retry_run_id),
                force || preparation.replaces_source_attempt,
                reservation,
                &preflight,
            )?;
            prepare_reserved_cook_retry(&lifecycle_store, retry_run_id, &preparation)?;
            lifecycle_store.advance_retry_lineage(retry_run_id, |lineage| {
                lineage.recipe_recovered_from = Some(source.run_id.clone());
            })?;
        }
        Ok(Some(
            agent_task_lifecycle::reconcile_status_in_store(
                &lifecycle_store,
                retry_run_id,
                agent_task_lifecycle::AgentTaskStatusOptions::default(),
                false,
            )?
            .record,
        ))
    })?;
    if let Some(record) = recovered_replacement {
        let run = run && !record.state().is_terminal();
        return Ok(AgentTaskRetryServiceResult {
            record,
            run,
            created: false,
        });
    }
    let mut cook_retry = retry_admission_in_store(&lifecycle_store, &source, false, false)?;
    if let (Some(retry), Some(replay)) = (
        &mut cook_retry,
        source_plan.metadata.get("generic_lab_command_replay"),
    ) {
        retry.plan.metadata["generic_lab_command_replay"] = replay.clone();
    }
    if route_override.is_some() && cook_retry.is_none() {
        return Err(Error::validation_invalid_argument(
            "provider-route",
            "provider-route overrides require a retryable durable Cook attempt",
            Some(source.run_id.clone()),
            None,
        ));
    }
    if let (Some(cook_retry), Some(timeout_ms)) = (&mut cook_retry, timeout_override_ms) {
        apply_cook_timeout_override(&lifecycle_store, &source, cook_retry, timeout_ms)?;
    }
    if let (Some(cook_retry), Some(route_override)) = (&mut cook_retry, route_override) {
        apply_cook_provider_route_override(&source, &mut cook_retry.plan, route_override)?;
    }
    if let Some(retry) = &mut cook_retry {
        let recipe = super::cook_recipe::CookRecipeStore::for_lifecycle_store(&lifecycle_store)
            .load_recipe(&retry.cook_id)?;
        if let Some((pr, publication)) =
            super::cook_recovery::latest_published_attempt(&lifecycle_store, &recipe)?
        {
            let owner = retry
                .pending_run_id
                .clone()
                .or_else(|| new_run_id.map(str::to_string))
                .unwrap_or_else(|| format!("{}-retry", source.run_id));
            super::cook_published_workspace::PublishedWorkspace {
                recipe: &recipe,
                pr: &pr,
                publication: &publication,
            }
            .materialize(&mut retry.plan, &owner)?;
        }
        agent_task_lifecycle::restore_retry_plan_workspace_in_store(
            &lifecycle_store,
            &mut retry.plan,
        )?;
    }
    let record = match cook_retry {
        Some(cook_retry) => {
            let discovered_run_id =
                agent_task_lifecycle::find_unbound_cook_retry_successor_in_store(
                    &lifecycle_store,
                    &source.run_id,
                    &cook_retry.cook_id,
                    cook_retry.attempt,
                    &cook_retry.plan,
                )?
                .map(|record| record.run_id);
            let mut retry_run_id = cook_retry
                .pending_run_id
                .as_deref()
                .or(new_run_id)
                .map(str::to_string)
                .or(discovered_run_id)
                .unwrap_or_else(|| {
                    // All concurrent retries of one Cook attempt must reserve
                    // the same lifecycle successor before claim reconciliation.
                    format!("{}-retry", source.run_id)
                });
            let retry_exists =
                agent_task_lifecycle::run_record_exists_in_store(&lifecycle_store, &retry_run_id)?;
            if retry_exists
                && !is_exact_retry_reservation(
                    &lifecycle_store,
                    &source,
                    &cook_retry.plan,
                    &retry_run_id,
                )?
                && !is_pending_local_cook_retry_reservation(
                    &lifecycle_store,
                    &source,
                    &retry_run_id,
                )?
            {
                return Err(Error::validation_invalid_argument(
                    "new_run_id",
                    "retry run id is not the durable retry reservation for this Cook attempt",
                    Some(retry_run_id),
                    None,
                ));
            }
            // The lifecycle record is the durable reservation. It writes retry_of
            // before recipe/index binding, so recovery can prove ownership without
            // adopting an unrelated same-plan run.
            let mut created = false;
            if !retry_exists {
                let reservation = reserve_cook_retry_lifecycle(
                    &lifecycle_store,
                    &source,
                    &cook_retry,
                    &retry_run_id,
                    force || cook_retry.replaces_source_attempt,
                    &preflight,
                )?;
                retry_run_id = reservation.run_id;
                created = reservation.created;
            }
            // Recipe and index are one Cook-owned binding boundary. Serialize
            // concurrent claim observers so neither can overwrite the other's
            // append-only recipe revision between its read and write.
            let reservation = lifecycle_store.read_record(&retry_run_id)?;
            let execution = super::current_execution_intent(&lifecycle_store, &reservation)?
                .ok_or_else(|| {
                    Error::internal_unexpected("Cook retry reservation has no execution intent")
                })?;
            let super::ExecutionStepMode::QueuedRun {
                retry_preparation: Some(preparation),
            } = execution.mode
            else {
                return Err(Error::internal_unexpected(
                    "Cook retry execution intent has no frozen preparation",
                ));
            };
            prepare_reserved_cook_retry(&lifecycle_store, &retry_run_id, &preparation)?;
            // `status` is this call with `Default::default()` and `exact = false`,
            // resolved against an ambient store. Same read, explicit root.
            let record = agent_task_lifecycle::reconcile_status_in_store(
                &lifecycle_store,
                &retry_run_id,
                agent_task_lifecycle::AgentTaskStatusOptions::default(),
                false,
            )?
            .record;
            if record.state().is_terminal() {
                return Ok(AgentTaskRetryServiceResult {
                    record,
                    run: false,
                    created,
                });
            }
            return Ok(AgentTaskRetryServiceResult {
                record,
                run,
                created,
            });
        }
        None => agent_task_lifecycle::retry_with_force_and_preflight_in_store(
            &lifecycle_store,
            &source.run_id,
            new_run_id,
            force,
            &preflight,
        )?,
    };
    Ok(AgentTaskRetryServiceResult {
        record,
        run,
        created: false,
    })
}

fn apply_cook_timeout_override(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
    retry: &mut CookRetryAttempt,
    timeout_ms: u64,
) -> Result<()> {
    let aggregate = lifecycle_store.read_aggregate(&source.run_id)?;
    let timeout_outcome = aggregate.outcomes.iter().find(|outcome| {
        outcome.status == AgentTaskOutcomeStatus::Timeout
            || outcome.failure_classification == Some(AgentTaskFailureClassification::Timeout)
            || outcome
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.class == "agent_task.provider_timeout")
    });
    let Some(timeout_outcome) = timeout_outcome else {
        return Err(Error::validation_invalid_argument(
            "timeout-ms",
            "Cook timeout override requires a terminal provider timeout",
            Some(source.run_id.clone()),
            None,
        ));
    };
    if agent_task_lifecycle::has_active_provider_execution_in_store(
        lifecycle_store,
        &source.run_id,
    )? {
        return Err(Error::validation_invalid_argument(
            "timeout-ms",
            "timed-out provider still owns the execution; wait for it to exit before retrying",
            Some(source.run_id.clone()),
            Some(vec![format!(
                "homeboy agent-task diagnose {} --full",
                source.run_id
            )]),
        ));
    }

    if let Some(existing) = retry.plan.metadata["cook_timeout_overrides"]
        .as_array()
        .and_then(|overrides| {
            overrides
                .iter()
                .rev()
                .find(|entry| entry["source_run_id"] == source.run_id)
        })
    {
        if existing["timeout_ms"].as_u64() == Some(timeout_ms) {
            return Ok(());
        }
        return Err(Error::validation_invalid_argument(
            "timeout-ms",
            "this Cook retry already has a different durable timeout override",
            Some(existing["timeout_ms"].to_string()),
            None,
        ));
    }

    let diagnostic_timeout_ms = timeout_outcome
        .diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.data["timeout_ms"].as_u64())
        .max();
    let previous_timeout_ms = retry
        .plan
        .tasks
        .iter()
        .map(|task| {
            crate::agent_task_timeout::effective_provider_timeout_ms(
                task.limits.timeout_ms.or(retry.plan.options.timeout_ms),
                task.limits.max_runtime_ms,
            )
        })
        .chain(diagnostic_timeout_ms)
        .max()
        .unwrap_or(crate::agent_task_timeout::DEFAULT_PROVIDER_TIMEOUT_MS);
    if timeout_ms <= previous_timeout_ms {
        return Err(Error::validation_invalid_argument(
            "timeout-ms",
            format!(
                "Cook timeout override must increase the prior provider timeout of {previous_timeout_ms}ms"
            ),
            Some(timeout_ms.to_string()),
            None,
        ));
    }

    let recipe = super::load_recipe(&retry.cook_id)?;
    let budget: AgentTaskExecutionBudget = serde_json::from_value(
        recipe.retry_budget["execution_budget"].clone(),
    )
    .map_err(|error| {
        Error::validation_invalid_argument(
            "cook_recipe.retry_budget.execution_budget",
            format!("durable Cook execution budget is invalid: {error}"),
            Some(retry.cook_id.clone()),
            None,
        )
    })?;
    if budget.remaining_deadline_ms(crate::agent_task_timeout::now_unix_ms()) == Some(0) {
        return Err(Error::validation_invalid_argument(
            "timeout-ms",
            "Cook timeout override cannot extend an expired durable execution deadline",
            Some(source.run_id.clone()),
            None,
        ));
    }
    let mut executions_used = 0u32;
    let mut scheduler_retries_used = 0u32;
    let mut provider_rotations_used = 0u32;
    let mut semantic_attempts = std::collections::BTreeSet::new();
    for attempt in &recipe.attempts {
        semantic_attempts.insert(attempt.attempt);
        if let Ok(record) = lifecycle_store.read_record(&attempt.run_id) {
            executions_used = executions_used
                .saturating_add(u32::try_from(record.provider_executions_consumed()).unwrap_or(0));
        }
        if let Ok(aggregate) = lifecycle_store.read_aggregate(&attempt.run_id) {
            scheduler_retries_used = scheduler_retries_used.saturating_add(
                aggregate
                    .outcomes
                    .iter()
                    .flat_map(|outcome| &outcome.diagnostics)
                    .filter(|diagnostic| diagnostic.class == "agent_task.retry_attempt")
                    .count()
                    .try_into()
                    .unwrap_or(u32::MAX),
            );
            provider_rotations_used = provider_rotations_used.saturating_add(
                aggregate
                    .outcomes
                    .iter()
                    .filter_map(super::cook_pre_execution::provider_rotation_attempts)
                    .map(|attempts| attempts.len().saturating_sub(1) as u32)
                    .fold(0, u32::saturating_add),
            );
        }
    }
    let semantic_retries_used = semantic_attempts.len().saturating_sub(1) as u32;
    let same_provider_retries_used = scheduler_retries_used.saturating_add(semantic_retries_used);
    let remaining_executions = budget
        .max_provider_executions
        .saturating_sub(executions_used);
    let remaining_retries = budget
        .max_same_provider_retries
        .saturating_sub(same_provider_retries_used);
    let remaining_rotations = budget
        .max_provider_rotations
        .saturating_sub(provider_rotations_used);
    if remaining_executions == 0 || remaining_retries == 0 {
        return Err(Error::validation_invalid_argument(
            "timeout-ms",
            "Cook timeout override cannot exceed the durable provider retry budget",
            Some(source.run_id.clone()),
            None,
        ));
    }

    apply_timeout_override_to_plan(
        &mut retry.plan,
        &source.run_id,
        previous_timeout_ms,
        timeout_ms,
        remaining_executions,
        remaining_retries,
        remaining_rotations,
    )?;
    Ok(())
}

fn apply_cook_provider_route_override(
    source: &agent_task_lifecycle::AgentTaskRunRecord,
    plan: &mut AgentTaskPlan,
    override_: &CookProviderRouteOverride,
) -> Result<()> {
    if override_.is_empty() {
        return Ok(());
    }
    if !plan.metadata.is_null() && !plan.metadata.is_object() {
        return Err(Error::validation_invalid_argument(
            "cook_plan.metadata",
            "durable Cook plan metadata must be an object before recording a provider-route override",
            Some(source.run_id.clone()),
            None,
        ));
    }
    if plan.metadata["cook_provider_route_overrides"] != Value::Null
        && !plan.metadata["cook_provider_route_overrides"].is_array()
    {
        return Err(Error::validation_invalid_argument(
            "cook_plan.metadata.cook_provider_route_overrides",
            "durable Cook provider-route override history must be an array",
            Some(source.run_id.clone()),
            None,
        ));
    }
    if plan.metadata["cook_retry_policy"] != Value::Null
        && !plan.metadata["cook_retry_policy"].is_object()
    {
        return Err(Error::validation_invalid_argument(
            "cook_plan.metadata.cook_retry_policy",
            "durable Cook retry policy must be an object before recording a provider-route override",
            Some(source.run_id.clone()),
            None,
        ));
    }
    if plan.metadata["cook_retry_policy"]["route"] != Value::Null
        && !plan.metadata["cook_retry_policy"]["route"].is_object()
    {
        return Err(Error::validation_invalid_argument(
            "cook_plan.metadata.cook_retry_policy.route",
            "durable Cook retry route policy must be an object before recording a provider-route override",
            Some(source.run_id.clone()),
            None,
        ));
    }
    let requested = json!({
        "backend": override_.backend,
        "selector": override_.selector,
        "model": override_.model,
        "acknowledge_model_override": override_.acknowledge_model_override,
    });
    if let Some(existing) = plan.metadata["cook_provider_route_overrides"]
        .as_array()
        .and_then(|overrides| {
            overrides
                .iter()
                .rev()
                .find(|entry| entry["source_run_id"] == source.run_id)
        })
    {
        if existing["requested"] == requested {
            return Ok(());
        }
        return Err(Error::validation_invalid_argument(
            "provider-route",
            "this Cook retry already has a different durable provider-route override",
            Some(source.run_id.clone()),
            None,
        ));
    }
    let (old_route, new_route) = {
        let task = plan.tasks.first_mut().ok_or_else(|| {
            Error::validation_invalid_argument(
                "provider-route",
                "durable Cook attempt has no provider task to reroute",
                Some(source.run_id.clone()),
                None,
            )
        })?;
        let old_route = json!({
            "backend": task.executor.backend,
            "selector": task.executor.selector,
            "model": task.executor.model,
        });
        if let Some(backend) = &override_.backend {
            task.executor.backend = backend.clone();
        }
        if let Some(selector) = &override_.selector {
            task.executor.selector = Some(selector.clone());
        }
        if let Some(model) = &override_.model {
            task.executor.model = Some(model.clone());
        }
        if let Some(selection) = task.executor.runtime_selection.as_mut() {
            if override_.backend.is_some() {
                selection.executor_backend = override_.backend.clone();
            }
            if override_.selector.is_some() {
                selection.executor_provider_id = override_.selector.clone();
            }
            if override_.model.is_some() {
                selection.model = override_.model.clone();
            }
        }
        let new_route = json!({
            "backend": task.executor.backend,
            "selector": task.executor.selector,
            "model": task.executor.model,
        });
        (old_route, new_route)
    };

    let pin_route = override_.model.is_some() && override_.acknowledge_model_override;
    if pin_route {
        // A pinned route carries no rotation, so readiness routing cannot
        // substitute a configured entry for the acknowledged model (#15837).
        plan.options.rotation = None;
        plan.options.execution_budget.max_provider_rotations = 0;
    }
    if plan.metadata.is_null() {
        plan.metadata = json!({});
    }
    plan.metadata["cook_retry_policy"]["route"]["effective"] = new_route.clone();
    plan.metadata["cook_retry_policy"]["route"]["fallback"] = json!({
        "mode": if plan.options.execution_budget.max_provider_rotations == 0 { "pinned" } else { "rotatable" },
        "enabled": plan.options.execution_budget.max_provider_rotations > 0,
        "model_override_acknowledged": pin_route,
    });
    plan.metadata
        .as_object_mut()
        .expect("Cook plan metadata is an object")
        .entry("cook_provider_route_overrides")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .expect("Cook provider route override history is an array")
        .push(json!({
            "schema": "homeboy/agent-task-cook-provider-route-override/v1",
            "source_run_id": source.run_id,
            "requested": requested,
            "old_route": old_route,
            "new_route": new_route,
            "rotation": {
                "model_override_acknowledged": pin_route,
                "max_provider_rotations": plan.options.execution_budget.max_provider_rotations,
            },
            "authority": "operator provider-route override",
        }));
    plan.rebuild_homeboy_plan();
    Ok(())
}

fn apply_timeout_override_to_plan(
    plan: &mut AgentTaskPlan,
    source_run_id: &str,
    previous_timeout_ms: u64,
    timeout_ms: u64,
    remaining_executions: u32,
    remaining_retries: u32,
    remaining_rotations: u32,
) -> Result<()> {
    if !plan.metadata.is_null() && !plan.metadata.is_object() {
        return Err(Error::validation_invalid_argument(
            "cook_plan.metadata",
            "durable Cook plan metadata must be an object before recording a timeout override",
            Some(source_run_id.to_string()),
            None,
        ));
    }
    if plan.metadata["cook_timeout_overrides"] != Value::Null
        && !plan.metadata["cook_timeout_overrides"].is_array()
    {
        return Err(Error::validation_invalid_argument(
            "cook_plan.metadata.cook_timeout_overrides",
            "durable Cook timeout override history must be an array",
            Some(source_run_id.to_string()),
            None,
        ));
    }
    plan.options.timeout_ms = Some(timeout_ms);
    plan.options.execution_budget.max_provider_executions = remaining_executions;
    plan.options.execution_budget.max_same_provider_retries = remaining_retries.saturating_sub(1);
    plan.options.execution_budget.max_provider_rotations = remaining_rotations;
    for task in &mut plan.tasks {
        task.limits.timeout_ms = Some(timeout_ms);
    }
    let timeout_override = json!({
        "schema": "homeboy/agent-task-cook-timeout-override/v1",
        "source_run_id": source_run_id,
        "previous_timeout_ms": previous_timeout_ms,
        "timeout_ms": timeout_ms,
        "authority": "operator --timeout-ms",
        "remaining_provider_executions": remaining_executions,
        "remaining_same_provider_retries_after_reservation": remaining_retries.saturating_sub(1),
        "remaining_provider_rotations": remaining_rotations,
    });
    if plan.metadata.is_null() {
        plan.metadata = json!({});
    }
    plan.metadata
        .as_object_mut()
        .expect("plan metadata is an object")
        .entry("cook_timeout_overrides")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .expect("cook_timeout_overrides is an array")
        .push(timeout_override);
    plan.rebuild_homeboy_plan();
    Ok(())
}

struct CookRetryReservation {
    run_id: String,
    created: bool,
}

#[cfg(test)]
pub(super) fn reserve_cook_retry_for_test(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    source_run_id: &str,
    retry_run_id: &str,
) -> Result<AgentTaskRunRecord> {
    let source = store.read_record(source_run_id)?;
    let retry = retryable_cook_attempt(store, &source)?
        .ok_or_else(|| Error::internal_unexpected("fixture has no Cook retry"))?;
    let reservation = reserve_cook_retry_lifecycle(
        store,
        &source,
        &retry,
        retry_run_id,
        retry.replaces_source_attempt,
        &|_| Ok(()),
    )?;
    store.read_record(&reservation.run_id)
}

fn reserve_cook_retry_lifecycle(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
    retry: &CookRetryAttempt,
    retry_run_id: &str,
    force: bool,
    preflight: &dyn Fn(&AgentTaskPlan) -> Result<()>,
) -> Result<CookRetryReservation> {
    super::cook::ensure_cook_attempt_admitted(lifecycle_store, &retry.cook_id)?;
    let operation_key = format!("retry:{}:{}", retry.cook_id, retry.attempt);
    match agent_task_lifecycle::claim_cook_operation_in_store(
        lifecycle_store,
        &source.run_id,
        &operation_key,
        Duration::from_secs(30),
    )? {
        agent_task_lifecycle::ClaimOutcome::Acquired(_lease) => {
            // The Cook operation claim coordinates recipe/index binding; the
            // lifecycle retry lock also makes the first durable successor
            // idempotent across concurrent controllers and processes.
            let existed_before_claim =
                agent_task_lifecycle::run_record_exists_in_store(lifecycle_store, retry_run_id)?;
            let reservation = retry_reservation(
                lifecycle_store,
                retry,
                &source.run_id,
                retry.replaces_source_attempt,
            )?;
            let reserved =
                agent_task_lifecycle::retry_with_force_and_metadata_and_preflight_in_store(
                    lifecycle_store,
                    &source.run_id,
                    Some(retry_run_id),
                    force,
                    reservation,
                    preflight,
                )?;
            let result = json!({ "run_id": retry_run_id });
            if let Err(error) = _lease.complete(result) {
                // The successor is the durable side effect. Once it is bound,
                // the reservation stands; the claim's lease expires and the
                // next retry completes it idempotently. The claim itself can no
                // longer vanish under a stale source-record write: every
                // record write is fenced on its revision (#15718).
                let recovered = agent_task_lifecycle::find_unbound_cook_retry_successor_in_store(
                    lifecycle_store,
                    &source.run_id,
                    &retry.cook_id,
                    retry.attempt,
                    &retry.plan,
                )?;
                if recovered.as_ref().map(|record| record.run_id.as_str()) != Some(retry_run_id) {
                    return Err(error);
                }
            }
            Ok(CookRetryReservation {
                run_id: retry_run_id.to_string(),
                created: !existed_before_claim && reserved.run_id == retry_run_id,
            })
        }
        agent_task_lifecycle::ClaimOutcome::AlreadyCompleted(result) => {
            let recorded_run_id = result["run_id"].as_str().ok_or_else(|| {
                Error::internal_unexpected("completed Cook retry claim has no run id")
            })?;
            Ok(CookRetryReservation {
                run_id: recorded_run_id.to_string(),
                created: false,
            })
        }
        agent_task_lifecycle::ClaimOutcome::LeaseHeld => {
            // The winner writes its lifecycle reservation before completing the
            // claim. Re-read through the indexed successor path on the next
            // retry rather than allocating a competing run id.
            // Controller admission can take up to the normal local lease
            // handoff window. Bound the observer wait above that window so a
            // crashed winner remains recoverable rather than waiting forever.
            for _ in 0..2_000 {
                if let Some(record) =
                    agent_task_lifecycle::find_unbound_cook_retry_successor_in_store(
                        lifecycle_store,
                        &source.run_id,
                        &retry.cook_id,
                        retry.attempt,
                        &retry.plan,
                    )?
                {
                    return Ok(CookRetryReservation {
                        run_id: record.run_id,
                        created: false,
                    });
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(Error::validation_invalid_argument(
                "run_id",
                "Cook retry reservation is still being finalized",
                Some(source.run_id.clone()),
                None,
            ))
        }
    }
}

/// A manually approved retry of a Cook-owned failure with no candidate evidence
/// remains an append-only Cook attempt. The durable recipe authenticates source
/// ownership; the Cook index prevents a failed provider retry from superseding
/// an already-promotable sibling candidate.
fn retryable_cook_attempt(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<Option<CookRetryAttempt>> {
    let Some(cook_id) = source.cook_id() else {
        return Ok(None);
    };
    agent_task_lifecycle::reject_retired_attempt_evidence(
        lifecycle_store,
        Some(source),
        None,
        &source.run_id,
    )?;
    super::cook::ensure_cook_attempt_admitted(lifecycle_store, cook_id)?;
    let Some(attempt) = source.cook_attempt() else {
        return Ok(None);
    };
    let recipe_store = super::cook_recipe::CookRecipeStore::for_lifecycle_store(lifecycle_store);
    let recipe = recipe_store.load_recipe(cook_id)?;
    let source_recipe_attempt = recipe.attempts.iter().find(|recipe_attempt| {
        recipe_attempt.attempt == attempt && recipe_attempt.run_id == source.run_id
    });
    let Some(source_recipe_attempt) = source_recipe_attempt else {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "retryable pre-provider failure is not owned by its durable Cook recipe",
            Some(source.run_id.clone()),
            Some(vec![format!(
                "Recover the owning Cook with: {}",
                super::cook_recover_command_for_record(source, &source.run_id)
            )]),
        ));
    };
    agent_task_lifecycle::reject_retired_attempt_evidence(
        lifecycle_store,
        None,
        Some(&source_recipe_attempt.plan),
        &source.run_id,
    )?;
    // A failure before any provider execution holds no candidate, so the
    // durable recipe replays it as the same attempt whatever its transient
    // classification (#16441).
    let credentials_rejected = source.state()
        == homeboy_lifecycle_contract::RunExecutionState::Failed
        && !source.has_harvested_candidate()
        && lifecycle_store
            .read_aggregate(&source.run_id)
            .is_ok_and(|aggregate| {
                aggregate
                    .outcomes
                    .iter()
                    .any(crate::agent_task_provider::credentials_rejected)
            });
    let replaces_source_attempt =
        super::cook_pre_execution::can_replace_pre_execution_attempt(source)
            || credentials_rejected;
    let retryable_pre_execution_failure =
        replaces_source_attempt || super::retryable_pre_execution_failure(source);
    agent_task_lifecycle::admit_lab_pre_execution_replay(source, &source_recipe_attempt.plan)?;
    if source.runner_phase().failure().is_object() && !retryable_pre_execution_failure {
        return Ok(None);
    }
    let acceptance_repair = source
        .acceptance()
        .filter(|acceptance| acceptance.repair_attempts == 1)
        .and_then(|acceptance| acceptance.rejection_feedback());
    let failed_provider_without_candidate = matches!(
        source.state(),
        homeboy_lifecycle_contract::RunExecutionState::Failed
            | homeboy_lifecycle_contract::RunExecutionState::Cancelled
    ) && !retryable_pre_execution_failure
        && agent_task_lifecycle::select_cook_candidate_in_store(lifecycle_store, cook_id)
            .ok()
            .is_some_and(|selection| {
                selection.run_id == source.run_id && selection.selected_candidate_sha.is_none()
            });
    let operator_revision = source.state().is_terminal()
        && crate::agent_task_feedback::has_pending(lifecycle_store, cook_id);
    let replay_without_aggregate = source.state().is_terminal()
        && super::cook_recovery::runner_result_replay_failed(source)
        && lifecycle_store
            .read_record_with_aggregate_bounded(&source.run_id)?
            .1
            .is_none();
    let source_is_retryable = retryable_pre_execution_failure
        || replay_without_aggregate
        || failed_provider_without_candidate
        || acceptance_repair.is_some()
        || operator_revision;
    if replaces_source_attempt
        && !recipe
            .attempts
            .iter()
            .any(|recipe_attempt| recipe_attempt.attempt > attempt)
    {
        let mut plan = source_recipe_attempt.plan.clone();
        if operator_revision {
            bind_operator_revision(lifecycle_store, &recipe, source, &mut plan)?;
        }
        return Ok(Some(CookRetryAttempt {
            cook_id: cook_id.to_string(),
            attempt,
            pending_run_id: None,
            plan,
            recipe_replacement: false,
            replaces_source_attempt: true,
        }));
    }
    let mut pending_attempt = None;
    let mut materialized_attempt_seen = false;
    let mut orphaned_attempt = false;
    for recipe_attempt in recipe
        .attempts
        .iter()
        .filter(|recipe_attempt| recipe_attempt.attempt == attempt.saturating_add(1))
    {
        // This function runs under resource-projection building (eligibility is
        // projected with every record read), so every durable read here must be
        // non-initializing. An initializing read backfills that same
        // projection and recurses until the stack overflows (#14914).
        if !agent_task_lifecycle::run_record_exists_readonly_in_store(
            lifecycle_store,
            &recipe_attempt.run_id,
        )? {
            // The recipe records an attempt before the lifecycle reserves
            // it. One that continues this source, or replaces a terminal
            // sibling, was interrupted between those writes: its recorded
            // lineage is the reservation's durable source edge, so it is
            // materialized instead of stranding the Cook.
            let continues_source = super::cook_lineage::recipe_attempt_lineage(recipe_attempt)
                .is_some_and(|lineage| lineage.source_run_id == source.run_id);
            if materialized_attempt_seen || continues_source {
                pending_attempt = Some(recipe_attempt);
                orphaned_attempt = true;
                break;
            }
            return Err(Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "pending Cook retry recipe entry has no durable lifecycle reservation",
                Some(recipe_attempt.run_id.clone()),
                None,
            ));
        }
        let mut record = agent_task_lifecycle::exact_record_bounded_in_store(
            lifecycle_store,
            &recipe_attempt.run_id,
        )?;
        let mut owned_replacement = materialized_attempt_seen
            && record.cook_id() == Some(cook_id)
            && record.cook_attempt() == Some(recipe_attempt.attempt);
        if materialized_attempt_seen
            && !owned_replacement
            && record.state() == homeboy_lifecycle_contract::RunExecutionState::Queued
        {
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(10));
                record = agent_task_lifecycle::exact_record_bounded_in_store(
                    lifecycle_store,
                    &recipe_attempt.run_id,
                )?;
                owned_replacement = record.cook_id() == Some(cook_id)
                    && record.cook_attempt() == Some(recipe_attempt.attempt);
                if owned_replacement {
                    break;
                }
            }
        }
        // Recipe-owned retries and remediations share one persisted parent
        // authority; lifecycle metadata and artifact evidence do not grant it.
        let continues_source = super::cook_lineage::recipe_attempt_lineage(recipe_attempt)
            .is_some_and(|lineage| lineage.source_run_id == source.run_id);
        if !owned_replacement && !continues_source {
            return Err(Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "pending Cook retry run is not the durable retry of its source attempt",
                Some(recipe_attempt.run_id.clone()),
                None,
            ));
        }
        // A terminal failed successor is authoritative evidence. It cannot be
        // resumed, so its plan is never replayed and is not compared; a later
        // attempt may be allocated below if the durable retry budget permits
        // it (#17650).
        if record.state().is_terminal()
            && record.state() != homeboy_lifecycle_contract::RunExecutionState::Succeeded
        {
            materialized_attempt_seen = true;
            continue;
        }
        if !cook_retry_plans_match(
            &recipe_attempt.plan,
            &agent_task_lifecycle::load_plan_in_store(lifecycle_store, &recipe_attempt.run_id)?,
        ) {
            return Err(Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "pending Cook retry run does not match its durable plan",
                Some(recipe_attempt.run_id.clone()),
                None,
            ));
        }
        if record.state().is_terminal() {
            return Ok(Some(CookRetryAttempt {
                cook_id: cook_id.to_string(),
                attempt: recipe_attempt.attempt,
                pending_run_id: Some(recipe_attempt.run_id.clone()),
                plan: recipe_attempt.plan.clone(),
                recipe_replacement: materialized_attempt_seen,
                replaces_source_attempt: false,
            }));
        }
        if record.state() != homeboy_lifecycle_contract::RunExecutionState::Queued {
            return Err(Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "pending Cook retry run is already active and must be resumed through its lifecycle",
                Some(recipe_attempt.run_id.clone()),
                None,
            ));
        }
        pending_attempt = Some(recipe_attempt);
        break;
    }
    if let Some(pending_attempt) = pending_attempt {
        return Ok(Some(CookRetryAttempt {
            cook_id: cook_id.to_string(),
            attempt: pending_attempt.attempt,
            pending_run_id: Some(pending_attempt.run_id.clone()),
            plan: pending_attempt.plan.clone(),
            recipe_replacement: materialized_attempt_seen || orphaned_attempt,
            replaces_source_attempt: false,
        }));
    }
    if !source_is_retryable {
        return Ok(None);
    }
    let next_attempt = recipe
        .attempts
        .iter()
        .map(|recipe_attempt| recipe_attempt.attempt)
        .max()
        .unwrap_or(attempt)
        .checked_add(1)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.attempts",
                "durable Cook attempt sequence is exhausted",
                Some(cook_id.to_string()),
                None,
            )
        })?;
    if next_attempt
        > super::cook_recovery::cook_attempt_limit(lifecycle_store, &recipe, next_attempt)?
    {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.retry_budget.max_attempts",
            "manual retry would exceed the durable Cook attempt budget",
            Some(cook_id.to_string()),
            None,
        ));
    }
    let mut plan = source_recipe_attempt.plan.clone();
    if operator_revision {
        bind_operator_revision(lifecycle_store, &recipe, source, &mut plan)?;
    }
    if let Some(feedback) = acceptance_repair {
        for task in &mut plan.tasks {
            task.instructions.push_str(&format!(
                "\n\nAddress this reviewer remediation feedback, then preserve the Cook's normal verification and review-form contract:\n{feedback}"
            ));
            task.inputs["cook_loop"]["reviewer_remediation"] = serde_json::json!({
                "source_run_id": source.run_id,
                "feedback": feedback,
                "max_attempts": 1,
            });
        }
    }
    Ok(Some(CookRetryAttempt {
        cook_id: cook_id.to_string(),
        attempt: next_attempt,
        pending_run_id: None,
        plan,
        recipe_replacement: false,
        replaces_source_attempt: false,
    }))
}

fn bind_operator_revision(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    recipe: &super::cook_recipe::AgentTaskCookRecipe,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
    plan: &mut AgentTaskPlan,
) -> Result<()> {
    let publication = super::cook_recovery::latest_published_attempt(lifecycle_store, recipe)?;
    let (pr, worktree_owner) = match &publication {
        Some((pr, record)) => (
            Some(super::cook_recovery::published_feedback_pr_url(pr)?),
            record,
        ),
        None => (None, source),
    };
    let promotion = super::persisted_promotion_from_record(&worktree_owner.run_id, worktree_owner)?;
    let repair = super::cook_recovery::recorded_delivery_blocker(source)
        .filter(|blocker| blocker.recovery_step() == Some(super::CookRecoveryStep::RepairTarget));
    if let Some(blocker) = &repair {
        super::cook_attempt_workspace::pin_delivery_repair_base(plan, recipe, blocker)?;
    }
    for task in &mut plan.tasks {
        if let Some(pr) = pr {
            // Keep the issue as source context, but enter via PR rework.
            task.workspace.task_url = Some(pr.to_string());
        }
        if let Some(root) = promotion
            .as_ref()
            .and_then(|report| report.provenance["worktree_path"].as_str())
            .or_else(|| {
                repair
                    .as_ref()
                    .and_then(|_| recipe.finalization["source_worktree_path"].as_str())
            })
        {
            task.workspace.mode = crate::agent_task::AgentTaskWorkspaceMode::Existing;
            task.workspace.root = Some(root.to_string());
            task.executor.remap_workspace_root(root);
        }
        if !task.inputs.is_object() {
            task.inputs = serde_json::json!({});
        }
        task.inputs["cook_loop"] = serde_json::json!({
            "source_run_id": source.run_id,
            "operator_feedback": true,
        });
        // This rework starts from the reviewed workspace/PR, not from the
        // immutable baseline that a previous gate-fix attempt repaired.
        if !task.metadata.is_object() {
            task.metadata = serde_json::json!({});
        }
        task.metadata["cook_loop"] = serde_json::json!({
            "kind": crate::agent_task_cook_loop::OPERATOR_FEEDBACK_KIND,
            "source_run_id": source.run_id,
        });
        task.instructions =
            crate::agent_task_cook_loop::strip_gate_failure_prompt_section(&task.instructions)
                .to_string();
        task.policy.grant_workspace_read_tool();
    }
    Ok(())
}

fn is_exact_retry_reservation(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
    plan: &AgentTaskPlan,
    run_id: &str,
) -> Result<bool> {
    let record = agent_task_lifecycle::exact_record_in_store(lifecycle_store, run_id)?;
    Ok(record.retry_of() == Some(source.run_id.as_str())
        && cook_retry_plans_match(
            plan,
            &agent_task_lifecycle::load_plan_in_store(lifecycle_store, run_id)?,
        ))
}

/// A queued reservation is owned by its immutable execution intent, including
/// when a restarted caller rebuilds non-execution plan metadata.
fn is_pending_local_cook_retry_reservation(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
    run_id: &str,
) -> Result<bool> {
    let record = agent_task_lifecycle::exact_record_in_store(lifecycle_store, run_id)?;
    let Some(intent) = super::current_execution_intent(lifecycle_store, &record)? else {
        return Ok(false);
    };
    Ok(intent.authorizes(&record)
        && record.retry_of() == Some(source.run_id.as_str())
        && matches!(intent.mode, super::ExecutionStepMode::QueuedRun { retry_preparation: Some(ref preparation) }
            if preparation.source_run_id == source.run_id))
}

pub(super) fn cook_retry_plans_match(expected: &AgentTaskPlan, observed: &AgentTaskPlan) -> bool {
    if expected == observed {
        return true;
    }
    if expected.tasks.len() != observed.tasks.len() {
        return false;
    }

    // Submission assigns fresh workspace authority to the successor. Lease
    // tokens, expirations and lifecycle revisions identify its owner, not work.
    // Submission also stamps the submitting caller's `client_context`, which
    // likewise names the owner. homeboy_plan is a derived, non-serialized
    // projection and may be stale after a request override or rebuilt by a
    // different controller build.
    let mut normalized = observed.clone();
    normalized.workspace_owner_lease = expected.workspace_owner_lease.clone();
    normalized.workspace_lifecycle_revision = expected.workspace_lifecycle_revision;
    // Base capture pins the Cook's base onto its bound attempt once, after the
    // preparation froze. The pin is execution evidence, not work.
    if expected.cook_workspace_base.is_none() {
        normalized.cook_workspace_base = None;
    }
    match (
        expected.metadata.get("client_context"),
        normalized.metadata.as_object_mut(),
    ) {
        (Some(context), Some(metadata)) => {
            metadata.insert("client_context".to_string(), context.clone());
        }
        (None, Some(metadata)) => {
            metadata.remove("client_context");
            if metadata.is_empty() && expected.metadata.is_null() {
                normalized.metadata = Value::Null;
            }
        }
        _ => {}
    }
    // Lab routing stamps where the attempt was placed onto the durable plan
    // after the recipe froze it. Placement is execution evidence, not work
    // (homeboy#17676).
    normalized.execution_placement_invalidation = expected.execution_placement_invalidation.clone();
    for (expected_task, observed_task) in expected.tasks.iter().zip(&mut normalized.tasks) {
        normalize_dispatch_workspace_rebinding(expected_task, observed_task);
        normalize_handed_off_feedback(expected_task, observed_task);
        let expected_identity = WorkspaceEvidence::Identity.get(&expected_task.metadata);
        if WorkspaceEvidence::Identity.get(&observed_task.metadata) == expected_identity {
            continue;
        }
        if WorkspaceEvidence::Predecessor.get(&observed_task.metadata) != expected_identity {
            return false;
        }
        let Some(expected_identity) = expected_identity else {
            return false;
        };
        WorkspaceEvidence::Identity.set(&mut observed_task.metadata, expected_identity.clone());
        if let Some(fields) = observed_task.metadata.as_object_mut() {
            WorkspaceEvidence::Predecessor.remove(fields);
        }
    }
    serde_json::to_value(&normalized)
        .ok()
        .zip(serde_json::to_value(expected).ok())
        .is_some_and(|(observed, expected)| observed == expected)
}

/// Undo the workspace rebinding a dispatch performs after the recipe froze
/// the attempt: the task root moves into a controller-owned baseline and the
/// dispatch attests that exact root (`bind_dispatch_workspace_attestations`).
/// The recipe keeps the pre-dispatch root, so without this every queued
/// follow-up looked like different work and retry admission refused it with
/// "pending Cook retry run does not match its durable plan" (homeboy#17676).
/// A follow-up's recipe plan inherits its source attempt's attestation, which
/// the dispatch keeps as the predecessor of the new one (#21187).
/// Only an attestation of the observed root itself is accepted as rebinding
/// evidence; every other workspace and task field must still match.
fn normalize_dispatch_workspace_rebinding(
    expected: &AgentTaskRequest,
    observed: &mut AgentTaskRequest,
) {
    let inherited = WorkspaceEvidence::Identity.get(&expected.metadata);
    if inherited.is_some() && WorkspaceEvidence::Predecessor.get(&observed.metadata) != inherited {
        return;
    }
    let attests_observed_root = WorkspaceEvidence::Identity
        .get(&observed.metadata)
        .and_then(|identity| identity.get("canonical_path"))
        .and_then(Value::as_str)
        .is_some_and(|path| Some(path) == observed.workspace.root.as_deref());
    if !attests_observed_root {
        return;
    }
    let continuation = WorkspaceEvidence::Continuation.get(&observed.metadata);
    // A continuation inherited with the recipe plan describes the source.
    if let Some(continuation) = continuation
        .filter(|value| Some(*value) != WorkspaceEvidence::Continuation.get(&expected.metadata))
    {
        if continuation
            .pointer("/task_workspace/root")
            .and_then(Value::as_str)
            != expected.workspace.root.as_deref()
        {
            return;
        }
    }
    observed.workspace.root = expected.workspace.root.clone();
    if let Some(inherited) = inherited {
        WorkspaceEvidence::Identity.set(&mut observed.metadata, inherited.clone());
        if let Some(predecessor) = WorkspaceEvidence::Predecessor.get(&expected.metadata) {
            WorkspaceEvidence::Predecessor.set(&mut observed.metadata, predecessor.clone());
        }
    }
    let Some(metadata) = observed.metadata.as_object_mut() else {
        return;
    };
    if inherited.is_none() {
        WorkspaceEvidence::Identity.remove(metadata);
    } else if WorkspaceEvidence::Predecessor
        .get(&expected.metadata)
        .is_none()
    {
        WorkspaceEvidence::Predecessor.remove(metadata);
    }
    for evidence in [
        WorkspaceEvidence::Continuation,
        WorkspaceEvidence::BaseSnapshot,
    ] {
        if evidence.get(&expected.metadata).is_none() {
            evidence.remove(metadata);
        }
    }
    if metadata.is_empty() && expected.metadata.is_null() {
        observed.metadata = Value::Null;
    }
    if expected.initial_candidate_baseline().is_none() {
        observed.clear_initial_candidate_baseline();
    }
}

/// Feedback the controller handed to a detached engine in the dispatched
/// request (`homeboy.cook_feedback`) is dispatch evidence, not work.
fn normalize_handed_off_feedback(expected: &AgentTaskRequest, observed: &mut AgentTaskRequest) {
    if crate::agent_task_feedback::projected(expected).is_some() {
        return;
    }
    let key = crate::agent_task_prompt_template::HOMEBOY_CONTEXT_INPUT_KEY;
    let Some(inputs) = observed.inputs.as_object_mut() else {
        return;
    };
    let Some(facts) = inputs.get_mut(key).and_then(Value::as_object_mut) else {
        return;
    };
    facts.remove("cook_feedback");
    if facts.is_empty() && expected.inputs.get(key).is_none() {
        inputs.remove(key);
        if inputs.is_empty() && expected.inputs.is_null() {
            observed.inputs = Value::Null;
        }
    }
}

struct CookRetryAttempt {
    cook_id: String,
    attempt: u32,
    pending_run_id: Option<String>,
    plan: AgentTaskPlan,
    recipe_replacement: bool,
    replaces_source_attempt: bool,
}

/// Resolve a mission or any of its attempts to the latest durable retry target.
/// Recipe lineage, rather than candidate selection, owns this mutation target.
pub fn resolve_retry_run_id(id: &str) -> Result<String> {
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    resolve_retry_run_id_in_store(&store, id)
}

fn resolve_retry_run_id_in_store(
    store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    id: &str,
) -> Result<String> {
    let recipes = super::cook_recipe::CookRecipeStore::for_lifecycle_store(store);
    let cook_id = if recipes.recipe_exists(id) {
        Some(id.to_string())
    } else {
        let record = store.read_record_bounded(id)?;
        record
            .cook_id()
            .filter(|cook_id| recipes.recipe_exists(cook_id))
            .map(str::to_string)
    };
    if let Some(cook_id) = cook_id {
        let recipe = recipes.load_recipe(&cook_id)?;
        if let Some(attempt) = recipe.attempts.last() {
            return Ok(attempt.run_id.clone());
        }
    }
    agent_task_lifecycle::resolve_run_id_in_store(store, id)
}

/// Verify retry admission before advertising a retry as executable.
///
/// Recipe-backed Cook runs cannot fall back to generic lifecycle retry because
/// that would lose the Cook's authenticated lineage.
pub fn retry_admission(run_id: &str) -> Result<()> {
    retry_admission_with_preflight(run_id, retry_plan_supported_by_generic_action)
}

/// Verify retry eligibility against the lifecycle installation that produced
/// the report rather than the process's ambient home.
pub(crate) fn retry_admission_in_root(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
) -> Result<()> {
    retry_admission_in_store(lifecycle_store, source, true, false)?;
    Ok(())
}

/// Read-only Cook retry admission for control-plane projections. Unlike the
/// executable admission path, this deliberately does not normalize placement
/// metadata while rendering status.
pub(crate) enum RetryProjectionAdmission {
    DurableCook,
    GenericLifecycle,
}

/// Read-only retry admission for control-plane projections of records that
/// carry Cook metadata.
pub(crate) fn retry_admission_for_projection(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<RetryProjectionAdmission> {
    // Eligibility is part of resource projection. Every durable read below must
    // stay non-initializing: reading through an ordinary lifecycle accessor can
    // backfill that same projection and recurse here until the stack
    // overflows (#14914).
    let source = lifecycle_store.read_record_bounded(run_id)?;
    if let Some(retry) = retry_admission_in_store(lifecycle_store, &source, true, false)? {
        retry_plan_supported_by_generic_action(&retry.plan)?;
        return Ok(RetryProjectionAdmission::DurableCook);
    }
    let plan =
        agent_task_lifecycle::load_controller_plan_in_store(lifecycle_store, &source.run_id)?;
    retry_plan_supported_by_generic_action(&plan)?;
    Ok(RetryProjectionAdmission::GenericLifecycle)
}

fn retry_plan_supported_by_generic_action(plan: &AgentTaskPlan) -> Result<()> {
    if plan.metadata.get("generic_lab_command_replay").is_some() {
        return Err(Error::validation_invalid_argument(
            "generic_lab_command_replay",
            "generic Lab replay requires controller workspace preflight",
            Some(plan.plan_id.clone()),
            None,
        ));
    }
    Ok(())
}

/// Verify retry admission using the caller's execution-specific preflight.
pub fn retry_admission_with_preflight<F>(run_id: &str, preflight: F) -> Result<()>
where
    F: Fn(&AgentTaskPlan) -> Result<()>,
{
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let source = lifecycle_store.read_record(run_id)?;
    let retry = retry_admission_in_store(&lifecycle_store, &source, true, true)?;
    if let Some(retry) = retry {
        preflight(&retry.plan)?;
    }
    Ok(())
}

fn retry_admission_in_store(
    lifecycle_store: &agent_task_lifecycle::AgentTaskLifecycleStore,
    source: &agent_task_lifecycle::AgentTaskRunRecord,
    require_latest_attempt: bool,
    live_probes: bool,
) -> Result<Option<CookRetryAttempt>> {
    let recipe_store = super::cook_recipe::CookRecipeStore::for_lifecycle_store(lifecycle_store);
    let has_cook_ownership = source
        .cook_id()
        .map(|cook_id| recipe_store.recipe_exists(cook_id))
        .unwrap_or(false);
    let retry = retryable_cook_attempt(lifecycle_store, source)?;
    if require_latest_attempt && has_cook_ownership {
        let cook_id = source
            .cook_id()
            .expect("recipe-backed Cook ownership has a cook id");
        let latest = recipe_store
            .load_recipe(cook_id)?
            .attempts
            .last()
            .map(|attempt| attempt.run_id.clone());
        if latest.as_deref() != Some(source.run_id.as_str()) {
            let latest = latest.unwrap_or_else(|| "<none>".to_string());
            return Err(Error::validation_invalid_argument(
                "cook_recipe.attempts",
                format!(
                    "only the latest durable Cook attempt can be retried; the latest attempt is `{latest}`"
                ),
                Some(source.run_id.clone()),
                Some(vec![format!(
                    "Retry or recover the latest attempt instead: homeboy agent-task recover {latest}"
                )]),
            ));
        }
    }
    if let Some(retry) = &retry {
        let recipe = recipe_store.load_recipe(&retry.cook_id)?;
        if let Some((pr, publication)) =
            super::cook_recovery::latest_published_attempt(lifecycle_store, &recipe)?
        {
            super::cook_published_workspace::PublishedWorkspace {
                recipe: &recipe,
                pr: &pr,
                publication: &publication,
            }
            .check(&retry.plan, live_probes)?;
        }
    }
    if has_cook_ownership && retry.is_none() {
        return Err(Error::validation_invalid_argument(
            "run_id",
            format!(
                "Cook attempt `{}` is not eligible for a durable Cook retry (state: {:?})",
                source.run_id,
                source.state()
            ),
            Some(source.run_id.clone()),
            None,
        ));
    }
    // Projection and execution share this acceptance check: never advertise
    // a generic retry that would lose a required Lab placement.
    if retry.is_none() && !agent_task_lifecycle::is_unmaterialized_cook_admission(source) {
        let plan =
            agent_task_lifecycle::load_controller_plan_in_store(lifecycle_store, &source.run_id)?;
        if let Some(error) = lab_placed_retry_refusal(source, &plan, false) {
            return Err(error);
        }
    }
    Ok(retry)
}

#[derive(Debug, Clone)]
pub struct AgentTaskRetryServiceResult {
    pub record: AgentTaskRunRecord,
    pub run: bool,
    /// True only for the caller that durably reserved this Cook successor.
    pub created: bool,
}

/// Return the canonical non-reconciling control-plane run resource.
pub use crate::orchestration::run_from_current_environment as control_plane_run;

pub use agent_task_lifecycle::artifacts;
pub use agent_task_lifecycle::logs;
pub use agent_task_lifecycle::logs_from_cursor;
/// Resolve the durable substantive candidate for a logical Cook reader.
pub use agent_task_lifecycle::select_cook_candidate;

pub fn normalize_plan_workspaces(plan: &mut AgentTaskPlan) -> Result<()> {
    for request in &mut plan.tasks {
        normalize_component_worktree_workspace(request)?;
    }

    Ok(())
}

fn run_claimed(
    run_id: String,
    executor: SharedAgentTaskExecutor,
) -> Result<AgentTaskRunResult<AgentTaskAggregate>> {
    let mut plan = agent_task_lifecycle::load_plan_for_execution_in_store(
        &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
        &run_id,
    )?;
    if let Err(error) = prepare_plan_for_execution(&mut plan, Some(&run_id)) {
        crate::agent_task_submission_service::reject_prepared_plan(
            &crate::agent_task_submission_service::prepared_submission_request(
                Some(&run_id),
                false,
                "homeboy-claimed-run",
            )?,
            crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan)
                .with_claimed_plan_enrichment(),
            "prepare_plan_for_execution",
            &error,
        )?;
        return Err(error);
    }
    let outcome = crate::agent_task_submission_service::execute_claimed_plan(
        &run_id,
        crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan)
            .with_claimed_plan_enrichment(),
        executor,
        None,
    )?;
    Ok(AgentTaskRunResult {
        exit_code: outcome.exit_code,
        value: outcome.aggregate.ok_or_else(|| {
            Error::internal_unexpected("claimed submission produced no aggregate")
        })?,
    })
}

fn prepare_plan_for_execution(plan: &mut AgentTaskPlan, run_id: Option<&str>) -> Result<()> {
    prepare_plan_workspaces(plan, run_id)?;
    preflight_plan_secret_env(plan)
}

fn prepare_plan_workspaces(plan: &mut AgentTaskPlan, run_id: Option<&str>) -> Result<()> {
    for request in &mut plan.tasks {
        prepare_component_worktree_workspace(request, run_id)?;
    }

    Ok(())
}

pub(crate) fn preflight_plan_secret_env(plan: &AgentTaskPlan) -> Result<()> {
    let mut secret_env_plan = SecretEnvPlan::from_secret_env_names(
        plan.tasks
            .iter()
            .flat_map(|task| task.executor.secret_env.iter().cloned()),
    );
    // Service secrets are execution-host requirements too. Validate them before
    // any Lab handoff or local supervisor spawn, never after a listener/lease
    // has been admitted.
    for service in &plan.services {
        if let Some(service_plan) = &service.secret_env_plan {
            secret_env_plan.merge_from(service_plan.clone());
        } else {
            secret_env_plan.extend_secret_env_names(service.secret_env.clone());
        }
    }

    crate::agent_task_secrets::validate_secret_env(&secret_env_plan.secret_env_names())
    .map_err(|error| {
        Error::validation_invalid_argument(
            "secret_env",
            error.message,
            None,
            Some(vec![
                "Agent-task executor provider manifests can declare runner-required secret env contracts; Homeboy validates those contracts before task execution.".to_string(),
                "For local execution, configure provider credentials with `homeboy agent-task auth map-env`, `set-keychain`, or `set-keychain-bundle`.".to_string(),
                "For delegated runner execution, configure the selected runner's secret_env references so the runner receives these names without printing values.".to_string(),
            ]),
        )
    })
}

/// Queue admission validates provider eligibility and credential provenance
/// before a record is claimed Running. Workspace preparation remains after the
/// claim because it creates controller-owned filesystem state.
fn preflight_plan_provider_eligibility(
    plan: &mut AgentTaskPlan,
    placement: Option<&PlacementDirective>,
) -> Result<()> {
    let catalog = crate::agent_task_provider::AgentTaskProviderCatalog::discover();
    preflight_plan_provider_eligibility_with_catalog(plan, &catalog, placement)
}

fn preflight_plan_provider_eligibility_with_catalog(
    plan: &mut AgentTaskPlan,
    catalog: &crate::agent_task_provider::AgentTaskProviderCatalog,
    placement: Option<&PlacementDirective>,
) -> Result<()> {
    let catalog_owns_every_route = plan.tasks.iter().all(|task| {
        crate::agent_task_provider::is_fixture_backend(&task.executor.backend)
            || catalog
                .providers()
                .iter()
                .any(|provider| provider.backend == task.executor.backend)
    });
    if !catalog_owns_every_route {
        return preflight_plan_secret_env(plan);
    }
    let admitted = crate::agent_task_provider::admit_plan_provider_dispatchability(
        plan,
        catalog,
        &mut crate::agent_task_provider::ProviderRuntimeReadinessCache::process_local(),
        placement,
    )?;
    // Admission owns live route selection. These are the remaining static and
    // material checks for the selected route, not a second route derivation.
    preflight_plan_secret_env(&admitted)?;
    *plan = admitted;
    Ok(())
}

pub fn aggregate_exit_code(aggregate: &AgentTaskAggregate) -> i32 {
    if aggregate.totals.failed == 0
        && aggregate.totals.cancelled == 0
        && aggregate.totals.timed_out == 0
    {
        0
    } else {
        1
    }
}

fn normalize_component_worktree_workspace(request: &mut AgentTaskRequest) -> Result<()> {
    if request.workspace.kind.as_deref() != Some("component-worktree") {
        return Ok(());
    }

    let Some(component_id) = request.workspace.component_id.clone() else {
        return Err(Error::validation_invalid_argument(
            "workspace.component_id",
            format!(
                "agent-task task '{}' component-worktree workspace requires component_id",
                request.task_id
            ),
            None,
            None,
        ));
    };

    let resolved_root = request
        .workspace
        .root
        .clone()
        .or_else(|| materialization_string(&request.workspace.materialization, "root"))
        .or_else(|| materialization_string(&request.workspace.materialization, "resolved_root"));

    let Some(root) = resolved_root else {
        return Ok(());
    };

    // Materialization replaces the declarative workspace with an execution
    // path. Keep the submitted branch as durable logical scope for lifecycle
    // discovery after that replacement.
    if let Some(branch) = request.workspace.branch.as_deref() {
        WorkspaceEvidence::LogicalBranch
            .set(&mut request.metadata, Value::String(branch.to_string()));
    }
    request.workspace.kind = None;
    request.workspace.mode = AgentTaskWorkspaceMode::Existing;
    request.workspace.root = Some(root);
    request.workspace.slug = Some(component_id);
    request.workspace.component_id = None;
    request.workspace.branch = None;
    request.workspace.base_ref = None;
    request.workspace.task_url = None;
    request.workspace.cleanup = None;
    request.workspace.materialization = Value::Null;

    Ok(())
}

fn prepare_component_worktree_workspace(
    request: &mut AgentTaskRequest,
    run_id: Option<&str>,
) -> Result<()> {
    if request.workspace.kind.as_deref() != Some("component-worktree") {
        return Ok(());
    }
    if request.workspace.root.is_some()
        || materialization_string(&request.workspace.materialization, "root").is_some()
        || materialization_string(&request.workspace.materialization, "resolved_root").is_some()
    {
        return normalize_component_worktree_workspace(request);
    }

    let component_id = request.workspace.component_id.clone().ok_or_else(|| {
        Error::validation_invalid_argument(
            "workspace.component_id",
            format!(
                "agent-task task '{}' component-worktree workspace requires component_id",
                request.task_id
            ),
            None,
            None,
        )
    })?;
    let branch = request.workspace.branch.clone().ok_or_else(|| {
        Error::validation_invalid_argument(
            "workspace.branch",
            format!(
                "agent-task task '{}' component-worktree workspace for component '{}' requires branch",
                request.task_id, component_id
            ),
            None,
            None,
        )
    })?;
    // Worktree materialization replaces the declarative branch with an
    // execution path. Preserve the submitted logical scope for lifecycle
    // discovery before that replacement.
    WorkspaceEvidence::LogicalBranch.set(&mut request.metadata, Value::String(branch.clone()));
    let cleanup_policy = cleanup_policy_for_workspace(request.workspace.cleanup.as_deref());
    let task_url = request.workspace.task_url.clone().or_else(|| {
        request
            .source_refs
            .iter()
            .find(|source| source.kind == "task")
            .or_else(|| request.source_refs.first())
            .map(source_uri)
    });
    let created = worktree::create(worktree::WorktreeCreateOptions {
        component_id: component_id.clone(),
        branch,
        from: request.workspace.base_ref.clone(),
        task_url,
        run_id: run_id.map(str::to_string),
        cleanup_policy: cleanup_policy.clone(),
        require_handoff_freshness: false,
        source_path: None,
    })?;
    let (root, cleanup, materialization) = {
        let record = created.record;
        let cleanup = cleanup_lifecycle_policy(&record.cleanup_policy).to_string();
        let root = record.worktree_path.clone();
        let materialization = serde_json::json!({
            "kind": "homeboy-worktree",
            "id": record.id,
            "component_id": record.component_id,
            "branch": record.branch,
            "base_ref": record.base_ref,
            "root": record.worktree_path,
            "source_checkout": record.source_checkout,
            "task_url": record.task_url,
            "run_id": record.run_id,
            "cleanup_policy": cleanup.clone(),
        });
        (root, cleanup, materialization)
    };
    request.workspace.kind = None;
    request.workspace.mode = AgentTaskWorkspaceMode::Existing;
    request.workspace.root = Some(root);
    request.workspace.slug = Some(component_id);
    request.workspace.component_id = None;
    request.workspace.branch = None;
    request.workspace.base_ref = None;
    request.workspace.task_url = None;
    request.workspace.cleanup = Some(cleanup);
    request.workspace.materialization = materialization;

    Ok(())
}

fn cleanup_policy_for_workspace(value: Option<&str>) -> Option<worktree::CleanupPolicy> {
    match value {
        Some("remove_when_safe") | Some("remove-when-safe") | Some("cleanup") => {
            Some(worktree::CleanupPolicy::RemoveWhenSafe)
        }
        Some("preserve") | Some("preserve_on_failure") | Some("preserve-on-failure") => {
            Some(worktree::CleanupPolicy::PreserveOnFailure)
        }
        _ => None,
    }
}

fn cleanup_lifecycle_policy(policy: &worktree::CleanupPolicy) -> &'static str {
    match policy {
        worktree::CleanupPolicy::RemoveWhenSafe => "remove_when_safe",
        worktree::CleanupPolicy::PreserveOnFailure => "preserve",
    }
}

fn materialization_string(materialization: &Value, key: &str) -> Option<String> {
    materialization
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod terminal_exit_code_tests {
    use super::*;
    use crate::agent_task_scheduler::AgentTaskAggregateTotals;

    /// The aggregate a finished run that promoted nothing can carry: no
    /// failed, cancelled or timed-out outcome, one recoverable candidate.
    fn clean_tally_aggregate() -> AgentTaskAggregate {
        use crate::agent_task::{AgentTaskOutcome, AgentTaskOutcomeStatus};
        let outcomes = [
            AgentTaskOutcomeStatus::Succeeded,
            AgentTaskOutcomeStatus::CandidateRecoverable,
        ]
        .map(|status| AgentTaskOutcome {
            status,
            ..Default::default()
        })
        .to_vec();
        AgentTaskAggregate {
            schema: String::new(),
            plan_id: "plan".to_string(),
            totals: AgentTaskAggregateTotals::from_outcomes(outcomes.len(), &outcomes),
            outcomes,
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: Default::default(),
        }
    }

    /// Extra-Chill/homeboy#15393: resuming a terminal run must not report
    /// success unless the run itself succeeded.
    #[test]
    fn terminal_exit_code_follows_the_run_state_not_a_clean_tally() {
        use homeboy_lifecycle_contract::RunExecutionState as State;
        let aggregate = clean_tally_aggregate();
        assert_eq!(
            aggregate_exit_code(&aggregate),
            0,
            "the tally alone looks clean"
        );
        assert_eq!(terminal_record_exit_code(&State::Succeeded, &aggregate), 0);
        for state in [
            State::CandidateRecoverable,
            State::PartialFailure,
            State::Failed,
            State::Cancelled,
        ] {
            assert_eq!(
                terminal_record_exit_code(&state, &aggregate),
                1,
                "{state:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::agent_task::{
        AgentTaskExecutor, AgentTaskLimits, AgentTaskOutcome, AgentTaskOutcomeStatus,
        AgentTaskPolicy, AgentTaskRequest, AgentTaskWorkspace, AgentTaskWorkspaceMode,
        InitialCandidateBaseline, AGENT_TASK_REQUEST_SCHEMA,
    };
    use crate::agent_task_scheduler::{
        AgentTaskExecutionContext, AgentTaskExecutorAdapter, AgentTaskManagedService,
        AgentTaskManagedServiceLifecycle, AgentTaskPlan, HarvestExecutionContext,
    };

    fn lab_placed_source(decision: serde_json::Value) -> AgentTaskRunRecord {
        serde_json::from_value(json!({
            "schema": "homeboy/agent-task-run/v1",
            "run_id": "lab-run",
            "plan_id": "plan",
            "state": "failed",
            "submitted_at": "2026-10-31T00:00:00Z",
            "plan_path": "plan.json",
            "execution_placement_decision": decision,
        }))
        .expect("record")
    }

    fn lab_required_decision() -> serde_json::Value {
        // Shape recorded by a real `--placement lab` Cook (homeboy#15198).
        json!({
            "decision_id": "epd-b1c17cc15df3f3c6",
            "policy_id": "lab-route-contract",
            "policy_revision": "v1",
            "identity": { "repository": "repo", "workspace": "/ws/repo", "task": "cook-repo" },
            "requested": "Auto",
            "required": "lab",
            "selected": "lab",
            "runner": { "runner_id": "homeboy-lab", "source": "explicit" },
            "fallback": { "local_allowed": false },
            "override_authorization": { "authorized": false },
        })
    }

    #[test]
    fn retry_of_lab_required_run_is_refused_instead_of_moving_to_the_controller() {
        let source = lab_placed_source(lab_required_decision());
        let plan = AgentTaskPlan::new("plan", Vec::new());

        let error = lab_placed_retry_refusal(&source, &plan, false)
            .expect("a Lab-required run must not be retried onto the controller");

        assert_eq!(error.details["field"], "placement");
        assert!(error.message.contains("`homeboy-lab`"), "{}", error.message);
        assert!(error.message.contains("lab-run"));
        assert_eq!(
            error.details["source_placement"]["runner_id"],
            "homeboy-lab"
        );
        assert!(error
            .hints
            .iter()
            .any(|hint| hint.message.contains("--placement lab")));
    }

    #[test]
    fn lab_retry_guard_allows_lab_processes_replays_and_non_lab_sources() {
        let plan = AgentTaskPlan::new("plan", Vec::new());
        let lab = lab_placed_source(lab_required_decision());
        assert!(lab_placed_retry_refusal(&lab, &plan, true).is_none());

        let mut replay = AgentTaskPlan::new("plan", Vec::new());
        replay.metadata = json!({ "generic_lab_command_replay": {} });
        assert!(lab_placed_retry_refusal(&lab, &replay, false).is_none());

        let mut fallback = lab_required_decision();
        fallback["fallback"]["local_allowed"] = json!(true);
        assert!(lab_placed_retry_refusal(&lab_placed_source(fallback), &plan, false).is_none());

        let mut either = lab_required_decision();
        either["required"] = json!("either");
        assert!(lab_placed_retry_refusal(&lab_placed_source(either), &plan, false).is_none());

        let unrouted = lab_placed_source(json!(null));
        assert!(lab_placed_retry_refusal(&unrouted, &plan, false).is_none());
    }

    #[derive(Clone)]
    struct SuccessfulExecutor;

    impl AgentTaskExecutorAdapter for SuccessfulExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            _context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            if let Some(root) = request.workspace.root.as_deref() {
                std::fs::write(
                    Path::new(root).join("rooted-change.txt"),
                    format!("change from {}\n", request.task_id),
                )
                .expect("write provider change");
            }
            AgentTaskOutcome {
                task_id: request.task_id,
                status: AgentTaskOutcomeStatus::Succeeded,
                summary: Some("succeeded".to_string()),
                metadata: serde_json::json!({}),
                ..Default::default()
            }
        }
    }

    fn one_task_plan(plan_id: &str, workspace: &Path) -> AgentTaskPlan {
        AgentTaskPlan::new(
            plan_id,
            vec![AgentTaskRequest {
                schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
                task_id: "same-task".to_string(),
                group_key: None,
                parent_plan_id: Some(plan_id.to_string()),
                executor: AgentTaskExecutor {
                    backend: "test".to_string(),
                    selector: None,
                    runtime_selection: None,
                    required_capabilities: Vec::new(),
                    secret_env: Vec::new(),
                    model: None,
                    config: Value::Null,
                },
                instructions: "execute the rooted task".to_string(),
                inputs: Value::Null,
                source_refs: Vec::new(),
                workspace: AgentTaskWorkspace {
                    mode: AgentTaskWorkspaceMode::Existing,
                    root: Some(workspace.display().to_string()),
                    ..Default::default()
                },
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
    fn validate_plan_reports_structured_input_failures() {
        let workspace = tempfile::tempdir().expect("workspace");
        let plan = one_task_plan("invalid-plan", workspace.path());
        let mut unknown_schema = plan.clone();
        unknown_schema.schema = "homeboy/agent-task-plan/v999".to_string();
        let mut duplicate_task = plan;
        duplicate_task.tasks.push(duplicate_task.tasks[0].clone());

        for (plan, message) in [(unknown_schema, "schema"), (duplicate_task, "unique")] {
            let report = validate_plan_spec(&serde_json::to_string(&plan).expect("plan JSON"));
            assert!(!report.valid, "{message}");
            assert_eq!(report.plan_id.as_deref(), Some("invalid-plan"));
            let [failure] = report.failures.as_slice() else {
                panic!("expected one validation failure for {message}");
            };
            assert_eq!(failure.kind, AgentTaskPlanValidationKind::InvalidInput);
            assert_eq!(failure.code, "validation.invalid_argument");
            assert!(failure.reason.contains(message), "{}", failure.reason);
        }
    }

    #[test]
    fn timeout_override_changes_only_effective_timeouts_and_appends_history() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut plan = one_task_plan("timeout-override", workspace.path());
        plan.options.timeout_ms = Some(100);
        plan.options.execution_budget = AgentTaskExecutionBudget::new(4, 3, 2);
        let mut second = plan.tasks[0].clone();
        second.task_id = "second-task".to_string();
        second.limits.timeout_ms = Some(200);
        plan.tasks.push(second);
        plan.metadata["cook_timeout_overrides"] = json!([{
            "schema": "homeboy/agent-task-cook-timeout-override/v1",
            "source_run_id": "older-run",
            "previous_timeout_ms": 50,
            "timeout_ms": 100,
            "authority": "operator --timeout-ms"
        }]);
        let original_budget = plan.options.execution_budget.clone();

        apply_timeout_override_to_plan(&mut plan, "timed-out-run", 200, 400, 3, 2, 1)
            .expect("apply timeout override");

        assert_eq!(plan.options.timeout_ms, Some(400));
        assert!(plan
            .tasks
            .iter()
            .all(|task| task.limits.timeout_ms == Some(400)));
        assert_ne!(plan.options.execution_budget, original_budget);
        assert_eq!(
            plan.options.execution_budget,
            AgentTaskExecutionBudget::new(3, 1, 1)
        );
        let history = plan.metadata["cook_timeout_overrides"]
            .as_array()
            .expect("timeout history");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0]["source_run_id"], "older-run");
        assert_eq!(history[1]["source_run_id"], "timed-out-run");
        assert_eq!(history[1]["previous_timeout_ms"], 200);
        assert_eq!(history[1]["timeout_ms"], 400);
        assert_eq!(history[1]["remaining_provider_executions"], 3);
        assert_eq!(
            history[1]["remaining_same_provider_retries_after_reservation"],
            1
        );
        assert_eq!(history[1]["remaining_provider_rotations"], 1);
        assert_eq!(
            plan.homeboy_plan,
            plan.clone().canonicalize().homeboy_plan,
            "the portable plan projection is rebuilt with the override"
        );
    }

    #[test]
    fn validate_plan_rejects_missing_provider_and_capability_before_readiness() {
        let workspace = tempfile::tempdir().expect("workspace");
        let plan = one_task_plan("provider-plan", workspace.path());
        let empty_catalog = crate::agent_task_provider::AgentTaskProviderCatalog::default();
        let missing_provider = validate_plan_provider_capabilities(&plan, &empty_catalog)
            .expect_err("missing provider");
        assert_eq!(
            missing_provider.code,
            homeboy_core::ErrorCode::RunnerCapabilityMissing
        );

        let mut provider: crate::agent_task_provider::AgentTaskExecutorProvider =
            serde_json::from_value(serde_json::json!({
                "id": "test-provider",
                "backend": "test",
                "capabilities": []
            }))
            .expect("provider");
        provider.capabilities.clear();
        let catalog = crate::agent_task_provider::AgentTaskProviderCatalog {
            providers: vec![provider],
            ..Default::default()
        };
        let mut plan = plan;
        plan.tasks[0]
            .executor
            .required_capabilities
            .push("workspace_write".to_string());
        let missing_capability =
            validate_plan_provider_capabilities(&plan, &catalog).expect_err("missing capability");
        assert_eq!(
            missing_capability.code,
            homeboy_core::ErrorCode::RunnerCapabilityMissing
        );
        assert_eq!(
            missing_capability.details["missing_capabilities"][0],
            "workspace_write"
        );
    }

    fn initialize_workspace(path: &Path) {
        let git = |args: &[&str]| {
            let output = homeboy_test_support::git::GitFixture::new(path).execute(args);
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--initial-branch=main"]);
        git(&["config", "user.email", "agent@example.test"]);
        git(&["config", "user.name", "Agent"]);
        std::fs::write(path.join("base.txt"), "base\n").expect("write base fixture");
        git(&["add", "base.txt"]);
        git(&["commit", "-m", "base"]);
    }

    fn invalid_service() -> AgentTaskManagedService {
        AgentTaskManagedService {
            version: AgentTaskManagedService::VERSION,
            id: "invalid".to_string(),
            command: vec!["fixture".to_string()],
            cwd: None,
            env: HashMap::new(),
            env_allowlist: Vec::new(),
            secret_env: Vec::new(),
            secret_env_plan: None,
            host: "127.0.0.1".to_string(),
            port: None,
            port_env: None,
            socket_handoff: false,
            readiness: None,
            cleanup_deadline_ms: 0,
            public_url: None,
            browser_origin_probe: None,
            lifecycle: AgentTaskManagedServiceLifecycle::Plan,
            target: None,
        }
    }

    #[test]
    fn direct_run_plan_read_rejects_an_invalid_managed_service() {
        let mut plan = AgentTaskPlan::new("invalid-service", Vec::new());
        plan.services.push(invalid_service());
        plan.rebuild_homeboy_plan();
        let file = tempfile::NamedTempFile::new().expect("plan file");
        std::fs::write(
            file.path(),
            serde_json::to_vec(&plan).expect("serialize plan"),
        )
        .expect("write plan");

        let spec = format!("@{}", file.path().display());
        let error = read_plan(&spec).expect_err("invalid plan");
        assert_eq!(
            error.code,
            homeboy_core::ErrorCode::ValidationInvalidArgument
        );
        assert!(error.message.contains("cleanup_deadline_ms"));
    }

    fn persist_single_attempt_recipe(
        store: &agent_task_lifecycle::AgentTaskLifecycleStore,
        cook_id: &str,
        run_id: &str,
        plan: &AgentTaskPlan,
    ) {
        super::super::cook_recipe::CookRecipeStore::for_lifecycle_store(store)
            .persist_recipe(&super::super::cook_recipe::AgentTaskCookRecipe {
                schema: super::super::cook_recipe::COOK_RECIPE_SCHEMA.to_string(),
                cook_id: cook_id.to_string(),
                attempts: vec![super::super::cook_recipe::AgentTaskCookRecipeAttempt {
                    lineage: None,
                    attempt: 1,
                    run_id: run_id.to_string(),
                    plan: plan.clone(),
                }],
                promotion_transport: json!({
                    "provider_invocation": null,
                    "attempt_dispatch": { "kind": "local" },
                }),
                gate_policy: json!({
                    "verify": [],
                    "private_verify": [],
                    "private_gate_reveal": "summary_only",
                }),
                retry_budget: json!({
                    "max_attempts": 2,
                    "execution_budget": plan.options.execution_budget,
                }),
                finalization: json!({
                    "no_finalize": true,
                    "base": "main",
                    "head": null,
                    "title": "title",
                    "commit_message": "message",
                    "protected_branches": [],
                    "ai_tool": "test",
                    "ai_model": null,
                    "ai_used_for": "test",
                    "to_worktree": "target",
                    "source_worktree_path": null,
                    "task_base_sha": null,
                }),
                source_refs: Vec::new(),
                runtime_generation: homeboy_core::build_identity::current().display,
                sensitive_mappings: Vec::new(),
                harvest_context: Default::default(),
                defaulted_gate_runner: false,
                preacceptance_fallback: None,
            })
            .expect("persist recipe");
    }

    #[test]
    fn reconcile_cancelled_cook_attempt_admits_a_durable_retry_but_operator_cancel_does_not() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                .expect("lifecycle store");
            let workspace = tempfile::tempdir().expect("workspace");
            let cook_id = "reconcile-cancelled-cook";
            let run_id = "reconcile-cancelled-cook-attempt-1";
            let plan = one_task_plan("reconcile-cancelled-plan", workspace.path());
            agent_task_lifecycle::submit_plan_in_store(&store, &plan, Some(run_id))
                .expect("persist source attempt");
            agent_task_lifecycle::record_cook_attempt_in_store(&store, cook_id, 1, run_id)
                .expect("index Cook attempt");
            agent_task_lifecycle::mark_running_in_store(&store, run_id).expect("running");
            {
                let _config = homeboy_core::test_support::EnvVarGuard::set(
                    homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
                    store.roots().config(),
                );
                let _data = homeboy_core::test_support::EnvVarGuard::set(
                    homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
                    store.roots().data(),
                );
                agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                    record.release_run_owner(
                        &crate::agent_task_lifecycle::SealedWrite::for_test(),
                        crate::agent_task_lifecycle::RunOwnerRole::Runner,
                    );
                    record.set_cook_membership_for_test(cook_id, 1);
                    // The runner this Lab attempt named was removed, and its
                    // projection heartbeat aged out.
                    let runner = record.runner_id().unwrap_or("homeboy-lab").to_owned();
                    record.set_runner_binding_for_test(
                        Some(&runner),
                        Some(&uuid::Uuid::new_v4().to_string()),
                    );
                    record.updated_at = Some(
                        (chrono::Utc::now() - chrono::Duration::hours(2))
                            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    );
                })
            }
            .expect("stale runner-backed Cook attempt");
            persist_single_attempt_recipe(&store, cook_id, run_id, &plan);

            let _runner = agent_task_lifecycle::RunnerContinuationTestGuard::install(Box::new(
                super::super::tests::RunnerAuthorityFixture::removed(),
            ));
            let report = super::super::reconcile_run_in_store(&store, run_id, false)
                .expect("reconcile stale attempt");
            assert_eq!(report.reconciled, 1, "{report:?}");
            let cancelled = store.read_record(run_id).expect("cancelled attempt");
            assert_eq!(
                cancelled.state(),
                homeboy_lifecycle_contract::RunExecutionState::Cancelled
            );
            assert_eq!(
                cancelled
                    .cancellation()
                    .unwrap()
                    .provenance
                    .as_ref()
                    .unwrap()["actor"],
                "fleet-reconciler"
            );
            assert_eq!(
                cancelled
                    .cancellation()
                    .unwrap()
                    .provenance
                    .as_ref()
                    .unwrap()["cause"],
                "reconcile"
            );
            assert_eq!(cancelled.cancellation_reason(), Some("runner_removed"));

            let retry = retryable_cook_attempt(&store, &cancelled)
                .expect("reconcile cancellation leaves the Cook admitted")
                .expect("durable Cook retry");
            assert_eq!(retry.cook_id, cook_id);
            assert_eq!(retry.attempt, 2);
            retry_admission_in_root(&store, &store.read_record(run_id).unwrap())
                .expect("reconcile-cancelled attempt admits a durable Cook retry");

            // An operator cancelling the Cook ends the mission: no retry.
            agent_task_lifecycle::cancel_run_in_store(&store, cook_id, Some("operator stop"))
                .expect("operator cancels the Cook");
            let error = retry_admission_in_root(&store, &store.read_record(run_id).unwrap())
                .expect_err("operator cancellation fences retries");
            assert!(
                error.message.contains("Cook mission was cancelled"),
                "{error:?}"
            );
        });
    }

    fn reserved_retry_fixture() -> (
        homeboy_core::test_support::HermeticTestContext,
        agent_task_lifecycle::AgentTaskLifecycleStore,
        tempfile::TempDir,
        agent_task_lifecycle::AgentTaskRunRecord,
    ) {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
        let workspace = tempfile::tempdir_in(context.temp_dir()).expect("workspace");
        let cook_id = "rooted-retry-cook";
        let run_id = "rooted-retry-attempt-1";
        let plan = one_task_plan("rooted-retry-plan", workspace.path());
        agent_task_lifecycle::submit_plan_in_store(&store, &plan, Some(run_id))
            .expect("persist source attempt");
        store
            .rewrite_record_for_test(run_id, |record| {
                record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
                record.set_cook_membership_for_test(cook_id, 1);
                true
            })
            .expect("fail source attempt");
        store
            .advance_runner_phase(run_id, |record, write| {
                record.runner_phase_mut(write).pre_execution_failure = Some(json!({
                    "phase": "runner_preflight",
                    "retryable": true,
                }));
                true
            })
            .expect("mark retryable source attempt");
        persist_single_attempt_recipe(&store, cook_id, run_id, &plan);
        agent_task_lifecycle::record_cook_attempt_in_store(&store, cook_id, 1, run_id)
            .expect("index source attempt");
        let source = store.read_record(run_id).expect("read source attempt");

        (context, store, workspace, source)
    }

    #[test]
    fn retry_resolves_mission_and_superseded_attempt_to_latest_durable_attempt() {
        let (_context, store, _workspace, source) = reserved_retry_fixture();
        let recipes = super::super::cook_recipe::CookRecipeStore::for_lifecycle_store(&store);
        let mut recipe = recipes.load_recipe("rooted-retry-cook").unwrap();
        let mut latest = recipe.attempts[0].clone();
        latest.run_id = format!("{}-transport-retry", source.run_id);
        let latest_id = latest.run_id.clone();
        recipe.attempts.push(latest);
        recipes.persist_recipe(&recipe).unwrap();
        for id in ["rooted-retry-cook", source.run_id.as_str()] {
            assert_eq!(
                resolve_retry_run_id_in_store(&store, id).unwrap(),
                latest_id
            );
        }
    }

    #[test]
    fn execution_step_cook_retry_reservation_freezes_preparation_before_recipe_binding_in_injected_root(
    ) {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (_context, store, _workspace, source) = reserved_retry_fixture();
            let cook_id = "rooted-retry-cook";
            let recipe_store =
                super::super::cook_recipe::CookRecipeStore::for_lifecycle_store(&store);

            let mut retry = retryable_cook_attempt(&store, &source)
                .expect("read rooted recipe")
                .expect("Cook retry");

            assert_eq!(retry.cook_id, cook_id);
            assert_eq!(retry.attempt, 1);
            assert!(retry.replaces_source_attempt);
            retry.plan.workspace_identity = Some(
                homeboy_runner_contract::WorkspaceIdentity::new("test", "retry-workspace").unwrap(),
            );
            retry.plan.tasks[0]
                .instructions
                .push_str("\nCook-authored frozen remediation before reservation");
            retry.plan.rebuild_homeboy_plan();
            assert!(
                agent_task_lifecycle::retry_with_force_and_preflight_in_store(
                    &store,
                    &source.run_id,
                    Some("incomplete-cook-reservation"),
                    false,
                    &|_| Ok(())
                )
                .is_err(),
                "a generic writer cannot create an unprepared recipe-owned Cook retry"
            );
            assert!(!store.record_exists("incomplete-cook-reservation").unwrap());
            let reserved = reserve_cook_retry_lifecycle(
                &store,
                &source,
                &retry,
                "rooted-reserved-retry",
                false,
                &|_| Ok(()),
            )
            .expect("reserve Cook successor");
            let record = store.read_record(&reserved.run_id).unwrap();
            let persisted =
                agent_task_lifecycle::load_controller_plan_in_store(&store, &reserved.run_id)
                    .unwrap();
            assert_eq!(
                persisted.tasks[0].instructions, retry.plan.tasks[0].instructions,
                "the first successor plan already contains final Cook remediation"
            );
            assert_eq!(persisted.tasks[0].inputs, retry.plan.tasks[0].inputs);
            assert_eq!(persisted.options, retry.plan.options);
            let intent = super::super::load_execution_intent(
                &store,
                record.current_execution_intent_id().unwrap(),
            )
            .unwrap();
            let super::super::ExecutionStepMode::QueuedRun {
                retry_preparation: Some(preparation),
            } = intent.mode
            else {
                panic!("Cook reservation must freeze its final preparation")
            };
            // Submission changes exactly these authority fields, not the work.
            assert!(persisted.workspace_owner_lease.is_some());
            assert_ne!(
                persisted.workspace_owner_lease,
                preparation.plan.workspace_owner_lease
            );
            assert_ne!(
                persisted.workspace_lifecycle_revision,
                preparation.plan.workspace_lifecycle_revision
            );
            let mut work = persisted.clone();
            work.workspace_owner_lease = preparation.plan.workspace_owner_lease.clone();
            work.workspace_lifecycle_revision = preparation.plan.workspace_lifecycle_revision;
            assert_eq!(work, preparation.plan);
            assert_eq!(preparation.source_run_id, source.run_id);
            assert_eq!(preparation.cook_id, cook_id);
            assert_eq!(preparation.attempt, retry.attempt);
            assert!(cook_retry_plans_match(&preparation.plan, &persisted));
            assert!(
                !recipe_store
                    .load_recipe(cook_id)
                    .unwrap()
                    .attempts
                    .iter()
                    .any(|attempt| attempt.run_id == reserved.run_id),
                "reservation intent precedes recipe binding"
            );
            assert_eq!(
                intent.step.env.public_env["HOMEBOY_DATA_DIR"],
                store.data_root().display().to_string()
            );
            prepare_reserved_cook_retry(&store, &reserved.run_id, &preparation).unwrap();
            std::fs::remove_file(store.controller_plan_path(&reserved.run_id)).unwrap();
            prepare_reserved_cook_retry(&store, &reserved.run_id, &preparation).unwrap();
            assert_eq!(
                store.read_controller_plan(&reserved.run_id).unwrap(),
                preparation.plan
            );
            assert_eq!(
                recipe_store
                    .load_recipe(cook_id)
                    .unwrap()
                    .attempts
                    .iter()
                    .filter(|attempt| attempt.run_id == reserved.run_id)
                    .count(),
                1
            );
            let mut conflicting = preparation.clone();
            conflicting.plan.tasks[0]
                .instructions
                .push_str(" conflicting repair");
            assert!(prepare_reserved_cook_retry(&store, &reserved.run_id, &conflicting).is_err());
            assert_eq!(
                store.read_controller_plan(&reserved.run_id).unwrap(),
                preparation.plan
            );
            // Execution materializes the bound attempt's workspace into the
            // controller plan; a re-entered preparation still admits it (#16634).
            let mut materialized = preparation.plan.clone();
            materialized.tasks[0].metadata["cook_provision"] =
                serde_json::json!({"action": "existing", "provider_identity": "native"});
            store
                .write_controller_plan(&reserved.run_id, &materialized)
                .unwrap();
            prepare_reserved_cook_retry(&store, &reserved.run_id, &preparation).unwrap();
            assert!(prepare_reserved_cook_retry(&store, &reserved.run_id, &conflicting).is_err());
            // Base capture then pins the Cook's base onto the bound attempt.
            let mut recipe = recipe_store.load_recipe(cook_id).unwrap();
            let bound = recipe
                .attempts
                .iter_mut()
                .find(|attempt| attempt.run_id == reserved.run_id)
                .unwrap();
            bound.plan.cook_workspace_base = Some(crate::agent_task_lifecycle::CookWorkspaceBase {
                base: "main".into(),
                sha: "abc123".into(),
                provenance: "fixture".into(),
                remote_freshness: "fixture".into(),
            });
            recipe_store.persist_recipe(&recipe).unwrap();
            prepare_reserved_cook_retry(&store, &reserved.run_id, &preparation).unwrap();
            assert!(prepare_reserved_cook_retry(&store, &reserved.run_id, &conflicting).is_err());
            // A record written before retry lineage was typed is refused.
            let mut untyped = store.read_record(&reserved.run_id).unwrap();
            untyped.set_retry_lineage_for_test(None);
            untyped.metadata_for_test()["retry_of"] = json!(preparation.source_run_id);
            store.write_record(&untyped).unwrap();
            assert!(prepare_reserved_cook_retry(&store, &reserved.run_id, &preparation).is_err());
        });
    }

    #[test]
    fn retry_preparation_failure_settles_observation_without_advancing_cook_status() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let (_context, store, _workspace, source) = reserved_retry_fixture();
            let retry = retryable_cook_attempt(&store, &source).unwrap().unwrap();
            let reservation = reserve_cook_retry_lifecycle(
                &store,
                &source,
                &retry,
                "failed-preparation",
                false,
                &|_| Ok(()),
            )
            .unwrap();
            let record = store.read_record(&reservation.run_id).unwrap();
            let intent = super::super::current_execution_intent(&store, &record)
                .unwrap()
                .unwrap();
            let super::super::ExecutionStepMode::QueuedRun {
                retry_preparation: Some(preparation),
            } = intent.mode
            else {
                panic!("retry preparation")
            };
            // Corrupt only the persisted work, before recipe/index binding.
            let mut plan = store.read_controller_plan(&reservation.run_id).unwrap();
            plan.tasks[0]
                .instructions
                .push_str(" conflicting durable work");
            store
                .write_controller_plan(&reservation.run_id, &plan)
                .unwrap();
            assert!(
                prepare_reserved_cook_retry(&store, &reservation.run_id, &preparation).is_err()
            );
            let failed = store.read_record(&reservation.run_id).unwrap();
            assert_eq!(
                failed.state(),
                homeboy_lifecycle_contract::RunExecutionState::Failed
            );
            let row = store
                .open_observation_readonly()
                .unwrap()
                .get_run(&reservation.run_id)
                .unwrap()
                .unwrap();
            assert_eq!(row.status, "fail");
            assert!(row.finished_at.is_some());
            let recipes = super::super::CookRecipeStore::for_lifecycle_store(&store);
            let subject = super::super::cook_recipe::resolve_cook_continuation_in_store(
                &recipes,
                &store,
                "rooted-retry-cook",
                &[],
            )
            .unwrap();
            assert_eq!(subject.run_id, source.run_id);
            let status = agent_task_lifecycle::reconcile_status_in_store(
                &store,
                &reservation.run_id,
                Default::default(),
                false,
            )
            .unwrap()
            .record;
            assert_eq!(
                status.state(),
                homeboy_lifecycle_contract::RunExecutionState::Failed
            );
            assert_eq!(
                status.runner_phase().failure()["phase"],
                "retry_preparation"
            );
            assert!(status.totals.is_some());
        });
    }

    #[test]
    fn retry_identity_ignores_rebuilt_projection_but_preserves_effective_timeout() {
        let workspace = tempfile::tempdir().unwrap();
        let mut overridden = one_task_plan("timeout-retry", workspace.path());
        overridden.options.timeout_ms = Some(7_200_000);
        overridden.tasks[0].limits.timeout_ms = Some(7_200_000);
        // The override changes authoritative fields without refreshing the
        // cached Homeboy projection. Deserialization always rebuilds it.
        let frozen: AgentTaskPlan =
            serde_json::from_value(serde_json::to_value(&overridden).unwrap()).unwrap();
        assert_ne!(overridden.homeboy_plan.policy, frozen.homeboy_plan.policy);
        let mut rebuilt = overridden.clone();
        rebuilt.rebuild_homeboy_plan();
        assert_eq!(rebuilt, frozen, "only homeboy_plan differs");
        assert!(cook_retry_plans_match(&overridden, &frozen));
        let mut different_work = frozen.clone();
        different_work.tasks[0].limits.timeout_ms = Some(50);
        assert!(!cook_retry_plans_match(&overridden, &different_work));
        different_work = frozen.clone();
        different_work.tasks[0].instructions.push_str("other work");
        assert!(!cook_retry_plans_match(&overridden, &different_work));
        different_work = frozen;
        different_work.workspace_identity =
            Some(homeboy_runner_contract::WorkspaceIdentity::new("test", "other").unwrap());
        assert!(!cook_retry_plans_match(&overridden, &different_work));
    }

    /// homeboy#17676: a queued gate-fix follow-up is dispatched from its recipe
    /// plan into an attested controller baseline, and Lab routing then stamps
    /// its placement decision. Neither is different work, so retry admission
    /// must still recognize the durable plan as the recipe attempt.
    #[test]
    fn retry_identity_ignores_dispatch_baseline_rebinding_and_lab_placement() {
        let workspace = tempfile::tempdir().unwrap();
        let baseline = tempfile::tempdir().unwrap();
        let recipe_plan = one_task_plan("dispatched-follow-up", workspace.path());
        let baseline_root = baseline.path().display().to_string();
        let mut dispatched = recipe_plan.clone();
        dispatched.tasks[0].workspace.root = Some(baseline_root.clone());
        WorkspaceEvidence::Identity.set(
            &mut dispatched.tasks[0].metadata,
            json!({
                "canonical_path": baseline_root,
                "git_representation": "file",
            }),
        );
        let decision = |workspace: &str| {
            homeboy_lab_contract::ExecutionPlacementDecision::controller_local(
                "test",
                "1",
                homeboy_lab_contract::ExecutionPlacementIdentity {
                    task: "task".to_string(),
                    candidate: None,
                    base: None,
                    repository: "repo".to_string(),
                    workspace: workspace.to_string(),
                },
                homeboy_lab_contract::Placement::Auto,
            )
        };
        dispatched.execution_placement_invalidation =
            decision("before").invalidated_by(&decision("after"));
        assert!(dispatched.execution_placement_invalidation.is_some());
        assert!(cook_retry_plans_match(&recipe_plan, &dispatched));

        // A first-attempt style dispatch also records where it came from.
        let mut first_attempt_style = dispatched.clone();
        WorkspaceEvidence::Continuation.set(
            &mut first_attempt_style.tasks[0].metadata,
            json!({
                "task_workspace": { "root": recipe_plan.tasks[0].workspace.root },
            }),
        );
        first_attempt_style.tasks[0].bind_initial_candidate_baseline(InitialCandidateBaseline {
            source_root: None,
            commit: "abc".to_string(),
            tree: "def".to_string(),
        });
        assert!(cook_retry_plans_match(&recipe_plan, &first_attempt_style));

        // A root move without an attestation of that exact root is still
        // different work.
        let mut unattested = dispatched.clone();
        WorkspaceEvidence::Identity.set(
            &mut unattested.tasks[0].metadata,
            json!({"canonical_path": "/somewhere/else", "git_representation": "file"}),
        );
        assert!(!cook_retry_plans_match(&recipe_plan, &unattested));
        let mut continued_elsewhere = first_attempt_style.clone();
        WorkspaceEvidence::Continuation.set(
            &mut continued_elsewhere.tasks[0].metadata,
            json!({"task_workspace": {"root": "/another/source"}}),
        );
        assert!(!cook_retry_plans_match(&recipe_plan, &continued_elsewhere));

        // A follow-up's recipe plan already carries the attestation of its
        // source attempt's workspace; dispatch keeps it as the predecessor
        // (#21187).
        let mut follow_up_recipe = first_attempt_style.clone();
        follow_up_recipe.execution_placement_invalidation = None;
        let next_baseline = tempfile::tempdir().unwrap();
        for root in [&baseline, &next_baseline] {
            std::fs::create_dir(root.path().join(".git")).unwrap();
        }
        follow_up_recipe.tasks[0].workspace.root = recipe_plan.tasks[0].workspace.root.clone();
        let mut follow_up = follow_up_recipe.clone();
        follow_up.tasks[0].workspace.root = Some(next_baseline.path().display().to_string());
        super::super::cook_workspace::bind_dispatch_workspace_attestations(&mut follow_up).unwrap();
        assert!(cook_retry_plans_match(&follow_up_recipe, &follow_up));
        // The next follow-up inherits that predecessor as well.
        let mut third = follow_up.clone();
        third.tasks[0].workspace.root = Some(baseline_root.clone());
        super::super::cook_workspace::bind_dispatch_workspace_attestations(&mut third).unwrap();
        assert!(cook_retry_plans_match(&follow_up, &third));
        assert!(!cook_retry_plans_match(&follow_up_recipe, &third));
        let mut unattested_follow_up = follow_up;
        unattested_follow_up.tasks[0].workspace.root = Some("/somewhere/else".to_string());
        assert!(!cook_retry_plans_match(
            &follow_up_recipe,
            &unattested_follow_up
        ));

        // Real work changes are still detected underneath the evidence.
        let mut different_work = dispatched.clone();
        different_work.tasks[0].instructions.push_str("other work");
        assert!(!cook_retry_plans_match(&recipe_plan, &different_work));
        let mut different_branch = dispatched;
        different_branch.tasks[0].workspace.branch = Some("other-branch".to_string());
        assert!(!cook_retry_plans_match(&recipe_plan, &different_branch));
    }

    /// Submission stamps the submitting caller's `client_context` from the
    /// ambient `HOMEBOY_CALLER_CONTEXT`/`HOMEBOY_REQUESTER`. A Cook retry
    /// prepared without it, or submitted by a different session, is the same
    /// work; before this, every Cook retry from an external session failed with
    /// "reserved controller plan differs from the frozen retry preparation".
    #[test]
    fn retry_identity_ignores_the_submitting_caller_context() {
        let workspace = tempfile::tempdir().unwrap();
        let prepared = one_task_plan("caller-retry", workspace.path());
        for (expected, observed) in [
            (
                Value::Null,
                json!({"client_context": {"caller_context": "sample:session:b"}}),
            ),
            (
                json!({"client_context": {"caller_context": "sample:session:a"}, "repo": "r"}),
                json!({"client_context": {"requester": "sample:user:1"}, "repo": "r"}),
            ),
        ] {
            let mut expected_plan = prepared.clone();
            expected_plan.metadata = expected;
            let mut frozen = prepared.clone();
            frozen.metadata = observed;
            assert!(cook_retry_plans_match(&expected_plan, &frozen));
            frozen.metadata["repo"] = json!("other work");
            assert!(!cook_retry_plans_match(&expected_plan, &frozen));
        }
    }

    #[test]
    fn local_execution_persists_terminal_state_cleanup_and_candidate_artifacts() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
            let workspace = tempfile::tempdir().expect("workspace");
            initialize_workspace(workspace.path());
            let run_id = "same-local-follow-up-run";

            let result = run_loaded_plan_with_derived_cook_baseline_in_store(
                &store,
                one_task_plan("first-local-follow-up", workspace.path()),
                Some(run_id),
                Arc::new(SuccessfulExecutor),
                None,
                Some(HarvestExecutionContext::default()),
            )
            .expect("execute through the explicit lifecycle store");
            assert_eq!(result.exit_code, 0);

            let record = store.read_record(run_id).expect("rooted terminal record");
            assert_eq!(
                record.state(),
                homeboy_lifecycle_contract::RunExecutionState::Succeeded
            );
            assert_eq!(
                record.provider_executions()[0].state,
                crate::agent_task_lifecycle::ProviderExecutionState::Succeeded
            );
            let aggregate = store.read_aggregate(run_id).expect("rooted aggregate");
            assert!(aggregate.outcomes[0].candidate.is_some());
            assert!(aggregate.outcomes[0]
                .artifacts
                .iter()
                .filter_map(|artifact| artifact.path.as_deref())
                .all(|path| Path::new(path).starts_with(store.artifact_root())));
            let scratch_index = store.data_root().join("controller-scratch/resources.json");
            let scratch = std::fs::read_to_string(scratch_index).expect("rooted scratch index");
            assert!(scratch.contains(run_id));
        });
    }

    #[test]
    fn unnamed_local_execution_remains_ephemeral() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
        let workspace = tempfile::tempdir().expect("workspace");
        initialize_workspace(workspace.path());

        let result = run_loaded_plan_with_derived_cook_baseline_in_store(
            &store,
            one_task_plan("ephemeral-local-run", workspace.path()),
            None,
            Arc::new(SuccessfulExecutor),
            None,
            Some(HarvestExecutionContext::default()),
        )
        .expect("execute without a durable run id");

        assert_eq!(result.exit_code, 0);
        assert!(agent_task_lifecycle::list_records_in_store(&store)
            .expect("list lifecycle records")
            .is_empty());
    }
}
