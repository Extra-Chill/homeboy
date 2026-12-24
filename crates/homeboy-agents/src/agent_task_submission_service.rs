//! Owning service for durable agent-task submission of an already prepared plan.
//!
//! Adapters prepare and admit plans upstream. This service owns one sequence:
//! durable submit or existing-record reuse, queue-only acknowledgement or a
//! legal running transition, scheduler invocation, aggregate persistence, and
//! the canonical control-plane submission projection.

use homeboy_control_plane_contract::{
    ControlPlaneActionOutcome, ControlPlaneSubmissionAcknowledgement,
    ControlPlaneSubmissionRequest, RunId, CONTROL_PLANE_SUBMISSION_ACKNOWLEDGEMENT_SCHEMA,
    CONTROL_PLANE_SUBMISSION_REQUEST_SCHEMA,
};
use homeboy_lifecycle_contract::RunExecutionState;

use crate::agent_task_lifecycle::{
    self, AgentTaskLifecycleStore, AgentTaskRunRecord, ControlPlaneSubmission,
};
use crate::agent_task_scheduler::{
    AgentTaskAggregate, AgentTaskPlan, AgentTaskScheduler, HarvestExecutionContext,
    SharedAgentTaskExecutor,
};
use crate::agent_task_service::{
    aggregate_exit_code, bind_runner_snapshot_workspace_attestations, DerivedCookBaselineCapability,
};
use homeboy_core::{Error, Result};
use serde_json::Value;
use std::fs::OpenOptions;
use std::ops::ControlFlow;

pub struct PreparedAgentTaskSubmission {
    // Boxed: the plan is KiBs, and a prepared submission is moved through
    // each builder step and frame of the provider dispatch path.
    plan: Box<AgentTaskPlan>,
    lifecycle_store: Option<AgentTaskLifecycleStore>,
    harvest_context: Option<HarvestExecutionContext>,
    queued_plan_enrichment: bool,
    claimed_plan_enrichment: bool,
}

impl PreparedAgentTaskSubmission {
    pub fn new(plan: AgentTaskPlan) -> Self {
        Self {
            plan: Box::new(plan),
            lifecycle_store: None,
            harvest_context: None,
            queued_plan_enrichment: false,
            claimed_plan_enrichment: false,
        }
    }

    pub fn with_lifecycle_store(mut self, store: AgentTaskLifecycleStore) -> Self {
        self.lifecycle_store = Some(store);
        self
    }

    pub fn with_harvest_context(mut self, harvest_context: HarvestExecutionContext) -> Self {
        self.harvest_context = Some(harvest_context);
        self
    }

    pub(crate) fn with_queued_plan_enrichment(mut self) -> Self {
        self.queued_plan_enrichment = true;
        self
    }

    pub(crate) fn with_claimed_plan_enrichment(mut self) -> Self {
        self.claimed_plan_enrichment = true;
        self
    }
}

#[derive(Debug)]
pub struct AgentTaskSubmissionOutcome {
    pub acknowledgement: ControlPlaneSubmissionAcknowledgement,
    // Boxed: each record is several KiB, and this outcome is returned by
    // value through every frame of the provider dispatch path.
    pub submitted: Box<AgentTaskRunRecord>,
    pub record: Box<AgentTaskRunRecord>,
    pub aggregate: Option<AgentTaskAggregate>,
    pub exit_code: i32,
}

#[derive(Clone)]
struct SubmissionIdentity {
    idempotency_key: String,
    actor: String,
    accepted_at: String,
}

pub fn prepared_submission_request(
    run_id: Option<&str>,
    queue_only: bool,
    actor: impl Into<String>,
) -> Result<ControlPlaneSubmissionRequest> {
    let run = match run_id {
        Some(run_id) => RunId::new(run_id).map_err(|error| {
            Error::validation_invalid_argument(
                "run_id",
                error.to_string(),
                Some(run_id.to_string()),
                None,
            )
        })?,
        None => RunId::new(format!("agent-task-{}", uuid::Uuid::new_v4()))
            .expect("generated run id is valid"),
    };
    Ok(ControlPlaneSubmissionRequest {
        schema: CONTROL_PLANE_SUBMISSION_REQUEST_SCHEMA.to_string(),
        idempotency_key: run.as_str().to_string(),
        actor: actor.into(),
        run,
        queue_only,
    })
}

pub fn submit_prepared_plan(
    request: &ControlPlaneSubmissionRequest,
    prepared: PreparedAgentTaskSubmission,
    executor: SharedAgentTaskExecutor,
) -> Result<AgentTaskSubmissionOutcome> {
    submit_prepared_plan_inner(request, prepared, Some(executor), None)
}

pub fn queue_prepared_plan(
    request: &ControlPlaneSubmissionRequest,
    prepared: PreparedAgentTaskSubmission,
) -> Result<AgentTaskSubmissionOutcome> {
    if !request.queue_only {
        return Err(Error::validation_invalid_argument(
            "queue_only",
            "queue submission requires queue_only=true",
            None,
            None,
        ));
    }
    submit_prepared_plan_inner(request, prepared, None, None)
}

pub(crate) fn submit_prepared_plan_with_cook_baseline(
    request: &ControlPlaneSubmissionRequest,
    prepared: PreparedAgentTaskSubmission,
    executor: SharedAgentTaskExecutor,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
) -> Result<AgentTaskSubmissionOutcome> {
    submit_prepared_plan_inner(request, prepared, Some(executor), derived_cook_baseline)
}

pub(crate) fn execute_claimed_plan(
    run_id: &str,
    mut prepared: PreparedAgentTaskSubmission,
    executor: SharedAgentTaskExecutor,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
) -> Result<AgentTaskSubmissionOutcome> {
    let request = prepared_submission_request(Some(run_id), false, "homeboy-claimed-run")?;
    let lifecycle_store = prepared
        .lifecycle_store
        .clone()
        .map(Ok)
        .unwrap_or_else(AgentTaskLifecycleStore::from_environment)?;
    prepared.lifecycle_store = Some(lifecycle_store.clone());
    with_submission_lock(&lifecycle_store, run_id, || {
        // Admission runs in its own stack frame, so its temporaries are not
        // held under the agent execution below.
        let (identity, existing, harvest_context) =
            match admit_claimed_plan(&request, &lifecycle_store, run_id, &mut prepared)? {
                ControlFlow::Break(outcome) => return Ok(outcome),
                ControlFlow::Continue(admitted) => admitted,
            };
        let aggregate = run_with_scheduler(
            &lifecycle_store,
            (*prepared.plan).clone(),
            run_id,
            executor,
            derived_cook_baseline,
            harvest_context,
        )?;
        let record = lifecycle_store.record_run_aggregate(run_id, &prepared.plan, &aggregate)?;
        acknowledgement_outcome(
            &identity,
            existing,
            Some(record),
            Some(aggregate.clone()),
            aggregate_exit_code(&aggregate),
            false,
            ControlPlaneActionOutcome::Succeeded,
        )
    })
}

/// Validates a claimed run and binds its plan for execution. A terminal run
/// breaks with its reused outcome.
fn admit_claimed_plan(
    request: &ControlPlaneSubmissionRequest,
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    prepared: &mut PreparedAgentTaskSubmission,
) -> Result<
    ControlFlow<
        AgentTaskSubmissionOutcome,
        (
            SubmissionIdentity,
            AgentTaskRunRecord,
            HarvestExecutionContext,
        ),
    >,
> {
    let existing = lifecycle_store.read_record(run_id)?;
    let identity = submission_identity(request, &prepared.plan, Some(&existing), false, true)?;
    if let Some(outcome) = terminal_reuse_outcome(&identity, lifecycle_store, existing.clone())? {
        return Ok(ControlFlow::Break(outcome));
    }
    if existing.state() != RunExecutionState::Running {
        return Err(Error::validation_invalid_argument(
            "run",
            format!(
                "claimed agent-task run '{}' must be running before execution",
                existing.run_id
            ),
            Some(existing.run_id),
            None,
        ));
    }

    let harvest_context = match prepared
        .harvest_context
        .take()
        .map(Ok)
        .unwrap_or_else(HarvestExecutionContext::from_current_process)
    {
        Ok(context) => context,
        Err(error) => {
            lifecycle_store.record_pre_execution_failure(
                run_id,
                &prepared.plan,
                "validate_harvest_transport",
                &error,
            )?;
            return Err(error);
        }
    };
    if harvest_context.snapshot_signaled() {
        bind_runner_snapshot_workspace_attestations(&mut prepared.plan)?;
    }
    lifecycle_store.write_controller_plan(run_id, &prepared.plan)?;
    lifecycle_store.advance_control_plane_submission(
        run_id,
        &submission_binding(request, &prepared.plan, &identity)?,
    )?;
    Ok(ControlFlow::Continue((identity, existing, harvest_context)))
}

pub(crate) fn stage_prepared_plan(
    request: &ControlPlaneSubmissionRequest,
    prepared: PreparedAgentTaskSubmission,
) -> Result<AgentTaskRunRecord> {
    validate_submission_request(request)?;
    let lifecycle_store = prepared
        .lifecycle_store
        .clone()
        .map(Ok)
        .unwrap_or_else(AgentTaskLifecycleStore::from_environment)?;
    with_submission_lock(&lifecycle_store, request.run.as_str(), || {
        let existing = load_existing_record(&lifecycle_store, request.run.as_str())?;
        let identity = submission_identity(
            request,
            &prepared.plan,
            existing.as_ref(),
            prepared.queued_plan_enrichment,
            prepared.claimed_plan_enrichment,
        )?;
        if let Some(existing) = existing {
            if existing.state().is_terminal()
                && !crate::agent_task_service::cook_pre_execution::retryable_pre_execution_failure(
                    &existing,
                )
            {
                return Ok(existing);
            }
            if existing.state() == RunExecutionState::Running {
                return Err(Error::validation_invalid_argument(
                    "run",
                    format!("agent-task run '{}' is already running", existing.run_id),
                    Some(existing.run_id),
                    None,
                )
                .with_retryable(true));
            }
        }
        persist_plan(
            &lifecycle_store,
            &prepared.plan,
            request.run.as_str(),
            submission_binding(request, &prepared.plan, &identity)?,
        )
    })
}

pub(crate) fn execute_ephemeral_prepared_plan(
    mut prepared: PreparedAgentTaskSubmission,
    executor: SharedAgentTaskExecutor,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
) -> Result<AgentTaskAggregate> {
    let harvest_context = prepared
        .harvest_context
        .take()
        .map(Ok)
        .unwrap_or_else(HarvestExecutionContext::from_current_process)?;
    if harvest_context.snapshot_signaled() {
        bind_runner_snapshot_workspace_attestations(&mut prepared.plan)?;
    }
    let scheduler =
        AgentTaskScheduler::new_controller(executor).with_harvest_context(harvest_context);
    let scheduler = match prepared.lifecycle_store {
        Some(store) => scheduler.with_lifecycle_store(store),
        None => scheduler,
    };
    Ok(scheduler.run_with_derived_cook_baseline(*prepared.plan, derived_cook_baseline))
}

pub(crate) fn reject_prepared_plan(
    request: &ControlPlaneSubmissionRequest,
    prepared: PreparedAgentTaskSubmission,
    phase: &str,
    error: &Error,
) -> Result<AgentTaskRunRecord> {
    validate_submission_request(request)?;
    let lifecycle_store = prepared
        .lifecycle_store
        .clone()
        .map(Ok)
        .unwrap_or_else(AgentTaskLifecycleStore::from_environment)?;
    with_submission_lock(&lifecycle_store, request.run.as_str(), || {
        let existing = load_existing_record(&lifecycle_store, request.run.as_str())?;
        let identity = submission_identity(
            request,
            &prepared.plan,
            existing.as_ref(),
            prepared.queued_plan_enrichment,
            prepared.claimed_plan_enrichment,
        )?;
        if existing.as_ref().is_some_and(|record| {
            record.state().is_terminal()
                && !crate::agent_task_service::cook_pre_execution::retryable_pre_execution_failure(
                    record,
                )
        }) {
            return Ok(existing.expect("terminal record"));
        }
        let submitted = if existing
            .as_ref()
            .is_some_and(|record| record.state() == RunExecutionState::Running)
        {
            lifecycle_store.write_controller_plan(request.run.as_str(), &prepared.plan)?;
            lifecycle_store.advance_control_plane_submission(
                request.run.as_str(),
                &submission_binding(request, &prepared.plan, &identity)?,
            )?;
            lifecycle_store.read_record(request.run.as_str())?
        } else {
            persist_plan(
                &lifecycle_store,
                &prepared.plan,
                request.run.as_str(),
                submission_binding(request, &prepared.plan, &identity)?,
            )?
        };
        lifecycle_store.record_pre_execution_failure(
            &submitted.run_id,
            &prepared.plan,
            phase,
            error,
        )
    })
}

fn submit_prepared_plan_inner(
    request: &ControlPlaneSubmissionRequest,
    mut prepared: PreparedAgentTaskSubmission,
    executor: Option<SharedAgentTaskExecutor>,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
) -> Result<AgentTaskSubmissionOutcome> {
    validate_submission_request(request)?;
    let lifecycle_store = prepared
        .lifecycle_store
        .clone()
        .map(Ok)
        .unwrap_or_else(AgentTaskLifecycleStore::from_environment)?;
    prepared.lifecycle_store = Some(lifecycle_store.clone());
    with_submission_lock(&lifecycle_store, request.run.as_str(), || {
        submit_prepared_plan_locked(request, prepared, executor, derived_cook_baseline)
    })
}

fn submit_prepared_plan_locked(
    request: &ControlPlaneSubmissionRequest,
    mut prepared: PreparedAgentTaskSubmission,
    executor: Option<SharedAgentTaskExecutor>,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
) -> Result<AgentTaskSubmissionOutcome> {
    let requested_run_id = request.run.as_str();
    let lifecycle_store = prepared
        .lifecycle_store
        .as_ref()
        .expect("submission store resolved before lock");

    let existing = load_existing_record(lifecycle_store, requested_run_id)?;
    let identity = submission_identity(
        request,
        &prepared.plan,
        existing.as_ref(),
        prepared.queued_plan_enrichment,
        prepared.claimed_plan_enrichment,
    )?;
    if let Some(existing) = existing {
        if let Some(outcome) = terminal_reuse_outcome(&identity, lifecycle_store, existing.clone())?
        {
            return Ok(outcome);
        }
        // A `Running` record only blocks resubmission while its owner is
        // actually alive. `mark_running_in_store` already treats a `Running`
        // record whose owner process is gone as reclaimable rather than a
        // conflict (recording `reclaimed_stale_running`); this earlier guard
        // must agree, or a controller recovering a stale child's `run_plan`
        // dispatch (`refresh_stale_running_child_actions` resets the action
        // for redispatch) can never get far enough to reach that reclaim.
        if existing.state() == RunExecutionState::Running
            && !accepted_runner_handoff_can_materialize(&existing)
            && existing.owner_process_is_running()
        {
            return Err(Error::validation_invalid_argument(
                "run",
                format!("agent-task run '{}' is already running", existing.run_id),
                Some(existing.run_id),
                None,
            )
            .with_retryable(true));
        }
    }

    let submitted = persist_plan(
        lifecycle_store,
        &prepared.plan,
        requested_run_id,
        submission_binding(request, &prepared.plan, &identity)?,
    )?;
    if request.queue_only {
        return acknowledgement_outcome(
            &identity,
            submitted,
            None,
            None,
            0,
            true,
            ControlPlaneActionOutcome::Succeeded,
        );
    }
    let executor = executor.ok_or_else(|| {
        Error::validation_invalid_argument(
            "queue_only",
            "executing submission requires an executor",
            None,
            None,
        )
    })?;

    let run_id = submitted.run_id.clone();
    let harvest_context = match prepared
        .harvest_context
        .take()
        .map(Ok)
        .unwrap_or_else(HarvestExecutionContext::from_current_process)
    {
        Ok(context) => context,
        Err(error) => {
            record_pre_execution_failure(
                lifecycle_store,
                &run_id,
                &prepared.plan,
                "validate_harvest_transport",
                &error,
            )?;
            return Err(error);
        }
    };
    if harvest_context.snapshot_signaled() {
        bind_runner_snapshot_workspace_attestations(&mut prepared.plan)?;
    }
    mark_running(lifecycle_store, &run_id)?;
    let aggregate = run_with_scheduler(
        lifecycle_store,
        (*prepared.plan).clone(),
        &run_id,
        executor,
        derived_cook_baseline,
        harvest_context,
    )?;
    let record = persist_aggregate(lifecycle_store, &run_id, &prepared.plan, &aggregate)?;
    acknowledgement_outcome(
        &identity,
        submitted,
        Some(record),
        Some(aggregate.clone()),
        aggregate_exit_code(&aggregate),
        false,
        ControlPlaneActionOutcome::Succeeded,
    )
}

fn validate_submission_request(request: &ControlPlaneSubmissionRequest) -> Result<()> {
    request
        .validate()
        .map_err(|error| Error::validation_invalid_argument("request", error.message, None, None))
}

fn load_existing_record(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<AgentTaskRunRecord>> {
    if !store.record_exists(run_id)? {
        return Ok(None);
    }
    store.read_record(run_id).map(Some)
}

fn terminal_reuse_outcome(
    identity: &SubmissionIdentity,
    store: &AgentTaskLifecycleStore,
    existing: AgentTaskRunRecord,
) -> Result<Option<AgentTaskSubmissionOutcome>> {
    if crate::agent_task_service::cook_pre_execution::retryable_pre_execution_failure(&existing) {
        return Ok(None);
    }
    if !existing.state().is_terminal() {
        return Ok(None);
    }
    let aggregate = match store.read_aggregate(&existing.run_id) {
        Ok(mut aggregate) => {
            // Reused run-plan results can be sent back to a Lab controller.
            crate::agent_task_artifacts::resolve_aggregate_runner_evidence(
                &mut aggregate,
                &store.artifact_root(),
            )?;
            crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate)
        }
        Err(_) => {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!(
                    "agent-task run '{}' is terminal with state {:?} but has no durable aggregate evidence",
                    existing.run_id, existing.state()
                ),
                Some(existing.run_id.clone()),
                Some(vec![format!(
                    "retry the child with: homeboy agent-task retry {} --run",
                    existing.run_id
                )]),
            ));
        }
    };
    acknowledgement_outcome(
        identity,
        existing,
        None,
        Some(aggregate.clone()),
        aggregate_exit_code(&aggregate),
        false,
        ControlPlaneActionOutcome::AlreadySatisfied,
    )
    .map(Some)
}

fn persist_plan(
    store: &AgentTaskLifecycleStore,
    plan: &AgentTaskPlan,
    run_id: &str,
    binding: ControlPlaneSubmission,
) -> Result<AgentTaskRunRecord> {
    store.submit_plan_for_control_plane(plan, run_id, Some(binding))
}

fn record_pre_execution_failure(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    plan: &AgentTaskPlan,
    phase: &str,
    error: &Error,
) -> Result<AgentTaskRunRecord> {
    store.record_pre_execution_failure(run_id, plan, phase, error)
}

fn mark_running(store: &AgentTaskLifecycleStore, run_id: &str) -> Result<AgentTaskRunRecord> {
    store.mark_running(run_id)
}

fn persist_aggregate(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    plan: &AgentTaskPlan,
    aggregate: &AgentTaskAggregate,
) -> Result<AgentTaskRunRecord> {
    store
        .open_observation_initialized()?
        .phase_timer(run_id)
        .time::<_, homeboy_core::Error>("publish.aggregate", || {
            store.record_run_aggregate(run_id, plan, aggregate)
        })
}

fn run_with_scheduler(
    store: &AgentTaskLifecycleStore,
    plan: AgentTaskPlan,
    run_id: &str,
    executor: SharedAgentTaskExecutor,
    derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    harvest_context: HarvestExecutionContext,
) -> Result<AgentTaskAggregate> {
    let scheduler = AgentTaskScheduler::new_controller(executor)
        .with_harvest_context(harvest_context)
        .with_lifecycle_store(store.clone());
    // Each executor attempt records its own `provider` span inside the
    // scheduler; this span is the scheduler pass around them.
    let observation = store.open_observation_initialized()?;
    observation
        .phase_timer(run_id)
        .time_with_outcome::<_, homeboy_core::Error>(
            "schedule",
            || {
                Ok(scheduler
                    .with_run_id(run_id.to_string())
                    .run_with_derived_cook_baseline(plan, derived_cook_baseline))
            },
            |aggregate| aggregate_exit_code(aggregate) != 0,
        )
}

fn acknowledgement_outcome(
    identity: &SubmissionIdentity,
    submitted: AgentTaskRunRecord,
    record: Option<AgentTaskRunRecord>,
    aggregate: Option<AgentTaskAggregate>,
    exit_code: i32,
    queued: bool,
    outcome: ControlPlaneActionOutcome,
) -> Result<AgentTaskSubmissionOutcome> {
    let record = record.unwrap_or_else(|| submitted.clone());
    let run = RunId::new(&record.run_id).map_err(|error| {
        Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(record.run_id.clone()),
            None,
        )
    })?;
    let resource = crate::orchestration::project_record(&record, None, None).map_err(|error| {
        Error::validation_invalid_argument("run", error.message, Some(record.run_id.clone()), None)
    })?;
    let acknowledgement = ControlPlaneSubmissionAcknowledgement {
        schema: CONTROL_PLANE_SUBMISSION_ACKNOWLEDGEMENT_SCHEMA.to_string(),
        acknowledgement: format!("{}:submission:{}", run.as_str(), identity.idempotency_key),
        run,
        idempotency_key: identity.idempotency_key.clone(),
        actor: identity.actor.clone(),
        accepted_at: identity.accepted_at.clone(),
        outcome,
        queued,
        resource,
        message: None,
    };
    Ok(AgentTaskSubmissionOutcome {
        acknowledgement,
        submitted: Box::new(submitted),
        record: Box::new(record),
        aggregate,
        exit_code,
    })
}

fn submission_identity(
    request: &ControlPlaneSubmissionRequest,
    plan: &AgentTaskPlan,
    existing: Option<&AgentTaskRunRecord>,
    queued_plan_enrichment: bool,
    claimed_plan_enrichment: bool,
) -> Result<SubmissionIdentity> {
    let Some(existing) = existing else {
        return Ok(SubmissionIdentity {
            idempotency_key: request.idempotency_key.clone(),
            actor: request.actor.clone(),
            accepted_at: agent_task_lifecycle::now_timestamp(),
        });
    };
    let task_ids = plan_task_ids(plan);
    let existing_task_ids = existing
        .tasks
        .iter()
        .map(|task| task.task_id.clone())
        .collect::<Vec<_>>();
    if existing.plan_id != plan.plan_id || existing_task_ids != task_ids {
        return Err(submission_conflict(
            request,
            "run id is already bound to a different plan identity",
        ));
    }
    let Some(binding) = existing
        .submission()
        .and_then(|submission| submission.control_plane.as_ref())
    else {
        // A run whose old binding could not be read is not an unbound run.
        agent_task_lifecycle::reject_retired_run_workspace_evidence(existing, &existing.run_id)?;
        return Ok(SubmissionIdentity {
            idempotency_key: request.idempotency_key.clone(),
            actor: request.actor.clone(),
            accepted_at: existing.submitted_at.clone(),
        });
    };
    let plan_fingerprint = plan_fingerprint(plan)?;
    let queue_to_run = queued_plan_enrichment
        && existing.state() == RunExecutionState::Queued
        && !request.queue_only;
    let claimed_queue_to_run = claimed_plan_enrichment
        && existing.state() == RunExecutionState::Running
        && binding.queue_only
        && !request.queue_only;
    let concurrent_queue_completion = queued_plan_enrichment
        && existing.state().is_terminal()
        && !binding.queue_only
        && !request.queue_only;
    // A retry or recovery of an attempt whose owner died re-prepares its plan,
    // so attempt-specific fields (workspace attestations, refreshed
    // admission) legitimately differ from the dead submission. The run and
    // plan identity above still bind it; the fresh plan rebinds the record.
    let dead_owner_recovery = !request.queue_only && attempt_owner_died(existing);
    let mut differing = Vec::new();
    for (field, matches) in [
        (
            "idempotency_key",
            binding.idempotency_key == request.idempotency_key,
        ),
        (
            "plan_sha256",
            binding.plan_sha256 == plan_fingerprint
                || queue_to_run
                || claimed_queue_to_run
                || concurrent_queue_completion
                || dead_owner_recovery,
        ),
    ] {
        if !matches {
            differing.push(field);
        }
    }
    if !differing.is_empty() {
        return Err(submission_conflict(
            request,
            &format!(
                "idempotency identity is already bound to different submission input (differing: {})",
                differing.join(", ")
            ),
        ));
    }
    Ok(SubmissionIdentity {
        idempotency_key: request.idempotency_key.clone(),
        actor: binding.actor.clone(),
        accepted_at: binding.accepted_at.clone(),
    })
}

/// Whether the bound attempt can no longer progress on its own: it stopped in
/// a retryable pre-execution failure, or it is `Running` with a dead owner
/// (the same stale-running reclaim `mark_running` performs).
fn attempt_owner_died(existing: &AgentTaskRunRecord) -> bool {
    crate::agent_task_service::cook_pre_execution::retryable_pre_execution_failure(existing)
        || (existing.state() == RunExecutionState::Running && !existing.owner_process_is_running())
}

fn submission_binding(
    request: &ControlPlaneSubmissionRequest,
    plan: &AgentTaskPlan,
    identity: &SubmissionIdentity,
) -> Result<ControlPlaneSubmission> {
    Ok(ControlPlaneSubmission {
        idempotency_key: identity.idempotency_key.clone(),
        actor: identity.actor.clone(),
        accepted_at: identity.accepted_at.clone(),
        plan_sha256: plan_fingerprint(plan)?,
        queue_only: request.queue_only,
    })
}

fn plan_task_ids(plan: &AgentTaskPlan) -> Vec<String> {
    plan.tasks.iter().map(|task| task.task_id.clone()).collect()
}

fn plan_fingerprint(plan: &AgentTaskPlan) -> Result<String> {
    let value = serde_json::to_value(plan)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    let bytes = serde_json::to_vec(&canonicalize_json(value))
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    Ok(homeboy_engine_primitives::content_hash::sha256_hex(&bytes))
}

fn canonicalize_json(value: Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .map(|(key, value)| (key, canonicalize_json(value)))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.into_iter().map(canonicalize_json).collect()),
        value => value,
    }
}

fn submission_conflict(request: &ControlPlaneSubmissionRequest, message: &str) -> Error {
    Error::validation_invalid_argument(
        "idempotency_key",
        message,
        Some(request.idempotency_key.clone()),
        None,
    )
}

fn accepted_runner_handoff_can_materialize(record: &AgentTaskRunRecord) -> bool {
    let Some(runner_id) = agent_task_lifecycle::execution_runner_id() else {
        return false;
    };
    record.runner_id() == Some(runner_id.as_str())
        && agent_task_lifecycle::CookRunState::accepted_lab_handoff(record)
}

fn with_submission_lock<T>(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    use fs4::fs_std::FileExt;

    let run_dir = lifecycle_store.run_dir(run_id);
    std::fs::create_dir_all(&run_dir).map_err(|error| {
        Error::internal_io(error.to_string(), Some(run_dir.display().to_string()))
    })?;
    let lock_path = run_dir.join("submission.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| {
            Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
        })?;
    lock.lock_exclusive().map_err(|error| {
        Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
    })?;
    let result = operation();
    let unlock = FileExt::unlock(&lock).map_err(|error| {
        Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
    });
    match (result, unlock) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_task::{
        AgentTaskExecutor, AgentTaskLimits, AgentTaskOutcome, AgentTaskOutcomeStatus,
        AgentTaskPolicy, AgentTaskRequest, AgentTaskWorkspace, AGENT_TASK_REQUEST_SCHEMA,
    };
    use crate::agent_task_scheduler::{AgentTaskExecutionContext, AgentTaskExecutorAdapter};
    use homeboy_core::test_support::with_isolated_home;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    #[derive(Clone)]
    struct CountingExecutor {
        calls: Arc<AtomicUsize>,
    }

    impl AgentTaskExecutorAdapter for CountingExecutor {
        fn execute(
            &self,
            request: AgentTaskRequest,
            _context: AgentTaskExecutionContext,
        ) -> AgentTaskOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            AgentTaskOutcome {
                task_id: request.task_id,
                status: AgentTaskOutcomeStatus::Succeeded,
                ..Default::default()
            }
        }
    }

    #[test]
    fn terminal_replay_returns_stable_acknowledgement_without_executing_twice() {
        with_isolated_home(|_| {
            let calls = Arc::new(AtomicUsize::new(0));
            let request = prepared_submission_request(
                Some("submission-terminal-replay"),
                false,
                "first-actor",
            )
            .expect("request");
            let executor = Arc::new(CountingExecutor {
                calls: Arc::clone(&calls),
            });

            let first = submit_prepared_plan(
                &request,
                PreparedAgentTaskSubmission::new(test_plan("submission-plan")),
                executor.clone(),
            )
            .expect("first submission");
            let replay = submit_prepared_plan(
                &request,
                PreparedAgentTaskSubmission::new(test_plan("submission-plan")),
                executor,
            )
            .expect("terminal replay");

            let store = homeboy_core::observation::ObservationStore::open_readonly().unwrap();
            let spans = store.phase_spans("submission-terminal-replay").unwrap();
            assert_eq!(
                spans
                    .spans
                    .iter()
                    .filter(|span| span.id == "provider")
                    .count(),
                1
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                replay.acknowledgement.outcome,
                ControlPlaneActionOutcome::AlreadySatisfied
            );
            assert_eq!(
                replay.acknowledgement.accepted_at,
                first.acknowledgement.accepted_at
            );
            assert_eq!(
                replay.acknowledgement.acknowledgement,
                first.acknowledgement.acknowledgement
            );
        });
    }

    #[test]
    fn queued_submission_executes_once_and_preserves_original_actor() {
        with_isolated_home(|_| {
            let calls = Arc::new(AtomicUsize::new(0));
            let queued_request =
                prepared_submission_request(Some("submission-queue-run"), true, "queue-actor")
                    .expect("queue request");
            let executor = Arc::new(CountingExecutor {
                calls: Arc::clone(&calls),
            });
            let queued = submit_prepared_plan(
                &queued_request,
                PreparedAgentTaskSubmission::new(test_plan("queue-plan")),
                executor.clone(),
            )
            .expect("queued submission");
            assert_eq!(calls.load(Ordering::SeqCst), 0);

            let run_request =
                prepared_submission_request(Some("submission-queue-run"), false, "runner-actor")
                    .expect("run request");
            let completed = submit_prepared_plan(
                &run_request,
                PreparedAgentTaskSubmission::new(test_plan("queue-plan")),
                executor,
            )
            .expect("execute queued submission");

            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(completed.acknowledgement.actor, "queue-actor");
            assert_eq!(
                completed.acknowledgement.accepted_at,
                queued.acknowledgement.accepted_at
            );
        });
    }

    #[test]
    fn staged_admission_survives_preparation_before_execution() {
        with_isolated_home(|_| {
            let run_id = "submission-staged-admission";
            let queued_request =
                prepared_submission_request(Some(run_id), true, "queue-actor").expect("queue");
            queue_prepared_plan(
                &queued_request,
                PreparedAgentTaskSubmission::new(test_plan("staged-plan")),
            )
            .expect("queued");

            let request =
                prepared_submission_request(Some(run_id), false, "run-actor").expect("run");
            let mut admitted = test_plan("staged-plan");
            admitted.metadata["selected_provider"] = json!("fallback");
            stage_prepared_plan(
                &request,
                PreparedAgentTaskSubmission::new(admitted.clone()).with_queued_plan_enrichment(),
            )
            .expect("stage admitted plan");
            assert_eq!(
                agent_task_lifecycle::load_plan(run_id)
                    .expect("staged plan")
                    .metadata["selected_provider"],
                "fallback"
            );

            admitted.metadata["prepared_workspace"] = json!(true);
            let calls = Arc::new(AtomicUsize::new(0));
            let outcome = submit_prepared_plan(
                &request,
                PreparedAgentTaskSubmission::new(admitted).with_queued_plan_enrichment(),
                Arc::new(CountingExecutor {
                    calls: Arc::clone(&calls),
                }),
            )
            .expect("execute prepared plan");

            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(outcome.record.state(), RunExecutionState::Succeeded);
        });
    }

    #[test]
    fn live_running_replay_does_not_repersist_or_execute() {
        with_isolated_home(|_| {
            let calls = Arc::new(AtomicUsize::new(0));
            let queued_request =
                prepared_submission_request(Some("submission-running-replay"), true, "queue-actor")
                    .expect("queue request");
            let executor = Arc::new(CountingExecutor {
                calls: Arc::clone(&calls),
            });
            submit_prepared_plan(
                &queued_request,
                PreparedAgentTaskSubmission::new(test_plan("running-plan")),
                executor.clone(),
            )
            .expect("queued submission");
            agent_task_lifecycle::mark_running("submission-running-replay").expect("mark running");

            let run_request = prepared_submission_request(
                Some("submission-running-replay"),
                false,
                "runner-actor",
            )
            .expect("run request");
            let error = submit_prepared_plan(
                &run_request,
                PreparedAgentTaskSubmission::new(test_plan("running-plan")),
                executor,
            )
            .expect_err("running replay must fail");

            assert!(error.message.contains("already running"));
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(
                agent_task_lifecycle::status("submission-running-replay")
                    .expect("record")
                    .state(),
                RunExecutionState::Running
            );
        });
    }

    #[test]
    fn run_id_cannot_be_reused_for_a_different_plan() {
        with_isolated_home(|_| {
            let request =
                prepared_submission_request(Some("submission-plan-conflict"), true, "actor")
                    .expect("request");
            let executor = Arc::new(CountingExecutor {
                calls: Arc::new(AtomicUsize::new(0)),
            });
            submit_prepared_plan(
                &request,
                PreparedAgentTaskSubmission::new(test_plan("first-plan")),
                executor.clone(),
            )
            .expect("first submission");

            let error = submit_prepared_plan(
                &request,
                PreparedAgentTaskSubmission::new(test_plan("other-plan")),
                executor,
            )
            .expect_err("plan collision must fail");
            assert!(error.message.contains("different plan identity"));
        });
    }

    #[test]
    fn queue_to_run_rejects_untrusted_plan_replacement() {
        with_isolated_home(|_| {
            let queued_request =
                prepared_submission_request(Some("submission-queue-replacement"), true, "actor")
                    .expect("queue request");
            let executor = Arc::new(CountingExecutor {
                calls: Arc::new(AtomicUsize::new(0)),
            });
            submit_prepared_plan(
                &queued_request,
                PreparedAgentTaskSubmission::new(test_plan("queue-replacement-plan")),
                executor.clone(),
            )
            .expect("queued submission");

            let run_request =
                prepared_submission_request(Some("submission-queue-replacement"), false, "actor")
                    .expect("run request");
            let mut replacement = test_plan("queue-replacement-plan");
            replacement.tasks[0].instructions = "different work".to_string();
            let error = submit_prepared_plan(
                &run_request,
                PreparedAgentTaskSubmission::new(replacement),
                executor,
            )
            .expect_err("untrusted replacement must fail");

            assert!(error.message.contains("different submission input"));
            assert!(error.message.contains("differing: plan_sha256"));
        });
    }

    /// An unbound run accepts any request, so a run bound under the retired
    /// metadata layout must not read as one.
    #[test]
    fn queued_run_bound_under_the_retired_layout_is_refused() {
        with_isolated_home(|_| {
            let run_id = "submission-retired-binding";
            let request =
                prepared_submission_request(Some(run_id), true, "queue-actor").expect("request");
            queue_prepared_plan(
                &request,
                PreparedAgentTaskSubmission::new(test_plan("retired-plan")),
            )
            .expect("queued submission");
            agent_task_lifecycle::rewrite_record_for_test(run_id, |record| {
                record.submission_for_test().control_plane = None;
                record.metadata_for_test()["control_plane_submission"] =
                    json!({"plan_sha256": "retired"});
            })
            .expect("retired row");

            let error = queue_prepared_plan(
                &request,
                PreparedAgentTaskSubmission::new(test_plan("retired-plan")),
            )
            .expect_err("a retired binding must not be replaced");
            assert!(
                format!("{error:?}").contains(&format!("homeboy agent-task recover {run_id}")),
                "{error:?}"
            );
        });
    }

    /// Runs stored before `RunSubmission` keep what their submission bound.
    #[test]
    fn runs_recorded_before_typed_submission_keep_it() {
        use agent_task_lifecycle::load_plan_for_execution_in_store;
        use rusqlite::{params, Connection};

        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let identity = json!({
                "slug": "owner/repo", "component_id": "repo", "component_registered": true,
            });
            let no_component = json!({"component_id": null, "component_registered": false});
            let plan = |id: &str| {
                let mut plan = test_plan(id);
                match id {
                    "published" | "running" => {
                        plan.metadata["cook_repository_identity"] = identity.clone()
                    }
                    "no-component" => {
                        plan.metadata["cook_repository_identity"] = no_component.clone()
                    }
                    "fanout" => plan.metadata["fanout"] = json!({"id": "portfolio"}),
                    _ => {}
                }
                plan
            };
            let request = |id: &str| {
                prepared_submission_request(Some(id), true, "queue-actor").expect("request")
            };
            let submitted = [
                ("published", RunExecutionState::Succeeded),
                ("running", RunExecutionState::Running),
                ("no-component", RunExecutionState::Running),
                ("queued", RunExecutionState::Queued),
                ("fanout", RunExecutionState::Succeeded),
                ("unreadable", RunExecutionState::Succeeded),
            ];
            let old = "2020-01-01T00:00:00Z".to_string();
            for (id, state) in submitted {
                queue_prepared_plan(&request(id), PreparedAgentTaskSubmission::new(plan(id)))
                    .expect("submission");
                store
                    .rewrite_record_for_test(id, |record| {
                        record.set_state_for_test(state);
                        record.updated_at = Some(old.clone());
                    })
                    .expect("state");
            }
            for (cook, run) in [("published-cook", "published"), ("running-cook", "running")] {
                store.record_cook_attempt(cook, 1, run).expect("cook");
            }
            let mut plain = AgentTaskRunRecord::new_queued("plain", "plain", "plain", old);
            plain.set_state_for_test(RunExecutionState::Succeeded);
            store.write_record(&plain).expect("plain run");

            let db = Connection::open(store.observation_db_path()).expect("database");
            let raw = |id: &str| -> Value {
                let sql = "SELECT metadata_json FROM runs WHERE id = ?1";
                let text: String = db.query_row(sql, [id], |row| row.get(0)).expect("row");
                serde_json::from_str(&text).expect("json")
            };
            let write = |id: &str, document: &Value| {
                let sql = "UPDATE runs SET metadata_json = ?1 WHERE id = ?2";
                db.execute(sql, params![document.to_string(), id])
                    .expect("write");
            };
            let bound = |id: &str| store.read_record(id).expect("record").submission().cloned();
            let before = submitted.map(|(id, _)| (id, bound(id).expect("submission")));

            // Rewrite each run the way builds before the typed field stored it.
            for (id, submission) in &before {
                let mut document = raw(id);
                let run = &mut document["agent_task_run"];
                run.as_object_mut().expect("run").remove("submission");
                let plan = plan(id);
                let metadata = &mut run["metadata"];
                metadata["controller_identity"] = json!(submission.controller_identity);
                for key in ["cook_repository_identity", "fanout"] {
                    if let Some(value) = plan.metadata.get(key) {
                        metadata[key] = value.clone();
                    }
                }
                let mut binding = json!(submission.control_plane);
                binding["schema"] = json!("homeboy/control-plane-submission/v1");
                binding["run_id"] = json!(id);
                binding["plan_id"] = json!(id);
                binding["task_ids"] = json!(plan_task_ids(&plan));
                if *id == "unreadable" {
                    binding["queue_only"] = json!("yes");
                }
                metadata["control_plane_submission"] = binding;
                write(id, &document);
            }
            let running_before = raw("running");
            let plain_before = raw("plain");
            db.pragma_update(None, "user_version", 6)
                .expect("data version");
            // This is the isolated home's default store, which dev builds guard.
            let _allow = homeboy_core::test_support::EnvVarGuard::set(
                "HOMEBOY_ALLOW_DEV_STORE_MIGRATION",
                "1",
            );

            for (id, submission) in &before {
                if *id != "unreadable" {
                    assert_eq!(bound(id).as_ref(), Some(submission), "{id}");
                }
            }
            assert_eq!(raw("plain"), plain_before);
            let keys = |id: &str| {
                let document = raw(id);
                let metadata = &document["agent_task_run"]["metadata"];
                [
                    "controller_identity",
                    "cook_repository_identity",
                    "fanout",
                    "control_plane_submission",
                ]
                .into_iter()
                .filter(|key| metadata.get(key).is_some())
                .collect::<Vec<_>>()
            };
            assert!(keys("published").is_empty());
            assert!(keys("fanout").is_empty());
            // A binding that cannot be read stays put and is refused.
            assert_eq!(keys("unreadable"), ["control_plane_submission"]);
            assert!(bound("unreadable")
                .expect("submission")
                .control_plane
                .is_none());
            let error = load_plan_for_execution_in_store(&store, "unreadable").unwrap_err();
            assert!(error.message.contains("`control_plane_submission`"));
            // An older process may still read the keys of a run in flight.
            assert_eq!(keys("running").len(), 3);
            for id in ["published", "running", "no-component", "fanout"] {
                load_plan_for_execution_in_store(&store, id).expect("run continues");
            }

            let writes = || -> i64 {
                db.pragma_query_value(None, "data_version", |row| row.get(0))
                    .expect("data version")
            };
            let repaired = writes();
            store.open_observation_initialized().expect("second open");
            assert_eq!(writes(), repaired, "a second open must not write");

            // An older process commits a run it read before the repair, then
            // one it read after, without the field it does not know.
            write("running", &running_before);
            assert_eq!(bound("running").as_ref(), Some(&before[1].1));
            let mut published = raw("published");
            published["agent_task_run"]
                .as_object_mut()
                .expect("run")
                .remove("submission");
            write("published", &published);
            assert_eq!(bound("published").as_ref(), Some(&before[0].1));

            // The old keys an older process leaves alone do not undo a newer
            // binding; the ones it changes are its own.
            let mut rebound = before[1].1.control_plane.clone().expect("binding");
            rebound.queue_only = false;
            store
                .advance_control_plane_submission("running", &rebound)
                .expect("rebind");
            let mut running = raw("running");
            running["agent_task_run"]
                .as_object_mut()
                .expect("run")
                .remove("submission");
            write("running", &running);
            let control_plane = || bound("running").and_then(|bound| bound.control_plane);
            assert_eq!(control_plane(), Some(rebound.clone()));
            running["agent_task_run"]["metadata"]["control_plane_submission"]["plan_sha256"] =
                json!("rebound");
            write("running", &running);
            assert_eq!(control_plane().expect("binding").plan_sha256, "rebound");

            let replay = queue_prepared_plan(
                &request("queued"),
                PreparedAgentTaskSubmission::new(plan("queued")),
            )
            .expect("the same request returns the run");
            let accepted = before[3].1.control_plane.as_ref().expect("binding");
            assert_eq!(replay.record.run_id, "queued");
            assert_eq!(replay.acknowledgement.accepted_at, accepted.accepted_at);
            let mut other = plan("queued");
            other.tasks[0].instructions = "different work".into();
            let error =
                queue_prepared_plan(&request("queued"), PreparedAgentTaskSubmission::new(other))
                    .expect_err("a conflicting request is refused");
            assert!(error.message.contains("differing: plan_sha256"));
        });
    }

    #[test]
    fn recovery_of_dead_owner_attempt_rebinds_reprepared_plan() {
        with_isolated_home(|_| {
            let run_id = "submission-dead-owner-recovery";
            let queued_request =
                prepared_submission_request(Some(run_id), true, "queue-actor").expect("queue");
            queue_prepared_plan(
                &queued_request,
                PreparedAgentTaskSubmission::new(test_plan("dead-owner-plan")),
            )
            .expect("queued submission");
            let run_request =
                prepared_submission_request(Some(run_id), false, "runner-actor").expect("run");
            let mut killed = test_plan("dead-owner-plan");
            killed.metadata["prepared_attempt"] = json!("killed");
            stage_prepared_plan(
                &run_request,
                PreparedAgentTaskSubmission::new(killed).with_queued_plan_enrichment(),
            )
            .expect("bind killed attempt");
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            store
                .mutate_record(run_id, |record| {
                    record.set_state_for_test(RunExecutionState::Running);
                    record.set_runner_pid_for_test(u32::MAX);
                    true
                })
                .expect("owner died while running");

            let mut reprepared = test_plan("dead-owner-plan");
            reprepared.metadata["prepared_attempt"] = json!("recovered");
            let calls = Arc::new(AtomicUsize::new(0));
            let outcome = submit_prepared_plan(
                &run_request,
                PreparedAgentTaskSubmission::new(reprepared.clone()),
                Arc::new(CountingExecutor {
                    calls: Arc::clone(&calls),
                }),
            )
            .expect("recovery of a dead-owner attempt is accepted");

            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(outcome.record.state(), RunExecutionState::Succeeded);
            assert_eq!(outcome.acknowledgement.actor, "queue-actor");
            assert_eq!(
                outcome
                    .record
                    .submission()
                    .and_then(|submission| submission.control_plane.as_ref())
                    .map(|binding| binding.plan_sha256.clone()),
                Some(plan_fingerprint(&reprepared).expect("fingerprint"))
            );
        });
    }

    #[test]
    fn stale_queued_enrichment_replays_a_concurrently_completed_run() {
        with_isolated_home(|_| {
            let calls = Arc::new(AtomicUsize::new(0));
            let executor = Arc::new(CountingExecutor {
                calls: Arc::clone(&calls),
            });
            let queued_request = prepared_submission_request(
                Some("submission-concurrent-queue-completion"),
                true,
                "queue-actor",
            )
            .expect("queue request");
            submit_prepared_plan(
                &queued_request,
                PreparedAgentTaskSubmission::new(test_plan("queue-completion-plan")),
                executor.clone(),
            )
            .expect("queued submission");

            let run_request = prepared_submission_request(
                Some("submission-concurrent-queue-completion"),
                false,
                "runner-actor",
            )
            .expect("run request");
            let mut selected = test_plan("queue-completion-plan");
            selected.tasks[0].executor.model = Some("selected-model".to_string());
            submit_prepared_plan(
                &run_request,
                PreparedAgentTaskSubmission::new(selected).with_queued_plan_enrichment(),
                executor.clone(),
            )
            .expect("first queued consumer completes");

            let mut stale = test_plan("queue-completion-plan");
            stale.tasks[0].executor.model = Some("stale-model".to_string());
            let replay = submit_prepared_plan(
                &run_request,
                PreparedAgentTaskSubmission::new(stale).with_queued_plan_enrichment(),
                executor,
            )
            .expect("stale queued consumer replays terminal evidence");

            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                replay.acknowledgement.outcome,
                ControlPlaneActionOutcome::AlreadySatisfied
            );
        });
    }

    #[test]
    fn fingerprint_canonicalizes_nested_object_keys() {
        let left = json!({ "outer": { "z": 1, "a": 2 }, "b": 3 });
        let right = json!({ "b": 3, "outer": { "a": 2, "z": 1 } });
        assert_eq!(canonicalize_json(left), canonicalize_json(right));
    }

    #[test]
    fn concurrent_conflicting_submissions_execute_one_bound_plan() {
        with_isolated_home(|_| {
            let calls = Arc::new(AtomicUsize::new(0));
            let barrier = Arc::new(Barrier::new(2));
            let mut threads = Vec::new();
            for plan_id in ["concurrent-plan-a", "concurrent-plan-b"] {
                let calls = Arc::clone(&calls);
                let barrier = Arc::clone(&barrier);
                threads.push(std::thread::spawn(move || {
                    let request = prepared_submission_request(
                        Some("submission-concurrent-conflict"),
                        false,
                        "actor",
                    )?;
                    barrier.wait();
                    submit_prepared_plan(
                        &request,
                        PreparedAgentTaskSubmission::new(test_plan(plan_id)),
                        Arc::new(CountingExecutor { calls }),
                    )
                }));
            }

            let results = threads
                .into_iter()
                .map(|thread| thread.join().expect("submission thread"))
                .collect::<Vec<_>>();
            assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
            assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let record = agent_task_lifecycle::status("submission-concurrent-conflict")
                .expect("durable record");
            assert!(matches!(
                record.plan_id.as_str(),
                "concurrent-plan-a" | "concurrent-plan-b"
            ));
        });
    }

    fn test_plan(plan_id: &str) -> AgentTaskPlan {
        AgentTaskPlan::new(
            plan_id,
            vec![AgentTaskRequest {
                schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
                task_id: "submission-task".to_string(),
                group_key: None,
                parent_plan_id: None,
                executor: AgentTaskExecutor {
                    backend: "test".to_string(),
                    selector: Some("submission".to_string()),
                    runtime_selection: None,
                    required_capabilities: Vec::new(),
                    secret_env: Vec::new(),
                    model: None,
                    config: Value::Null,
                },
                instructions: "run".to_string(),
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
}
