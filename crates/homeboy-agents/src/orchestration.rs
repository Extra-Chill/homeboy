//! Public Homeboy orchestration service.
//!
//! Owns capabilities and run retrieval. The local CLI and the daemon HTTP
//! adapter call this service; they do not assemble a second control-plane
//! projection. Construct with an explicit lookup — the service does not
//! resolve ambient stores or providers itself.

use base64::Engine;
use chrono::{DateTime, Utc};
use homeboy_control_plane_contract::{
    AttemptCursor, AttemptId, ControlPlaneAction, ControlPlaneActionAcknowledgement,
    ControlPlaneActionAvailability, ControlPlaneActionFence, ControlPlaneActionIntent,
    ControlPlaneActionOutcome, ControlPlaneActionPayload, ControlPlaneActionRequest,
    ControlPlaneActionResource, ControlPlaneAdmissionRetry, ControlPlaneAdmissionRetryDisposition,
    ControlPlaneAttempt, ControlPlaneAttemptListRequest, ControlPlaneAttemptPage,
    ControlPlaneBlocker, ControlPlaneBlockerDaemon, ControlPlaneCancelDisposition,
    ControlPlaneCancelParameters, ControlPlaneCancelResult, ControlPlaneCapabilities,
    ControlPlaneEffectAudit, ControlPlaneEffectExecutionState, ControlPlaneEffectState,
    ControlPlaneEffectStatus, ControlPlaneEffectTerminal, ControlPlaneError,
    ControlPlaneErrorClass, ControlPlaneEventAppendRequest, ControlPlaneEventRetention,
    ControlPlaneEventSource, ControlPlaneEvidenceRef, ControlPlaneExecution,
    ControlPlaneExecutionPage, ControlPlaneLiveness, ControlPlaneLocation, ControlPlaneMission,
    ControlPlaneMissionListRequest, ControlPlaneMissionPage, ControlPlaneOperation,
    ControlPlaneOwner, ControlPlaneProviderSummary, ControlPlaneRecovery, ControlPlaneRef,
    ControlPlaneReference, ControlPlaneReferencePage, ControlPlaneReferenceRegistration,
    ControlPlaneReferenceType, ControlPlaneResource, ControlPlaneRun, ControlPlaneRunListRequest,
    ControlPlaneRunPage, ControlPlaneRunPlacement, ControlPlaneRunPlacementRequested,
    ControlPlaneRunReview, ControlPlaneRunReviewRequest, ControlPlaneRuntime, ControlPlaneState,
    ControlPlaneStateSummary, ControlPlaneSubmissionAcknowledgement, ControlPlaneSubmissionRequest,
    ControlPlaneTask, ControlPlaneTaskListRequest, ControlPlaneTaskPage, EffectId, EventCursor,
    ExecutionId, MissionCursor, MissionId, ProviderSessionId, ReferenceId, RunCursor, RunId,
    TaskCursor, TaskId, CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA,
    CONTROL_PLANE_ACTION_FENCE_SCHEMA, CONTROL_PLANE_ACTION_INTENT_SCHEMA,
    CONTROL_PLANE_ATTEMPT_PAGE_SCHEMA, CONTROL_PLANE_ATTEMPT_SCHEMA,
    CONTROL_PLANE_CANCEL_RESULT_SCHEMA, CONTROL_PLANE_EFFECT_AUDIT_SCHEMA,
    CONTROL_PLANE_EFFECT_STATUS_SCHEMA, CONTROL_PLANE_EFFECT_TERMINAL_SCHEMA,
    CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA, CONTROL_PLANE_EVENT_RETENTION_SCHEMA,
    CONTROL_PLANE_EXECUTION_PAGE_SCHEMA, CONTROL_PLANE_EXECUTION_SCHEMA,
    CONTROL_PLANE_MISSION_PAGE_SCHEMA, CONTROL_PLANE_MISSION_SCHEMA,
    CONTROL_PLANE_PLACEMENT_UPDATE_RESULT_SCHEMA, CONTROL_PLANE_REFERENCE_PAGE_SCHEMA,
    CONTROL_PLANE_REFERENCE_SCHEMA, CONTROL_PLANE_RESUME_RESULT_SCHEMA,
    CONTROL_PLANE_RETRY_RESULT_SCHEMA, CONTROL_PLANE_RUN_PAGE_SCHEMA,
    CONTROL_PLANE_TASK_PAGE_SCHEMA, CONTROL_PLANE_TASK_SCHEMA,
};
use homeboy_control_plane_contract::{
    ControlPlanePlacementUpdateParameters, ControlPlaneRetryParameters,
};
use homeboy_core::control_plane::{register_control_plane_provider, ControlPlaneProvider};
use homeboy_core::cook_status::GateVerdict;
use homeboy_lifecycle_contract::RunExecutionState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, Instant};

use crate::agent_task_gate::AgentTaskGateStatus;
use crate::agent_task_lifecycle::{
    canonical_control_plane_identities, cook_cancellation_fence,
    lifecycle_action_eligibility_fenced, now_timestamp, AgentTaskLifecycleStore,
    AgentTaskRunRecord, CanonicalControlPlaneIdentities, ControllerCancellationPhase,
};
use crate::agent_task_promotion::AgentTaskPromotionStatus;
use crate::agent_task_schedule::AgentTaskPlan;
use crate::agent_task_service::{CookDelivery, CookDeliveryBlocker};

const ID_BOUND: usize = 128;
const STATE_BOUND: usize = 64;
const MESSAGE_BOUND: usize = 256;
/// A gate failure excerpt is bounded at its source; this is the projection's
/// own ceiling for the `blocker.output` field (#16218).
const GATE_OUTPUT_BOUND: usize = 6 * 1024;
const GATE_BOUND: usize = 12;
pub(crate) const REF_BOUND: usize = 32;
const STATUS_ARTIFACT_REF_BOUND: usize = 12;
const REGISTERED_REFERENCE_BOUND: usize = 100;
const URI_BOUND: usize = 512;
const EVENT_PAGE_BOUND: usize = 100;
const REVIEW_EVIDENCE_BOUND: usize = 1024 * 1024;
const REVIEW_EVIDENCE_FIELD_BOUND: usize = 256 * 1024;
const ACTION_LEASE: std::time::Duration = std::time::Duration::from_secs(30);
const CANCEL_TERMINAL_WAIT: Duration = Duration::from_secs(15);
const CANCEL_TERMINAL_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RUN_CURSOR_SCHEMA: &str = "homeboy/control-plane-run-cursor/v1";
const MISSION_CURSOR_SCHEMA: &str = "homeboy/control-plane-mission-cursor/v1";
const TASK_CURSOR_SCHEMA: &str = "homeboy/control-plane-task-cursor/v1";
const ATTEMPT_CURSOR_SCHEMA: &str = "homeboy/control-plane-attempt-cursor/v1";
const EVENT_CURSOR_SCHEMA: &str = "homeboy/control-plane-event-cursor/v2";
const EVENT_CURSOR_SCHEMA_V1: &str = "homeboy/control-plane-event-cursor/v1";
pub(crate) const EVENT_STREAM_DURABLE_PROGRESS: &str = "homeboy/durable-progress/v1";
const INTERNAL_ACTION_EVENT_KEY_PREFIX: &str = "homeboy-internal-action:";
const INTERNAL_PROGRESS_EVENT_KEY_PREFIX: &str = "homeboy-internal-progress:";
const RUN_CURSOR_BOUND: usize = 1024;

/// One bounded non-reconciling read of the durable record and optional plan.
#[derive(Debug, Clone)]
pub struct RunSnapshot {
    pub record: AgentTaskRunRecord,
    pub plan: Option<AgentTaskPlan>,
    /// The aggregate paired atomically with this record, never a JSON cache.
    pub aggregate: Option<crate::agent_task_schedule::AgentTaskAggregate>,
    /// The Cook mission fence read from the Cook index, never the record.
    pub cancellation_fence: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct RunPagePosition {
    pub started_at: String,
    pub run_id: String,
}

pub struct RunSnapshotPage {
    pub snapshots: Vec<RunSnapshot>,
    pub next_position: Option<RunPagePosition>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunCursorPayload {
    schema: String,
    started_at: String,
    run_id: String,
    mission_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MissionCursorPayload {
    schema: String,
    created_at: String,
    mission_id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskCursorPayload {
    schema: String,
    run_id: String,
    task_id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptCursorPayload {
    schema: String,
    run_id: String,
    task_id: String,
    attempt_number: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EventCursorPayload {
    schema: String,
    run_id: String,
    sequence: u64,
    stream: String,
}

/// Lookup used by [`OrchestrationService`]. Callers inject stores or test
/// doubles; the service never opens an environment-rooted store itself.
pub trait RunLookup {
    fn get(&self, id: &RunId) -> Result<Option<RunSnapshot>, ControlPlaneError>;
}

pub trait RunListLookup {
    fn list(
        &self,
        mission: Option<&MissionId>,
        after: Option<&RunPagePosition>,
        limit: usize,
    ) -> Result<RunSnapshotPage, ControlPlaneError>;
}

pub trait MissionLookup {
    fn get_mission(
        &self,
        id: &MissionId,
    ) -> Result<Option<homeboy_core::observation::MissionRecord>, ControlPlaneError>;
    fn list_missions(
        &self,
        after: Option<&homeboy_core::observation::MissionCursor>,
        limit: usize,
    ) -> Result<homeboy_core::observation::MissionPage, ControlPlaneError>;
}

pub trait EventLookup {
    fn events(
        &self,
        id: &RunId,
        cursor: Option<&homeboy_control_plane_contract::EventCursor>,
    ) -> Result<Option<homeboy_control_plane_contract::ControlPlaneEventPage>, ControlPlaneError>;
    fn event_retention(
        &self,
        id: &RunId,
    ) -> Result<Option<ControlPlaneEventRetention>, ControlPlaneError>;
}

/// Durable lifecycle-store lookup. Bounded, non-reconciling, non-writing.
pub struct LifecycleStoreLookup {
    store: AgentTaskLifecycleStore,
}

impl LifecycleStoreLookup {
    pub fn new(store: AgentTaskLifecycleStore) -> Self {
        Self { store }
    }

    /// Construct an observation for this exact row, without resolving Cook aliases.
    fn snapshot(&self, record: AgentTaskRunRecord) -> Result<RunSnapshot, ControlPlaneError> {
        let (record, aggregate) = self
            .store
            .read_record_with_aggregate_bounded(&record.run_id)
            .map_err(map_lifecycle_error)?;
        self.snapshot_from_pair(record, aggregate)
    }

    fn snapshot_from_pair(
        &self,
        record: AgentTaskRunRecord,
        aggregate: Option<crate::agent_task_schedule::AgentTaskAggregate>,
    ) -> Result<RunSnapshot, ControlPlaneError> {
        let plan = self.plan(&record.run_id)?;
        Ok(RunSnapshot {
            cancellation_fence: cook_cancellation_fence(&self.store, &record),
            record,
            plan,
            aggregate,
        })
    }

    fn exact(&self, run_id: &str) -> Result<RunSnapshot, ControlPlaneError> {
        self.snapshot(
            self.store
                .read_record_bounded(run_id)
                .map_err(map_lifecycle_error)?,
        )
    }

    fn plan(&self, run_id: &str) -> Result<Option<AgentTaskPlan>, ControlPlaneError> {
        match self.store.read_controller_plan(run_id) {
            Ok(plan) => Ok(Some(plan)),
            Err(error)
                if error.code == homeboy_core::ErrorCode::ValidationInvalidArgument
                    && error
                        .message
                        .contains("unsupported agent-task execution budget version") =>
            {
                Err(ControlPlaneError::invalid_argument(
                    error.attributed_message(),
                ))
            }
            Err(_) => Ok(None),
        }
    }
}

impl RunLookup for LifecycleStoreLookup {
    fn get(&self, id: &RunId) -> Result<Option<RunSnapshot>, ControlPlaneError> {
        let record = match crate::agent_task_lifecycle::resolve_cook_reader_run_id_in_store(
            &self.store,
            id.as_str(),
        )
        .and_then(|subject| self.store.read_record_bounded(&subject))
        {
            Ok(record) => record,
            Err(error) if is_run_not_found(&error) => return Ok(None),
            Err(error) => return Err(ControlPlaneError::unavailable(error.attributed_message())),
        };
        self.snapshot(record).map(Some)
    }
}

impl RunListLookup for LifecycleStoreLookup {
    fn list(
        &self,
        mission: Option<&MissionId>,
        after: Option<&RunPagePosition>,
        limit: usize,
    ) -> Result<RunSnapshotPage, ControlPlaneError> {
        let after = after.map(|position| homeboy_core::observation::RunCursor {
            started_at: position.started_at.clone(),
            id: position.run_id.clone(),
        });
        let (records, _truncated, next_cursor) = if let Some(mission) = mission {
            self.store
                .read_mission_record_page(mission.as_str(), after, limit)
        } else {
            self.store.read_record_page(after, limit)
        }
        .map_err(map_lifecycle_error)?;
        let snapshots = records
            .into_iter()
            .map(|record| self.snapshot(record))
            .collect::<Result<Vec<_>, ControlPlaneError>>()?;
        Ok(RunSnapshotPage {
            snapshots,
            next_position: next_cursor.map(|cursor| RunPagePosition {
                started_at: cursor.started_at,
                run_id: cursor.id,
            }),
        })
    }
}

impl MissionLookup for LifecycleStoreLookup {
    fn get_mission(
        &self,
        id: &MissionId,
    ) -> Result<Option<homeboy_core::observation::MissionRecord>, ControlPlaneError> {
        self.store
            .read_mission(id.as_str())
            .map_err(map_lifecycle_error)
    }

    fn list_missions(
        &self,
        after: Option<&homeboy_core::observation::MissionCursor>,
        limit: usize,
    ) -> Result<homeboy_core::observation::MissionPage, ControlPlaneError> {
        self.store
            .read_mission_page(after, limit)
            .map_err(map_lifecycle_error)
    }
}

impl EventLookup for LifecycleStoreLookup {
    fn events(
        &self,
        id: &RunId,
        cursor: Option<&homeboy_control_plane_contract::EventCursor>,
    ) -> Result<Option<homeboy_control_plane_contract::ControlPlaneEventPage>, ControlPlaneError>
    {
        match crate::agent_task_lifecycle::control_plane_events_in_store(
            &self.store,
            id.as_str(),
            cursor,
        ) {
            Ok(page) => Ok(Some(page)),
            Err(error) if error.class == ControlPlaneErrorClass::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn event_retention(
        &self,
        id: &RunId,
    ) -> Result<Option<ControlPlaneEventRetention>, ControlPlaneError> {
        match crate::agent_task_lifecycle::control_plane_event_retention_in_store(
            &self.store,
            id.as_str(),
        ) {
            Ok(retention) => Ok(Some(retention)),
            Err(error) if error.class == ControlPlaneErrorClass::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Public typed orchestration facade.
pub struct OrchestrationService<L> {
    lookup: L,
    action_lease: std::time::Duration,
    cancel_wait: Duration,
}

impl<L: RunLookup> OrchestrationService<L> {
    pub fn new(lookup: L) -> Self {
        Self {
            lookup,
            action_lease: ACTION_LEASE,
            cancel_wait: CANCEL_TERMINAL_WAIT,
        }
    }

    /// Operations available to a read-only injected lookup.
    pub fn read_capabilities() -> ControlPlaneCapabilities
    where
        L: RunListLookup + MissionLookup,
    {
        ControlPlaneCapabilities::new(
            vec![
                ControlPlaneResource::Mission,
                ControlPlaneResource::Run,
                ControlPlaneResource::Task,
                ControlPlaneResource::Attempt,
                ControlPlaneResource::Execution,
                ControlPlaneResource::Artifact,
                ControlPlaneResource::Evidence,
                ControlPlaneResource::ExternalReference,
                ControlPlaneResource::Event,
            ],
            vec![
                ControlPlaneOperation::GetCapabilities,
                ControlPlaneOperation::ListMissions,
                ControlPlaneOperation::GetMission,
                ControlPlaneOperation::SubmitRun,
                ControlPlaneOperation::ListRuns,
                ControlPlaneOperation::GetRun,
                ControlPlaneOperation::ListRunTasks,
                ControlPlaneOperation::GetRunTask,
                ControlPlaneOperation::ListTaskAttempts,
                ControlPlaneOperation::GetTaskAttempt,
                ControlPlaneOperation::ListAttemptExecutions,
                ControlPlaneOperation::GetAttemptExecution,
                ControlPlaneOperation::ListRunArtifacts,
                ControlPlaneOperation::GetRunArtifact,
                ControlPlaneOperation::RegisterRunArtifact,
                ControlPlaneOperation::ListRunEvidence,
                ControlPlaneOperation::GetRunEvidence,
                ControlPlaneOperation::RegisterRunEvidence,
                ControlPlaneOperation::ListRunExternalReferences,
                ControlPlaneOperation::GetRunExternalReference,
                ControlPlaneOperation::RegisterRunExternalReference,
                ControlPlaneOperation::GetRunEvents,
                ControlPlaneOperation::GetRunEventRetention,
                ControlPlaneOperation::AppendRunEvent,
            ],
        )
    }

    /// Pure, bounded, non-reconciling run read.
    pub fn run(&self, requested_id: &RunId) -> Result<ControlPlaneRun, ControlPlaneError> {
        self.run_projection(requested_id, false).map(|(run, _)| run)
    }

    /// The single-run read and the Cook recovery plan it built; `summary`
    /// projects the run-list row shape, which plans nothing.
    fn run_projection(
        &self,
        requested_id: &RunId,
        summary: bool,
    ) -> Result<(ControlPlaneRun, ProjectedCookRecoveryPlan), ControlPlaneError> {
        let snapshot = self.lookup.get(requested_id)?.ok_or_else(|| {
            ControlPlaneError::not_found(format!("agent-task run not found: {requested_id}"))
        })?;
        project_snapshot_with_recovery_plan(&snapshot, summary)
    }

    pub fn task(&self, run: &RunId, task: &TaskId) -> Result<ControlPlaneTask, ControlPlaneError> {
        let snapshot = self
            .lookup
            .get(run)?
            .ok_or_else(|| ControlPlaneError::not_found(format!("run not found: {run}")))?;
        let mut matches = snapshot
            .record
            .tasks
            .iter()
            .filter(|candidate| candidate.task_id == task.as_str());
        let matched = matches.next().ok_or_else(|| {
            ControlPlaneError::not_found(format!("task not found in run {run}: {task}"))
        })?;
        if matches.next().is_some() {
            return Err(ControlPlaneError::invalid_argument(format!(
                "run {run} contains duplicate task identity {task}"
            )));
        }
        project_task(&snapshot.record, matched)
    }

    pub fn tasks(
        &self,
        run: &RunId,
        request: &ControlPlaneTaskListRequest,
    ) -> Result<ControlPlaneTaskPage, ControlPlaneError> {
        request.validate()?;
        let after = request
            .cursor
            .as_ref()
            .map(|cursor| decode_task_cursor(cursor, run))
            .transpose()?;
        let snapshot = self
            .lookup
            .get(run)?
            .ok_or_else(|| ControlPlaneError::not_found(format!("run not found: {run}")))?;
        let mut tasks = snapshot.record.tasks.iter().collect::<Vec<_>>();
        tasks.sort_by(|left, right| left.task_id.cmp(&right.task_id));
        if tasks
            .windows(2)
            .any(|pair| pair[0].task_id == pair[1].task_id)
        {
            return Err(ControlPlaneError::invalid_argument(format!(
                "run {run} contains duplicate task identities"
            )));
        }
        if let Some(after) = after.as_ref() {
            tasks.retain(|task| task.task_id > *after);
        }
        let has_more = tasks.len() > request.limit as usize;
        tasks.truncate(request.limit as usize);
        let projected = tasks
            .into_iter()
            .map(|task| project_task(&snapshot.record, task))
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = has_more
            .then(|| {
                projected
                    .last()
                    .expect("nonempty truncated task page")
                    .task
                    .clone()
            })
            .map(|task| encode_task_cursor(run, &task))
            .transpose()?;
        Ok(ControlPlaneTaskPage {
            schema: CONTROL_PLANE_TASK_PAGE_SCHEMA.to_string(),
            run: run.clone(),
            tasks: projected,
            next_cursor,
            has_more,
        })
    }

    pub fn attempt(
        &self,
        run: &RunId,
        task: &TaskId,
        attempt_number: u32,
    ) -> Result<ControlPlaneAttempt, ControlPlaneError> {
        let snapshot = self
            .lookup
            .get(run)?
            .ok_or_else(|| ControlPlaneError::not_found(format!("run not found: {run}")))?;
        provider_attempts(&snapshot.record, task)?
            .into_iter()
            .find(|attempt| attempt.attempt_number == attempt_number)
            .ok_or_else(|| {
                ControlPlaneError::not_found(format!(
                    "attempt not found for run {run}, task {task}: {attempt_number}"
                ))
            })
    }

    pub fn attempts(
        &self,
        run: &RunId,
        task: &TaskId,
        request: &ControlPlaneAttemptListRequest,
    ) -> Result<ControlPlaneAttemptPage, ControlPlaneError> {
        request.validate()?;
        let after = request
            .cursor
            .as_ref()
            .map(|cursor| decode_attempt_cursor(cursor, run, task))
            .transpose()?;
        let snapshot = self
            .lookup
            .get(run)?
            .ok_or_else(|| ControlPlaneError::not_found(format!("run not found: {run}")))?;
        let mut attempts = provider_attempts(&snapshot.record, task)?;
        if let Some(after) = after {
            attempts.retain(|attempt| attempt.attempt_number > after);
        }
        let has_more = attempts.len() > request.limit as usize;
        attempts.truncate(request.limit as usize);
        let next_cursor = has_more
            .then(|| {
                attempts
                    .last()
                    .expect("nonempty truncated attempt page")
                    .attempt_number
            })
            .map(|number| encode_attempt_cursor(run, task, number))
            .transpose()?;
        Ok(ControlPlaneAttemptPage {
            schema: CONTROL_PLANE_ATTEMPT_PAGE_SCHEMA.to_string(),
            run: run.clone(),
            task: task.clone(),
            attempts,
            next_cursor,
            has_more,
        })
    }

    pub fn execution(
        &self,
        run: &RunId,
        task: &TaskId,
        attempt_number: u32,
        requested: &ExecutionId,
    ) -> Result<ControlPlaneExecution, ControlPlaneError> {
        self.executions(run, task, attempt_number)?
            .executions
            .into_iter()
            .find(|execution| execution.execution == *requested)
            .ok_or_else(|| {
                ControlPlaneError::not_found(format!(
                    "execution not found for run {run}, task {task}, attempt {attempt_number}: {requested}"
                ))
            })
    }

    pub fn executions(
        &self,
        run: &RunId,
        task: &TaskId,
        attempt_number: u32,
    ) -> Result<ControlPlaneExecutionPage, ControlPlaneError> {
        let attempt = self.attempt(run, task, attempt_number)?;
        let executions = attempt
            .execution
            .clone()
            .map(|execution| {
                vec![ControlPlaneExecution {
                    schema: CONTROL_PLANE_EXECUTION_SCHEMA.to_string(),
                    run: run.clone(),
                    task: task.clone(),
                    attempt: attempt.attempt.clone(),
                    execution,
                    state: attempt.state,
                    started_at: attempt.started_at.clone(),
                    finished_at: attempt.finished_at.clone(),
                }]
            })
            .unwrap_or_default();
        Ok(ControlPlaneExecutionPage {
            schema: CONTROL_PLANE_EXECUTION_PAGE_SCHEMA.to_string(),
            run: run.clone(),
            task: task.clone(),
            attempt: attempt.attempt,
            executions,
        })
    }

    pub fn reference(
        &self,
        run: &RunId,
        reference_type: ControlPlaneReferenceType,
        requested: &ReferenceId,
    ) -> Result<ControlPlaneReference, ControlPlaneError> {
        self.references(run, reference_type)?
            .references
            .into_iter()
            .find(|reference| reference.reference == *requested)
            .ok_or_else(|| {
                ControlPlaneError::not_found(format!(
                    "{} reference not found in run {run}: {requested}",
                    reference_type_name(reference_type)
                ))
            })
    }

    pub fn references(
        &self,
        run: &RunId,
        reference_type: ControlPlaneReferenceType,
    ) -> Result<ControlPlaneReferencePage, ControlPlaneError> {
        let snapshot = self
            .lookup
            .get(run)?
            .ok_or_else(|| ControlPlaneError::not_found(format!("run not found: {run}")))?;
        Ok(ControlPlaneReferencePage {
            schema: CONTROL_PLANE_REFERENCE_PAGE_SCHEMA.to_string(),
            run: run.clone(),
            reference_type,
            references: references_for_record(&snapshot.record, reference_type)?,
        })
    }
}

fn parse_run_id(run_id: &str) -> homeboy_core::Result<RunId> {
    RunId::new(run_id).map_err(|error| {
        homeboy_core::Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(run_id.to_string()),
            None,
        )
    })
}

/// Keep the run service boundary's validation context while sharing its policy.
fn run_boundary_error_to_homeboy(
    error: ControlPlaneError,
    field: &'static str,
    subject: Option<&str>,
) -> homeboy_core::Error {
    match error.class {
        ControlPlaneErrorClass::NotFound
        | ControlPlaneErrorClass::InvalidArgument
        | ControlPlaneErrorClass::CursorExpired => {
            homeboy_core::Error::validation_invalid_argument(
                field,
                error.message,
                subject.map(str::to_string),
                None,
            )
        }
        ControlPlaneErrorClass::Unavailable | ControlPlaneErrorClass::Unknown => {
            homeboy_core::Error::internal_unexpected(error.message)
        }
    }
}

impl OrchestrationService<LifecycleStoreLookup> {
    pub fn register_reference(
        &self,
        run: &RunId,
        reference_type: ControlPlaneReferenceType,
        request: &ControlPlaneReferenceRegistration,
    ) -> Result<ControlPlaneReference, ControlPlaneError> {
        request.validate()?;
        register_reference_in_store(&self.lookup.store, run, reference_type, request)
    }
}

fn reference_type_name(reference_type: ControlPlaneReferenceType) -> &'static str {
    match reference_type {
        ControlPlaneReferenceType::Artifact => "artifact",
        ControlPlaneReferenceType::Evidence => "evidence",
        ControlPlaneReferenceType::ExternalReference => "external_reference",
    }
}

fn references_for_record(
    record: &AgentTaskRunRecord,
    reference_type: ControlPlaneReferenceType,
) -> Result<Vec<ControlPlaneReference>, ControlPlaneError> {
    let run = RunId::new(&record.run_id)
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?;
    let automatic = match reference_type {
        ControlPlaneReferenceType::Artifact => artifact_refs(record),
        ControlPlaneReferenceType::Evidence => evidence_refs(record),
        ControlPlaneReferenceType::ExternalReference => Vec::new(),
    };
    let mut references = automatic
        .into_iter()
        .map(|reference| {
            Ok(ControlPlaneReference {
                schema: CONTROL_PLANE_REFERENCE_SCHEMA.to_string(),
                run: run.clone(),
                reference_type,
                reference: ReferenceId::new(reference.id)
                    .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
                kind: reference.kind,
                uri: reference.uri,
                registered_at: None,
                actor: None,
            })
        })
        .collect::<Result<Vec<_>, ControlPlaneError>>()?;
    let registered = match record.metadata.get("control_plane_references") {
        None => &[][..],
        Some(Value::Array(references)) => references.as_slice(),
        Some(_) => {
            return Err(ControlPlaneError::invalid_argument(
                "durable control-plane reference registry is not an array",
            ))
        }
    };
    if registered.len() > REGISTERED_REFERENCE_BOUND * 3 {
        return Err(ControlPlaneError::invalid_argument(
            "durable control-plane reference registry exceeds its bound",
        ));
    }
    let mut registered_counts = [0usize; 3];
    for value in registered {
        let stored_type = stored_reference_type(value)?;
        let count = &mut registered_counts[reference_type_index(stored_type)];
        *count += 1;
        if *count > REGISTERED_REFERENCE_BOUND {
            return Err(ControlPlaneError::invalid_argument(format!(
                "durable control-plane {} reference registry exceeds its bound",
                reference_type_name(stored_type)
            )));
        }
        let reference = project_registered_reference(&run, stored_type, value)?;
        if stored_type == reference_type {
            references.push(reference);
        }
    }
    references.sort_by(|left, right| left.reference.cmp(&right.reference));
    let mut unique: Vec<ControlPlaneReference> = Vec::with_capacity(references.len());
    for reference in references {
        if let Some(previous) = unique.last() {
            if previous.reference == reference.reference {
                if previous.registered_at.is_none()
                    && reference.registered_at.is_none()
                    && previous.kind == reference.kind
                    && previous.uri == reference.uri
                {
                    continue;
                }
                return Err(ControlPlaneError::invalid_argument(format!(
                    "run {run} contains duplicate {} reference identities",
                    reference_type_name(reference_type)
                )));
            }
        }
        unique.push(reference);
    }
    Ok(unique)
}

fn reference_type_index(reference_type: ControlPlaneReferenceType) -> usize {
    match reference_type {
        ControlPlaneReferenceType::Artifact => 0,
        ControlPlaneReferenceType::Evidence => 1,
        ControlPlaneReferenceType::ExternalReference => 2,
    }
}

fn stored_reference_type(value: &Value) -> Result<ControlPlaneReferenceType, ControlPlaneError> {
    match value["reference_type"].as_str() {
        Some("artifact") => Ok(ControlPlaneReferenceType::Artifact),
        Some("evidence") => Ok(ControlPlaneReferenceType::Evidence),
        Some("external_reference") => Ok(ControlPlaneReferenceType::ExternalReference),
        _ => Err(ControlPlaneError::invalid_argument(
            "registered reference type is missing or unsupported",
        )),
    }
}

fn project_registered_reference(
    run: &RunId,
    reference_type: ControlPlaneReferenceType,
    value: &Value,
) -> Result<ControlPlaneReference, ControlPlaneError> {
    let string = |name: &str, limit: usize| {
        value[name]
            .as_str()
            .filter(|value| !value.trim().is_empty() && value.len() <= limit)
            .map(str::to_string)
            .ok_or_else(|| {
                ControlPlaneError::invalid_argument(format!(
                    "registered reference {name} is missing"
                ))
            })
    };
    let registered_at = string("registered_at", 128)?;
    if DateTime::parse_from_rfc3339(&registered_at).is_err() {
        return Err(ControlPlaneError::invalid_argument(
            "registered reference timestamp is invalid",
        ));
    }
    let idempotency_digest = string("idempotency_digest", 64)?;
    if idempotency_digest.len() != 64
        || !idempotency_digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ControlPlaneError::invalid_argument(
            "registered reference idempotency digest is invalid",
        ));
    }
    Ok(ControlPlaneReference {
        schema: CONTROL_PLANE_REFERENCE_SCHEMA.to_string(),
        run: run.clone(),
        reference_type,
        reference: public_reference_id(&string("reference", 256)?)?,
        kind: redacted_bounded(&string("kind", 128)?, 128),
        uri: redacted_reference_uri(&string("uri", 2048)?, 2048),
        registered_at: Some(registered_at),
        actor: Some(redacted_bounded(&string("actor", 256)?, 256)),
    })
}

fn public_reference_id(value: &str) -> Result<ReferenceId, ControlPlaneError> {
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
        || homeboy_core::redaction::redact_string(value) != value
    {
        return Err(ControlPlaneError::invalid_argument(
            "reference identity is not safe for public display",
        ));
    }
    ReferenceId::new(value).map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))
}

fn register_reference_in_store(
    store: &AgentTaskLifecycleStore,
    run: &RunId,
    reference_type: ControlPlaneReferenceType,
    request: &ControlPlaneReferenceRegistration,
) -> Result<ControlPlaneReference, ControlPlaneError> {
    public_reference_id(request.reference.as_str())?;
    let type_name = reference_type_name(reference_type);
    let kind = redacted_bounded(&request.kind, 128);
    let uri = redacted_reference_uri(&request.uri, 2048);
    let actor = redacted_bounded(&request.actor, 256);
    let idempotency_digest =
        homeboy_engine_primitives::content_hash::sha256_hex(request.idempotency_key.as_bytes());
    let registered_at = now_timestamp();
    let mut conflict = None;
    let updated = store
        .mutate_record(run.as_str(), |record| {
            let automatic_id_exists = match reference_type {
                ControlPlaneReferenceType::Artifact => artifact_refs(record),
                ControlPlaneReferenceType::Evidence => evidence_refs(record),
                ControlPlaneReferenceType::ExternalReference => Vec::new(),
            }
            .iter()
            .any(|reference| reference.id == request.reference.as_str());
            if automatic_id_exists {
                conflict = Some(ControlPlaneError::invalid_argument(format!(
                    "{} reference identity is already owned by an automatic run reference",
                    type_name
                )));
                return false;
            }
            let stored = record
                .ensure_metadata_object()
                .entry("control_plane_references".to_string())
                .or_insert_with(|| serde_json::json!([]));
            let Some(references) = stored.as_array_mut() else {
                conflict = Some(ControlPlaneError::invalid_argument(
                    "durable control-plane reference registry is not an array",
                ));
                return false;
            };
            if references.len() > REGISTERED_REFERENCE_BOUND * 3 {
                conflict = Some(ControlPlaneError::invalid_argument(
                    "durable control-plane reference registry exceeds its bound",
                ));
                return false;
            }
            let mut registered_counts = [0usize; 3];
            for existing in references.iter() {
                let validation = stored_reference_type(existing).and_then(|stored_type| {
                    let count = &mut registered_counts[reference_type_index(stored_type)];
                    *count += 1;
                    if *count > REGISTERED_REFERENCE_BOUND {
                        return Err(ControlPlaneError::invalid_argument(format!(
                            "durable control-plane {} reference registry exceeds its bound",
                            reference_type_name(stored_type)
                        )));
                    }
                    project_registered_reference(run, stored_type, existing).map(|_| ())
                });
                if let Err(error) = validation {
                    conflict = Some(error);
                    return false;
                }
            }
            if let Some(existing) = references.iter().find(|existing| {
                existing["idempotency_digest"].as_str() == Some(idempotency_digest.as_str())
            }) {
                let matches = existing["reference_type"].as_str() == Some(type_name)
                    && existing["reference"].as_str() == Some(request.reference.as_str())
                    && existing["kind"].as_str() == Some(kind.as_str())
                    && existing["uri"].as_str() == Some(uri.as_str())
                    && existing["actor"].as_str() == Some(actor.as_str());
                if !matches {
                    conflict = Some(ControlPlaneError::invalid_argument(
                        "reference idempotency key was already used for different inputs",
                    ));
                }
                return false;
            }
            if references.iter().any(|existing| {
                existing["reference_type"].as_str() == Some(type_name)
                    && existing["reference"].as_str() == Some(request.reference.as_str())
            }) {
                conflict = Some(ControlPlaneError::invalid_argument(format!(
                    "{type_name} reference identity is already registered with another idempotency key"
                )));
                return false;
            }
            if references
                .iter()
                .filter(|existing| {
                    existing["reference_type"].as_str() == Some(type_name)
                })
                .count()
                >= REGISTERED_REFERENCE_BOUND
            {
                conflict = Some(ControlPlaneError::invalid_argument(format!(
                    "run has reached the {REGISTERED_REFERENCE_BOUND} registered {type_name} reference limit"
                )));
                return false;
            }
            references.push(serde_json::json!({
                "reference_type": type_name,
                "reference": request.reference,
                "kind": kind,
                "uri": uri,
                "registered_at": registered_at,
                "actor": actor,
                "idempotency_digest": idempotency_digest,
            }));
            true
        })
        .map_err(map_lifecycle_error)?;
    if let Some(error) = conflict {
        return Err(error);
    }
    let record = match updated {
        Some(record) => record,
        None => store
            .read_record(run.as_str())
            .map_err(map_lifecycle_error)?,
    };
    references_for_record(&record, reference_type)?
        .into_iter()
        .find(|reference| reference.reference == request.reference)
        .ok_or_else(|| ControlPlaneError::unavailable("registered reference was not persisted"))
}

fn provider_attempts(
    record: &AgentTaskRunRecord,
    task: &TaskId,
) -> Result<Vec<ControlPlaneAttempt>, ControlPlaneError> {
    let run = RunId::new(&record.run_id)
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?;
    let task_count = record
        .tasks
        .iter()
        .filter(|candidate| candidate.task_id == task.as_str())
        .count();
    if task_count == 0 {
        return Err(ControlPlaneError::not_found(format!(
            "task not found in run {run}: {task}"
        )));
    }
    if task_count > 1 {
        return Err(ControlPlaneError::invalid_argument(format!(
            "run {run} contains duplicate task identity {task}"
        )));
    }
    let executions = record
        .metadata
        .get("provider_executions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut attempts = executions
        .iter()
        .filter(|execution| execution["task_id"].as_str() == Some(task.as_str()))
        .map(|execution| project_provider_attempt(&run, task, execution))
        .collect::<Result<Vec<_>, _>>()?;
    attempts.sort_by_key(|attempt| attempt.attempt_number);
    if attempts
        .windows(2)
        .any(|pair| pair[0].attempt_number == pair[1].attempt_number)
    {
        return Err(ControlPlaneError::invalid_argument(format!(
            "run {run}, task {task} contains duplicate provider attempt numbers"
        )));
    }
    Ok(attempts)
}

fn project_provider_attempt(
    run: &RunId,
    task: &TaskId,
    execution: &Value,
) -> Result<ControlPlaneAttempt, ControlPlaneError> {
    let number = execution["attempt"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| ControlPlaneError::invalid_argument("provider attempt number is invalid"))?;
    let expected_id = format!("{run}:{task}:{number}");
    let id = execution["owner_identity"].as_str().ok_or_else(|| {
        ControlPlaneError::invalid_argument("provider attempt owner identity is missing")
    })?;
    if id != expected_id {
        return Err(ControlPlaneError::invalid_argument(
            "provider attempt owner identity does not match its run, task, and number",
        ));
    }
    let execution_id = execution
        .get("execution_identity")
        .and_then(Value::as_str)
        .map(|execution_id| {
            if execution_id != format!("{id}:execution") {
                return Err(ControlPlaneError::invalid_argument(
                    "provider execution identity does not match its attempt",
                ));
            }
            ExecutionId::new(execution_id)
                .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))
        })
        .transpose()?;
    let state = execution["state"]
        .as_str()
        .and_then(provider_attempt_state)
        .ok_or_else(|| ControlPlaneError::invalid_argument("provider attempt state is invalid"))?;
    let started_at = execution["started_at"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ControlPlaneError::invalid_argument("provider attempt start is missing"))?;
    let finished_at = execution["finished_at"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    if state.is_terminal() != finished_at.is_some() {
        return Err(ControlPlaneError::invalid_argument(
            "provider attempt terminal state and finish timestamp disagree",
        ));
    }
    Ok(ControlPlaneAttempt {
        schema: CONTROL_PLANE_ATTEMPT_SCHEMA.to_string(),
        run: run.clone(),
        task: task.clone(),
        attempt: AttemptId::new(id)
            .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
        attempt_number: number,
        state,
        started_at: started_at.to_string(),
        finished_at,
        execution: execution_id,
    })
}

fn provider_attempt_state(state: &str) -> Option<ControlPlaneState> {
    match state {
        "running" => Some(ControlPlaneState::Running),
        "succeeded" => Some(ControlPlaneState::Succeeded),
        "candidate_recoverable" => Some(ControlPlaneState::CandidateRecoverable),
        "failed" => Some(ControlPlaneState::Failed),
        "cancelled" => Some(ControlPlaneState::Cancelled),
        "timed_out" => Some(ControlPlaneState::TimedOut),
        _ => None,
    }
}

fn encode_attempt_cursor(
    run: &RunId,
    task: &TaskId,
    attempt_number: u32,
) -> Result<AttemptCursor, ControlPlaneError> {
    let bytes = serde_json::to_vec(&AttemptCursorPayload {
        schema: ATTEMPT_CURSOR_SCHEMA.to_string(),
        run_id: run.as_str().to_string(),
        task_id: task.as_str().to_string(),
        attempt_number,
    })
    .map_err(|error| ControlPlaneError::unavailable(error.to_string()))?;
    AttemptCursor::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))
}

fn decode_attempt_cursor(
    cursor: &AttemptCursor,
    run: &RunId,
    task: &TaskId,
) -> Result<u32, ControlPlaneError> {
    if cursor.as_str().len() > RUN_CURSOR_BOUND {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane attempt cursor exceeds the size bound",
        ));
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.as_str())
        .map_err(|_| {
            ControlPlaneError::invalid_argument("control-plane attempt cursor is invalid")
        })?;
    let payload: AttemptCursorPayload = serde_json::from_slice(&bytes).map_err(|_| {
        ControlPlaneError::invalid_argument("control-plane attempt cursor is invalid")
    })?;
    if payload.schema != ATTEMPT_CURSOR_SCHEMA
        || payload.run_id != run.as_str()
        || payload.task_id != task.as_str()
        || payload.attempt_number == 0
    {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane attempt cursor is invalid for this task",
        ));
    }
    Ok(payload.attempt_number)
}

fn project_task(
    record: &AgentTaskRunRecord,
    task: &crate::agent_task_lifecycle::AgentTaskRunTask,
) -> Result<ControlPlaneTask, ControlPlaneError> {
    let run = RunId::new(&record.run_id)
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?;
    let task_id = TaskId::new(&task.task_id)
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?;
    let mission = crate::agent_task_lifecycle::canonical_mission(record)
        .map_err(|error| ControlPlaneError::invalid_argument(error.attributed_message()))?;
    Ok(ControlPlaneTask {
        schema: CONTROL_PLANE_TASK_SCHEMA.to_string(),
        mission,
        run,
        task: task_id,
        state: task.state(),
    })
}

fn encode_task_cursor(run: &RunId, task: &TaskId) -> Result<TaskCursor, ControlPlaneError> {
    let bytes = serde_json::to_vec(&TaskCursorPayload {
        schema: TASK_CURSOR_SCHEMA.to_string(),
        run_id: run.as_str().to_string(),
        task_id: task.as_str().to_string(),
    })
    .map_err(|error| ControlPlaneError::unavailable(error.to_string()))?;
    TaskCursor::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))
}

fn decode_task_cursor(cursor: &TaskCursor, run: &RunId) -> Result<String, ControlPlaneError> {
    if cursor.as_str().len() > RUN_CURSOR_BOUND {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane task cursor exceeds the size bound",
        ));
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.as_str())
        .map_err(|_| ControlPlaneError::invalid_argument("control-plane task cursor is invalid"))?;
    let payload: TaskCursorPayload = serde_json::from_slice(&bytes)
        .map_err(|_| ControlPlaneError::invalid_argument("control-plane task cursor is invalid"))?;
    if payload.schema != TASK_CURSOR_SCHEMA
        || payload.run_id != run.as_str()
        || payload.task_id.trim().is_empty()
    {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane task cursor is invalid for this run",
        ));
    }
    Ok(payload.task_id)
}

impl<L: RunLookup + MissionLookup> OrchestrationService<L> {
    pub fn mission(&self, id: &MissionId) -> Result<ControlPlaneMission, ControlPlaneError> {
        self.lookup
            .get_mission(id)?
            .map(project_mission)
            .transpose()?
            .ok_or_else(|| ControlPlaneError::not_found(format!("mission not found: {id}")))
    }

    pub fn missions(
        &self,
        request: &ControlPlaneMissionListRequest,
    ) -> Result<ControlPlaneMissionPage, ControlPlaneError> {
        request.validate()?;
        let after = request
            .cursor
            .as_ref()
            .map(decode_mission_cursor)
            .transpose()?;
        let page = self
            .lookup
            .list_missions(after.as_ref(), request.limit as usize)?;
        let missions = page
            .missions
            .into_iter()
            .map(project_mission)
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = page
            .next_cursor
            .as_ref()
            .map(encode_mission_cursor)
            .transpose()?;
        Ok(ControlPlaneMissionPage {
            schema: CONTROL_PLANE_MISSION_PAGE_SCHEMA.to_string(),
            missions,
            has_more: next_cursor.is_some(),
            next_cursor,
        })
    }
}

fn project_mission(
    mission: homeboy_core::observation::MissionRecord,
) -> Result<ControlPlaneMission, ControlPlaneError> {
    Ok(ControlPlaneMission {
        schema: CONTROL_PLANE_MISSION_SCHEMA.to_string(),
        mission: MissionId::new(mission.id)
            .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
        created_at: mission.created_at,
        updated_at: mission.updated_at,
        run_count: mission.run_count,
    })
}

fn encode_mission_cursor(
    position: &homeboy_core::observation::MissionCursor,
) -> Result<MissionCursor, ControlPlaneError> {
    let bytes = serde_json::to_vec(&MissionCursorPayload {
        schema: MISSION_CURSOR_SCHEMA.to_string(),
        created_at: position.created_at.clone(),
        mission_id: position.id.clone(),
    })
    .map_err(|error| ControlPlaneError::unavailable(error.to_string()))?;
    MissionCursor::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))
}

fn decode_mission_cursor(
    cursor: &MissionCursor,
) -> Result<homeboy_core::observation::MissionCursor, ControlPlaneError> {
    if cursor.as_str().len() > RUN_CURSOR_BOUND {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane mission cursor exceeds the size bound",
        ));
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.as_str())
        .map_err(|_| {
            ControlPlaneError::invalid_argument("control-plane mission cursor is invalid")
        })?;
    let payload: MissionCursorPayload = serde_json::from_slice(&bytes).map_err(|_| {
        ControlPlaneError::invalid_argument("control-plane mission cursor is invalid")
    })?;
    if payload.schema != MISSION_CURSOR_SCHEMA
        || payload.created_at.trim().is_empty()
        || payload.mission_id.trim().is_empty()
    {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane mission cursor is invalid",
        ));
    }
    Ok(homeboy_core::observation::MissionCursor {
        created_at: payload.created_at,
        id: payload.mission_id,
    })
}

impl<L: RunLookup + RunListLookup> OrchestrationService<L> {
    /// Stable, bounded, non-reconciling discovery over immutable submission
    /// ordering. The cursor names the final run in the preceding page.
    pub fn runs(
        &self,
        request: &ControlPlaneRunListRequest,
    ) -> Result<ControlPlaneRunPage, ControlPlaneError> {
        request.validate()?;
        let decoded = request.cursor.as_ref().map(decode_run_cursor).transpose()?;
        if let Some((_, cursor_mission)) = &decoded {
            if cursor_mission.as_ref() != request.mission.as_ref() {
                return Err(ControlPlaneError::invalid_argument(
                    "control-plane run cursor does not match the mission filter",
                ));
            }
        }
        let after = decoded.as_ref().map(|(position, _)| position);
        let page = self
            .lookup
            .list(request.mission.as_ref(), after, request.limit as usize)?;
        let runs = page
            .snapshots
            .into_iter()
            .map(|snapshot| project_snapshot(&snapshot, true))
            .collect::<Result<Vec<_>, _>>()?;
        let has_more = page.next_position.is_some();
        let next_cursor = page
            .next_position
            .as_ref()
            .map(|position| encode_run_cursor(position, request.mission.as_ref()))
            .transpose()?;
        Ok(ControlPlaneRunPage {
            schema: CONTROL_PLANE_RUN_PAGE_SCHEMA.to_string(),
            runs,
            next_cursor,
            has_more,
        })
    }
}

fn encode_run_cursor(
    position: &RunPagePosition,
    mission: Option<&MissionId>,
) -> Result<RunCursor, ControlPlaneError> {
    let bytes = serde_json::to_vec(&RunCursorPayload {
        schema: RUN_CURSOR_SCHEMA.to_string(),
        started_at: position.started_at.clone(),
        run_id: position.run_id.clone(),
        mission_id: mission.map(|mission| mission.as_str().to_string()),
    })
    .map_err(|error| ControlPlaneError::unavailable(error.to_string()))?;
    RunCursor::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))
}

fn decode_run_cursor(
    cursor: &RunCursor,
) -> Result<(RunPagePosition, Option<MissionId>), ControlPlaneError> {
    if cursor.as_str().len() > RUN_CURSOR_BOUND {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane run cursor exceeds the size bound",
        ));
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.as_str())
        .map_err(|_| ControlPlaneError::invalid_argument("control-plane run cursor is invalid"))?;
    let payload: RunCursorPayload = serde_json::from_slice(&bytes)
        .map_err(|_| ControlPlaneError::invalid_argument("control-plane run cursor is invalid"))?;
    if payload.schema != RUN_CURSOR_SCHEMA
        || payload.started_at.trim().is_empty()
        || payload.run_id.trim().is_empty()
    {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane run cursor is invalid",
        ));
    }
    let mission = payload
        .mission_id
        .map(MissionId::new)
        .transpose()
        .map_err(|_| ControlPlaneError::invalid_argument("control-plane run cursor is invalid"))?;
    Ok((
        RunPagePosition {
            started_at: payload.started_at,
            run_id: payload.run_id,
        },
        mission,
    ))
}

fn review_promotion_candidates(
    run_id: &str,
    request: &ControlPlaneRunReviewRequest,
    aggregate: &crate::agent_task_schedule::AgentTaskAggregate,
    review: &crate::agent_task_aggregate::AgentTaskAggregateReport,
    record: &AgentTaskRunRecord,
    cook_contract: Option<&(&str, &Value)>,
) -> Vec<Value> {
    review
        .apply_candidates
        .iter()
        .chain(review.review_candidates.iter().filter(|candidate| {
            aggregate
                .outcomes
                .iter()
                .find(|outcome| outcome.task_id == candidate.task_id)
                .is_some_and(|outcome| {
                    outcome.status
                        == crate::agent_task::AgentTaskOutcomeStatus::CandidateRecoverable
                })
        }))
        .flat_map(|candidate| {
            let commit = aggregate.outcomes.iter()
                .find(|outcome| outcome.task_id == candidate.task_id)
                .and_then(|outcome| outcome.candidate.as_ref());
            let selection_required = false;
            commit.into_iter().map(move |commit| {
                let artifact_id = commit.candidate_sha.clone();
                let mut command = vec![
                    "homeboy".to_string(),
                    "agent-task".to_string(),
                    "promote".to_string(),
                    run_id.to_string(),
                    "--task-id".to_string(),
                    candidate.task_id.clone(),
                ];
                // A promotion that cannot be read is no continuation; the
                // promote command reports why.
                let continuation = crate::agent_task_service::recorded_promotion_report(
                    &record.metadata,
                )
                .ok()
                .flatten()
                .filter(|promotion| {
                    crate::agent_task_service::promotion_is_resumable(promotion, false)
                        && promotion.pointer("/source/task_id").and_then(Value::as_str)
                            == Some(candidate.task_id.as_str())
                        && promotion
                            .pointer("/candidate/candidate_sha")
                            .and_then(Value::as_str)
                            == Some(artifact_id.as_str())
                });
                let destination = continuation
                    .as_ref()
                    .and_then(|promotion| promotion.pointer("/target/worktree"))
                    .and_then(Value::as_str)
                    .or(request.to_worktree.as_deref());
                let command = destination.and_then(|destination| {
                    command.extend(["--to-worktree".to_string(), destination.to_string()]);
                    let resume_contract = continuation
                        .as_ref()
                        .and_then(|promotion| promotion.pointer("/provenance/resume_contract"))
                        .filter(|_| cook_contract.is_none());
                    let resume_gate_error = resume_contract.and_then(|contract| {
                        contract
                            .get("gates")
                            .ok_or("resume contract has no gate policy")
                            .and_then(|gates| {
                                serde_json::from_value::<crate::agent_task_gate::VerifyGateOptions>(
                                    gates.clone(),
                                )
                                .map(|_| ())
                                .map_err(|_| "resume contract has an invalid gate policy")
                            })
                            .err()
                    });
                    if let Some(contract) = continuation
                        .as_ref()
                        .and_then(|promotion| promotion.pointer("/provenance/resume_contract"))
                    {
                        append_resume_base(&mut command, contract);
                        if resume_contract.is_some() && resume_gate_error.is_none() {
                            command.push("--gates-from-resume-contract".to_string());
                        }
                    } else if let Some((base, _)) = cook_contract {
                        command.extend(["--base".to_string(), base.to_string()]);
                    }
                    if cook_contract.is_some() {
                        command.push("--gates-from-cook-recipe".to_string());
                    }
                    command.extend(
                        request
                            .provider_argv
                            .iter()
                            .map(|argument| format!("--provider-argv={argument}")),
                    );
                    resume_gate_error.is_none().then_some(command)
                });
                serde_json::json!({
                    "task_id": candidate.task_id,
                    "artifact_id": artifact_id,
                    "reason": candidate.reason,
                    "command": command,
                    "ready": command.is_some(),
                    "destination_required": destination.is_none(),
                    "selection_required": selection_required,
                    "unavailable_reason": (destination.is_some() && command.is_none()).then_some("durable resume contract has an invalid gate policy"),
                })
            })
        })
        .collect()
}

fn append_resume_base(command: &mut Vec<String>, contract: &Value) {
    if let Some(base) = contract.pointer("/inputs/base_ref").and_then(Value::as_str) {
        command.extend(["--base".to_string(), base.to_string()]);
    }
}

fn review_retry_context(run_id: &str) -> Value {
    serde_json::json!({
        "run_id": run_id,
        "retry_action": ControlPlaneAction::Retry,
        "recover_action": ControlPlaneAction::Recover,
    })
}

impl OrchestrationService<LifecycleStoreLookup> {
    /// Operations wired by the durable lifecycle-backed provider.
    pub fn capabilities() -> ControlPlaneCapabilities {
        let mut capabilities = Self::read_capabilities();
        capabilities.resources.push(ControlPlaneResource::Review);
        capabilities
            .operations
            .push(ControlPlaneOperation::GetRunReview);
        capabilities
            .operations
            .push(ControlPlaneOperation::ExecuteRunAction);
        capabilities
    }

    /// Read review evidence exclusively from this service's injected store.
    pub fn review(
        &self,
        requested_id: &RunId,
        request: &ControlPlaneRunReviewRequest,
    ) -> Result<ControlPlaneRunReview, ControlPlaneError> {
        let target = crate::agent_task_lifecycle::resolve_cook_reader_target_in_store(
            &self.lookup.store,
            requested_id.as_str(),
        )
        .map_err(map_lifecycle_error)?;
        let mut durable_read = crate::agent_task_lifecycle::exact_durable_local_read_in_store(
            &self.lookup.store,
            &target.run_id,
        )
        .map_err(map_lifecycle_error)?;
        // Review consumes promotion content; status and ordinary inspection do not.
        let root = self
            .lookup
            .store
            .open_observation_initialized()
            .and_then(|store| store.artifact_root())
            .map_err(map_lifecycle_error)?;
        if let Some(promotion) = durable_read
            .record
            .metadata
            .pointer_mut("/cook_delivery/artifacts/promotion")
        {
            *promotion =
                homeboy_core::observation::store::metadata_payloads::resolve_metadata_payload(
                    promotion, &root,
                )
                .map_err(map_lifecycle_error)?;
        }
        let snapshot = self
            .lookup
            .snapshot_from_pair(durable_read.record.clone(), durable_read.aggregate.clone())?;
        let record = &snapshot.record;
        let run_id = record.run_id.as_str();
        let resource = project_snapshot(&snapshot, false)?;
        let mut aggregate = durable_read.aggregate;
        if let Some(aggregate) = &mut aggregate {
            crate::agent_task_artifacts::resolve_aggregate_runner_evidence(aggregate, &root)
                .map_err(map_lifecycle_error)?;
        }
        let aggregate_review = aggregate.as_ref().map(|aggregate| {
            crate::agent_task_aggregate::AgentTaskAggregateReport::from(aggregate.outcomes.clone())
        });
        let recipe =
            crate::agent_task_service::CookRecipeStore::new(self.lookup.store.roots().clone())
                .load_recipe_for_attempt(run_id, None)
                .map_err(map_lifecycle_error)?;
        let cook_contract = recipe.as_ref().map(review_cook_contract).transpose()?;
        let promotion_candidates = aggregate
            .as_ref()
            .zip(aggregate_review.as_ref())
            .map(|(aggregate, review)| {
                review_promotion_candidates(
                    run_id,
                    request,
                    aggregate,
                    review,
                    record,
                    cook_contract.as_ref(),
                )
            })
            .unwrap_or_default();
        let failure_reasons = aggregate
            .as_ref()
            .map(review_failure_reasons)
            .filter(|reasons| !reasons.is_empty());
        let delivery = CookDelivery::from_run_metadata(&record.metadata);
        let canonical_candidate =
            review_canonical_candidate(delivery.as_ref(), aggregate_review.as_ref(), &resource);
        let promotion = crate::agent_task_service::recorded_promotion_report(&record.metadata)
            .map_err(map_lifecycle_error)?;
        let recipe_source = recipe
            .as_ref()
            .and_then(|recipe| recipe.finalization["source_worktree_path"].as_str());
        let candidate_diff =
            review_candidate_diff(record, delivery.as_ref(), promotion.as_ref(), recipe_source);
        let (source_record, cleanup_evidence) = review_record_projection(&durable_read.record);
        let mut evidence = serde_json::json!({
            "record": source_record,
            "logs": crate::agent_task_lifecycle::logs_in_store(&self.lookup.store, run_id).map_err(map_lifecycle_error)?,
            "artifacts": crate::agent_task_lifecycle::artifacts_in_store(&self.lookup.store, run_id).map_err(map_lifecycle_error)?,
            "aggregate": aggregate,
            "aggregate_review": aggregate_review,
            "promotion_candidates": promotion_candidates,
            "diagnostic_summary": failure_reasons.as_ref().and_then(|reasons| reasons.first()).cloned(),
            "failure_reasons": failure_reasons,
            "execution_states": review_execution_states(aggregate.as_ref(), aggregate_review.as_ref(), &canonical_candidate, delivery.as_ref(), &resource),
            "canonical_candidate": canonical_candidate,
            "candidate_diff": candidate_diff,
            "next_actions": review_next_actions(
                record,
                aggregate_review.as_ref(),
                request.to_worktree.is_some(),
                resource.recovery.as_ref(),
            ),
            "cleanup_evidence": cleanup_evidence,
            "transport": { "authoritative": "homeboy-agent-task-lifecycle", "chat_state_required": false },
            "action_eligibility": resource.action_eligibility,
            "retry_context": review_retry_context(run_id),
            "read": { "phase": "controller_local", "mutated": false, "unavailable_sources": durable_read.unavailable_sources },
        });
        evidence["review_form"] = aggregate
            .as_ref()
            .and_then(crate::agent_task_service::persisted_review_form)
            .unwrap_or(Value::Null);
        if let Some(selection) = target.selection {
            if selection.latest_attempt_run_id != run_id {
                let latest = crate::agent_task_lifecycle::exact_durable_local_read_in_store(
                    &self.lookup.store,
                    &selection.latest_attempt_run_id,
                )
                .map_err(map_lifecycle_error)?;
                let review_form = latest
                    .aggregate
                    .as_ref()
                    .and_then(crate::agent_task_service::persisted_review_form);
                // The review form is the latest attempt's own account.
                evidence["review_form"] = review_form.clone().unwrap_or(Value::Null);
                evidence["contributing_attempt"] = serde_json::json!({
                    "run_id": latest.record.run_id,
                    "review_form": review_form,
                    "verification": crate::agent_task_service::recorded_promotion_report(&latest.record.metadata)
                        .map_err(map_lifecycle_error)?,
                });
            }
            evidence["candidate_selection"] = serde_json::json!(selection);
        }
        Ok(ControlPlaneRunReview {
            schema: homeboy_control_plane_contract::CONTROL_PLANE_RUN_REVIEW_SCHEMA.to_string(),
            run: resource.run.clone(),
            resource,
            evidence: bounded_review_evidence(evidence),
        })
    }

    /// Execute the canonical run mutation against the same durable lifecycle
    /// store used by status and events.
    pub fn execute_action(
        &self,
        requested_id: &RunId,
        request: &ControlPlaneActionRequest,
    ) -> Result<ControlPlaneActionAcknowledgement, ControlPlaneError> {
        self.execute_action_with_delegates(
            requested_id,
            request,
            |run_id, parameters, _intent| default_retry(run_id, parameters),
            |run_id, _intent| default_resume(run_id),
        )
    }

    /// Read the durable lifecycle-owned effect record. A missing record is
    /// `not_started`; malformed terminal evidence is `unknown`, never success.
    pub fn effect_status(
        &self,
        _requested_id: &RunId,
        effect_id: &EffectId,
    ) -> Result<ControlPlaneEffectStatus, ControlPlaneError> {
        let observation = self
            .lookup
            .store
            .open_observation_initialized()
            .map_err(map_lifecycle_error)?;
        let effect = observation
            .control_plane_effect_status(effect_id)
            .map_err(map_lifecycle_error)?;
        let mut status = ControlPlaneEffectStatus {
            schema: CONTROL_PLANE_EFFECT_STATUS_SCHEMA.to_string(),
            effect_id: effect_id.clone(),
            state: ControlPlaneEffectExecutionState::NotStarted,
            acknowledgement: None,
            message: None,
        };
        let Some(effect) = effect else {
            return Ok(status);
        };
        if effect.recovery_required {
            status.state = ControlPlaneEffectExecutionState::Unknown;
            status.message = Some(
                "legacy action claim requires authoritative reconciliation before redispatch"
                    .to_string(),
            );
            return Ok(status);
        }
        match effect.state {
            homeboy_control_plane_contract::ControlPlaneEffectState::Pending
            | homeboy_control_plane_contract::ControlPlaneEffectState::Leased => {
                status.state = ControlPlaneEffectExecutionState::Running;
            }
            homeboy_control_plane_contract::ControlPlaneEffectState::Terminal => match effect
                .terminal
            {
                Some(terminal) => {
                    status.state =
                        if terminal.acknowledgement.outcome == ControlPlaneActionOutcome::Failed {
                            ControlPlaneEffectExecutionState::Failed
                        } else {
                            ControlPlaneEffectExecutionState::Succeeded
                        };
                    status.acknowledgement = Some(terminal.acknowledgement);
                }
                None => {
                    status.state = ControlPlaneEffectExecutionState::Unknown;
                    status.message = Some("terminal effect has no acknowledgement".to_string());
                }
            },
        }
        Ok(status)
    }

    fn execute_action_with_delegates<F, R>(
        &self,
        requested_id: &RunId,
        request: &ControlPlaneActionRequest,
        retry: F,
        resume: R,
    ) -> Result<ControlPlaneActionAcknowledgement, ControlPlaneError>
    where
        F: FnOnce(
            &str,
            &ControlPlaneRetryParameters,
            &ControlPlaneActionRequest,
        )
            -> homeboy_core::Result<crate::agent_task_service::AgentTaskRetryServiceResult>,
        R: FnOnce(
            &str,
            &ControlPlaneActionRequest,
        ) -> homeboy_core::Result<
            crate::agent_task_service::AgentTaskRunResult<
                crate::agent_task_schedule::AgentTaskAggregate,
            >,
        >,
    {
        validate_action_request(request)?;
        let observation = self
            .lookup
            .store
            .open_observation_initialized()
            .map_err(map_lifecycle_error)?;
        // Action admission resolves aliases from the transactional projection.
        // Filesystem Cook indexes remain compatibility reads and cannot broaden
        // a mutation target when they are absent or unreadable.
        let projected = observation
            .control_plane_resource_projection("agent_task_run", requested_id.as_str())
            .map_err(map_lifecycle_error)?;
        let resolved = match projected {
            // Reconcile is scope aware and its callers expand a Cook group into
            // exact members before acting. Retargeting an exact member onto the
            // alias owner would give one attempt every member's claim and leave
            // the others unreconciled, so an existing record wins here and the
            // alias is followed only when the id is nothing but an alias.
            Some(_projection)
                if request.action == ControlPlaneAction::Reconcile
                    && observation
                        .control_plane_resource_projection_exact(
                            "agent_task_run",
                            requested_id.as_str(),
                        )
                        .map_err(map_lifecycle_error)?
                        .is_some() =>
            {
                requested_id.as_str().to_string()
            }
            Some(projection) => projection.resource_id,
            None => requested_id.as_str().to_string(),
        };
        let record = self
            .lookup
            .store
            .read_record(&resolved)
            .map_err(map_lifecycle_error)?;
        if request.action == ControlPlaneAction::Recover
            && request.parameters.data["preflight"] == true
        {
            let parameters: crate::recovery_action::RecoverParameters =
                serde_json::from_value(request.parameters.data.clone()).map_err(|error| {
                    ControlPlaneError::invalid_argument(format!("recover parameters: {error}"))
                })?;
            let (data, code) = if crate::agent_task_service::recovers_as_run(&resolved)
                .map_err(map_lifecycle_error)?
            {
                (
                    serde_json::json!({"run_id": resolved, "step": {"kind": "resume"}, "preflight": true}),
                    0,
                )
            } else {
                crate::recovery_action::execute(&resolved, parameters)
                    .map_err(map_lifecycle_error)?
            };
            return Ok(ControlPlaneActionAcknowledgement {
                schema: CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA.into(),
                acknowledgement: request.effect_id.0.clone(),
                run: RunId::new(&resolved)
                    .map_err(|e| ControlPlaneError::invalid_argument(e.to_string()))?,
                action: request.action,
                idempotency_key: request.idempotency_key.clone(),
                actor: request.actor.clone(),
                accepted_at: now_timestamp(),
                completed_at: now_timestamp(),
                outcome: if code == 0 {
                    ControlPlaneActionOutcome::Succeeded
                } else {
                    ControlPlaneActionOutcome::Failed
                },
                resource: project_in_store(&self.lookup.store, &record)?,
                result: ControlPlaneActionPayload {
                    schema: homeboy_control_plane_contract::CONTROL_PLANE_RECOVER_RESULT_SCHEMA
                        .into(),
                    data: serde_json::json!({"report": data, "exit_code": code}),
                },
                message: None,
            });
        }
        // Admission is fenced by the projection committed with the lifecycle
        // record. The filesystem record is now a compatibility read for the
        // domain effect, never the authority deciding whether it may start.
        let accepted_at = now_timestamp();
        let request_digest = homeboy_engine_primitives::content_hash::sha256_hex(
            serde_json::to_vec(request)
                .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?
                .as_slice(),
        );
        let intent = ControlPlaneActionIntent {
            schema: CONTROL_PLANE_ACTION_INTENT_SCHEMA.to_string(),
            effect_id: request.effect_id.clone(),
            resource: ControlPlaneActionResource {
                resource: ControlPlaneRef::Run(
                    RunId::new(&record.run_id)
                        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
                ),
                run: RunId::new(&record.run_id)
                    .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
                original_alias: (requested_id.as_str() != record.run_id)
                    .then(|| requested_id.as_str().to_string()),
            },
            request: request.clone(),
            request_digest,
            accepted_at,
        };
        let idempotency_digest =
            homeboy_engine_primitives::content_hash::sha256_hex(request.idempotency_key.as_bytes());
        let fenced = cook_cancellation_fence(&self.lookup.store, &record).is_some();
        let admission = observation
            .enqueue_control_plane_action_intent(
                &intent,
                "agent_task_run",
                &idempotency_digest,
                |projection, run| {
                    agent_task_admission_fence(projection, run, request.action, fenced)
                },
            )
            .map_err(map_lifecycle_error)?;
        let effect = match admission {
            homeboy_core::observation::store::ControlPlaneEffectAdmission::Enqueued(effect)
            | homeboy_core::observation::store::ControlPlaneEffectAdmission::Duplicate(effect) => {
                effect
            }
        };
        if effect.state == ControlPlaneEffectState::Terminal {
            return effect
                .terminal
                .map(|terminal| terminal.acknowledgement)
                .ok_or_else(|| {
                    ControlPlaneError::unavailable("terminal action effect has no acknowledgement")
                });
        }
        let operation_key = format!(
            "control-plane-action:{}:{}",
            action_name(request.action),
            request.effect_id.0
        );
        if effect.lease_fence == 0 {
            append_action_event_in_store(
                &self.lookup.store,
                &record,
                request,
                &operation_key,
                "action.accepted",
                &effect.intent.accepted_at,
                serde_json::json!({
                    "operation_digest": action_operation_digest(&operation_key),
                    "action": request.action,
                    "acknowledgement": format!(
                        "{}:action:{}:{}",
                        record.run_id,
                        action_name(request.action),
                        request.idempotency_key
                    ),
                    "actor": request.actor,
                    "expected_updated_at": request.expected_updated_at,
                    "confirmed": request.confirmed,
                    "parameters": request.parameters,
                }),
            )?;
        }
        let owner = format!("agent-task:{}", std::process::id());
        let now = Utc::now();
        let expires_at = (now
            + chrono::Duration::from_std(self.action_lease).expect("bounded lease"))
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let normal_lease = observation
            .lease_control_plane_effect_by_id(
                &request.effect_id,
                &owner,
                &now.to_rfc3339(),
                &expires_at,
            )
            .map_err(map_lifecycle_error)?;
        let (lease, recovering) = match normal_lease {
            Some(lease) => (lease, false),
            None => (
                observation
                    .claim_control_plane_effect_recovery_by_id(
                        &request.effect_id,
                        &owner,
                        &now.to_rfc3339(),
                        &expires_at,
                    )
                    .map_err(map_lifecycle_error)?
                    .ok_or_else(|| {
                        ControlPlaneError::unavailable("action effect is already leased")
                    })?,
                true,
            ),
        };
        // Recovery can wait for Lab admission and execute gates for much longer
        // than ACTION_LEASE. Keep the outer action owned through terminalization,
        // independently of the inner Cook operation's lease.
        let _heartbeat = crate::agent_task_lifecycle::EffectLeaseHeartbeat::start(
            self.lookup.store.clone(),
            request.effect_id.clone(),
            lease.lease_fence,
            self.action_lease,
        );
        let accepted_at = lease.intent.accepted_at.clone();
        if recovering {
            let recovered = recover_interrupted_action_acknowledgement(
                &self.lookup.store,
                &record,
                request,
                &accepted_at,
            )?;
            let recovered = observation
                .terminalize_finished_control_plane_effect(
                    &request.effect_id,
                    lease.lease_fence,
                    &ControlPlaneEffectTerminal {
                        schema: CONTROL_PLANE_EFFECT_TERMINAL_SCHEMA.to_string(),
                        completed_at: recovered.completed_at.clone(),
                        acknowledgement: recovered.clone(),
                        audit: ControlPlaneEffectAudit {
                            schema: CONTROL_PLANE_EFFECT_AUDIT_SCHEMA.to_string(),
                            observed_at: now_timestamp(),
                            evidence: serde_json::json!({
                                "recovery_disposition": "reconciled_expired_effect_lease",
                                "operation_key": operation_key,
                            }),
                        },
                    },
                )
                .map_err(map_lifecycle_error)?
                .terminal
                .ok_or_else(|| {
                    ControlPlaneError::unavailable("terminal action effect has no acknowledgement")
                })?
                .acknowledgement;
            ensure_action_events_in_store(
                &self.lookup.store,
                &record,
                request,
                &operation_key,
                &recovered,
            )?;
            return Ok(recovered);
        }
        let acknowledgement = format!(
            "{}:action:{}:{}",
            record.run_id,
            action_name(request.action),
            request.idempotency_key
        );
        let mut cascade = None;
        if request.action == ControlPlaneAction::Cancel {
            let members = crate::agent_task_lifecycle::cook_member_ids_in_store(
                &self.lookup.store,
                requested_id.as_str(),
            );
            let active = members
                .iter()
                .filter_map(|id| self.lookup.store.read_record(id).ok())
                .filter(|run| {
                    !run.state().is_terminal()
                        || crate::agent_task_lifecycle::CookRunState::of(run).live_owner
                        || !run.owned_gate_jobs.is_empty()
                })
                .map(|run| CancellationAttempt::capture(&self.lookup.store, run))
                .collect::<Vec<_>>();
            // When the caller targets the Cook ID, the mission fence stops its
            // loop from admitting another attempt. Write it before the terminal check:
            // a candidate-recoverable attempt is terminal, yet its Cook loop is
            // still deciding whether to continue (#15695).
            prepare_targeted_cancellation(
                &self.lookup.store,
                requested_id.as_str(),
                &record,
                &request.actor,
                request
                    .parameters
                    .data
                    .get("reason")
                    .and_then(Value::as_str),
            )
            .map_err(map_lifecycle_error)?;
            if !members.is_empty() {
                let mut errors = crate::agent_task_lifecycle::stop_cook_processes_in_store(
                    &self.lookup.store,
                    requested_id.as_str(),
                );
                errors.extend(
                    crate::agent_task_lifecycle::cancel_other_cook_members_in_store(
                        &self.lookup.store,
                        requested_id.as_str(),
                        &resolved,
                        request.parameters.data["reason"].as_str(),
                    ),
                );
                cascade = Some((active, errors));
            }
        }
        let cancel_deadline = Instant::now() + self.cancel_wait;
        let (outcome, resource, mut result, mut message) = if let Some(reason) =
            action_unavailability(&record, request.action, fenced)
        {
            (
                ControlPlaneActionOutcome::Failed,
                project_in_store(&self.lookup.store, &record)?,
                ControlPlaneActionPayload::empty(),
                Some(reason),
            )
        } else {
            match request.action {
                ControlPlaneAction::Recover => {
                    let parameters: crate::recovery_action::RecoverParameters =
                        serde_json::from_value(request.parameters.data.clone()).map_err(
                            |error| {
                                ControlPlaneError::invalid_argument(format!(
                                    "recover parameters: {error}"
                                ))
                            },
                        )?;
                    let recovered = if parameters.candidate_ref.is_none()
                        && crate::agent_task_service::recovers_as_run(&resolved)
                            .map_err(map_lifecycle_error)?
                    {
                        if parameters.preflight {
                            Ok((
                                serde_json::json!({"run_id": resolved, "step": {"kind": "resume"}, "preflight": true}),
                                0,
                            ))
                        } else {
                            let (outcome, resource, result, message) = self.continue_run(
                                requested_id,
                                request,
                                &record,
                                &resolved,
                                resume,
                            )?;
                            let report = serde_json::json!({
                                "schema": CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA,
                                "acknowledgement": acknowledgement,
                                "run": record.run_id,
                                "action": request.action,
                                "idempotency_key": request.idempotency_key,
                                "actor": request.actor,
                                "accepted_at": accepted_at,
                                "completed_at": now_timestamp(),
                                "outcome": outcome,
                                "resource": resource,
                                "result": result,
                                "message": message,
                            });
                            crate::agent_task_action_result::resume_report(
                                &result,
                                outcome,
                                report,
                                message.as_deref(),
                            )
                        }
                    } else {
                        crate::recovery_action::execute(&resolved, parameters)
                    };
                    let current = self
                        .lookup
                        .store
                        .read_record(&resolved)
                        .map_err(map_lifecycle_error)?;
                    match recovered {
                        Ok((report, code)) => (if code == 0 { ControlPlaneActionOutcome::Succeeded } else { ControlPlaneActionOutcome::Failed }, project_in_store(&self.lookup.store, &current)?, ControlPlaneActionPayload { schema: homeboy_control_plane_contract::CONTROL_PLANE_RECOVER_RESULT_SCHEMA.into(), data: serde_json::json!({"report": report, "exit_code": code}) }, None),
                        Err(error) => (ControlPlaneActionOutcome::Failed, project_in_store(&self.lookup.store, &current)?, ControlPlaneActionPayload::empty(), Some(error.attributed_message())),
                    }
                }
                ControlPlaneAction::Cancel
                    if record
                        .cook_continuation_work()
                        .is_some_and(|work| work.live_claim()) =>
                {
                    crate::agent_task_lifecycle::request_cook_continuation_cancel(
                        &self.lookup.store,
                        &resolved,
                    )
                    .map_err(map_lifecycle_error)?;
                    let current = self
                        .lookup
                        .store
                        .read_record(&resolved)
                        .map_err(map_lifecycle_error)?;
                    let mut result = cancel_result_for_record(&current, Duration::ZERO, 0, None);
                    result.terminal = !current
                        .cook_continuation_work()
                        .is_some_and(|work| work.live_claim());
                    result.disposition = if result.terminal {
                        ControlPlaneCancelDisposition::Cancelled
                    } else {
                        ControlPlaneCancelDisposition::Requested
                    };
                    (
                        ControlPlaneActionOutcome::Succeeded,
                        project_in_store(&self.lookup.store, &current)?,
                        mission_cancel_result_payload(
                            &self.lookup.store,
                            requested_id.as_str(),
                            result,
                        ),
                        Some("Cook continuation cancellation requested".into()),
                    )
                }
                ControlPlaneAction::Cancel if record.state().is_terminal() => {
                    let retired = record.state() == RunExecutionState::CandidateRecoverable;
                    let record = self
                        .lookup
                        .store
                        .read_record(&resolved)
                        .map_err(map_lifecycle_error)?;
                    let fenced = cook_cancellation_fence(&self.lookup.store, &record).is_some();
                    // A retired candidate is just this request's Cancelled record.
                    let retired = retired && record.state() == RunExecutionState::Cancelled;
                    let resource = project_in_store(&self.lookup.store, &record)?;
                    let verifying = resource.phase.as_deref() == Some(LIVE_GATE_VERIFYING_PHASE);
                    let mut result = cancel_result_for_record(&record, Duration::ZERO, 0, None);
                    if fenced || retired {
                        result.disposition = ControlPlaneCancelDisposition::Cancelled;
                        result.terminal = true;
                    } else if verifying {
                        // The attempt's recoverable latch is terminal, but the
                        // live verifier still has to observe the mission fence.
                        result.disposition = ControlPlaneCancelDisposition::Requested;
                        result.terminal = false;
                    }
                    (
                        if verifying || fenced || retired {
                            ControlPlaneActionOutcome::Succeeded
                        } else {
                            ControlPlaneActionOutcome::AlreadySatisfied
                        },
                        resource,
                        mission_cancel_result_payload(
                            &self.lookup.store,
                            requested_id.as_str(),
                            result,
                        ),
                        Some(if fenced {
                            "mission fenced; existing candidates preserved".to_string()
                        } else if retired {
                            "attempt cancelled; mission continues".to_string()
                        } else if verifying {
                            "Cook promotion verification cancellation requested".to_string()
                        } else {
                            "run is already terminal".to_string()
                        }),
                    )
                }
                ControlPlaneAction::Cancel => {
                    let parameters: ControlPlaneCancelParameters = serde_json::from_value(
                        request.parameters.data.clone(),
                    )
                    .map_err(|error| {
                        ControlPlaneError::invalid_argument(format!("cancel parameters: {error}"))
                    })?;
                    match crate::agent_task_lifecycle::cancel_run_in_store(
                        &self.lookup.store,
                        &resolved,
                        parameters.reason.as_deref(),
                    ) {
                        Ok(cancelled) => {
                            let (observed, result) = self.converge_cancellation(
                                &cancelled,
                                cancel_deadline,
                                cascade.is_some(),
                            );
                            let pending = !result.terminal;
                            let outcome = if pending {
                                ControlPlaneActionOutcome::AcceptedPending
                            } else if result.disposition
                                == ControlPlaneCancelDisposition::TerminalWithoutCancellation
                            {
                                ControlPlaneActionOutcome::AlreadySatisfied
                            } else {
                                ControlPlaneActionOutcome::Succeeded
                            };
                            let message = Some(if pending {
                                result.observation_error.clone().unwrap_or_else(|| {
                                    format!(
                                        "cancellation is pending for run '{}'; retry with `homeboy agent-task cancel {}`",
                                        observed.run_id, observed.run_id
                                    )
                                })
                            } else if self
                                .lookup
                                .store
                                .read_cook_index(requested_id.as_str())
                                .is_ok()
                            {
                                "mission fenced".to_string()
                            } else if observed
                                .metadata
                                .get("cook_id")
                                .and_then(Value::as_str)
                                .is_some()
                            {
                                "attempt cancelled; mission continues".to_string()
                            } else {
                                "run cancelled".to_string()
                            });
                            (
                                outcome,
                                project_in_store(&self.lookup.store, &observed)?,
                                mission_cancel_result_payload(
                                    &self.lookup.store,
                                    requested_id.as_str(),
                                    result,
                                ),
                                message,
                            )
                        }
                        Err(error)
                            if crate::agent_task_lifecycle::is_already_terminal_cancel_error(
                                &error,
                            ) =>
                        {
                            let current = self
                                .lookup
                                .store
                                .read_record(&resolved)
                                .map_err(map_lifecycle_error)?;
                            (
                                ControlPlaneActionOutcome::AlreadySatisfied,
                                project_in_store(&self.lookup.store, &current)?,
                                cancel_result_payload(cancel_result_for_record(
                                    &current,
                                    Duration::ZERO,
                                    0,
                                    None,
                                )),
                                Some("run is already terminal".to_string()),
                            )
                        }
                        Err(error) => (
                            ControlPlaneActionOutcome::Failed,
                            project_in_store(&self.lookup.store, &record)?,
                            ControlPlaneActionPayload::empty(),
                            Some(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND)),
                        ),
                    }
                }
                ControlPlaneAction::Reconcile => {
                    // The transactional control-plane effect above already owns
                    // admission, leasing and replay. A second claim inside the
                    // lifecycle projection can be discarded by its terminal guard
                    // when a stale observation still embeds a running record.
                    match crate::agent_task_service::reconcile_run_in_store(
                        &self.lookup.store,
                        &resolved,
                        false,
                    ) {
                        Ok(report) => {
                            let current = self
                                .lookup
                                .store
                                .read_record(&resolved)
                                .map_err(map_lifecycle_error)?;
                            let outcome = if report.failed > 0 {
                                ControlPlaneActionOutcome::Failed
                            } else if report.reconciled == 0 {
                                ControlPlaneActionOutcome::AlreadySatisfied
                            } else {
                                ControlPlaneActionOutcome::Succeeded
                            };
                            let message = report.failure_summary();
                            (
                                outcome,
                                project_in_store(&self.lookup.store, &current)?,
                                ControlPlaneActionPayload {
                                    schema: report.schema.to_string(),
                                    data: serde_json::to_value(report).unwrap_or_default(),
                                },
                                message,
                            )
                        }
                        Err(error) => (
                            ControlPlaneActionOutcome::Failed,
                            project_in_store(&self.lookup.store, &record)?,
                            ControlPlaneActionPayload::empty(),
                            Some(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND)),
                        ),
                    }
                }
                ControlPlaneAction::PlacementUpdate => {
                    let parameters: ControlPlanePlacementUpdateParameters = serde_json::from_value(
                        request.parameters.data.clone(),
                    )
                    .map_err(|error| {
                        ControlPlaneError::invalid_argument(format!(
                            "placement update parameters: {error}"
                        ))
                    })?;
                    let updated = (|| -> homeboy_core::Result<_> {
                        let updated = crate::agent_task_lifecycle::update_unmaterialized_cook_placement_in_store(
                                    &self.lookup.store,
                                    &resolved,
                                    &parameters.placement,
                                    &request.actor,
                                )?;
                        let reconciliation = scheduling_reconciliation(&updated);
                        let current = self.lookup.store.read_record(&resolved)?;
                        Ok((updated, current, reconciliation))
                    })();
                    match updated {
                        Ok((_updated, current, reconciliation)) => (
                            ControlPlaneActionOutcome::Succeeded,
                            project_in_store(&self.lookup.store, &current)?,
                            ControlPlaneActionPayload {
                                schema: CONTROL_PLANE_PLACEMENT_UPDATE_RESULT_SCHEMA.to_string(),
                                data: with_scheduling_blocker(serde_json::json!({
                                    "schema": CONTROL_PLANE_PLACEMENT_UPDATE_RESULT_SCHEMA,
                                    "run_id": current.run_id,
                                    "placement": parameters.placement,
                                    "reconciliation": reconciliation,
                                    "preserved_identity": true,
                                })),
                            },
                            None,
                        ),
                        Err(error) => (
                            ControlPlaneActionOutcome::Failed,
                            project_in_store(&self.lookup.store, &record)?,
                            ControlPlaneActionPayload::empty(),
                            Some(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND)),
                        ),
                    }
                }
                ControlPlaneAction::Retry => {
                    let mut parameters: ControlPlaneRetryParameters = serde_json::from_value(
                        request.parameters.data.clone(),
                    )
                    .map_err(|error| {
                        ControlPlaneError::invalid_argument(format!("retry parameters: {error}"))
                    })?;
                    parameters.new_run_id =
                        Some(retry_action_run_id(&record, request, &parameters));
                    match retry(&resolved, &parameters, request) {
                        Ok(retry) => {
                            let cook_retry = retry.record.metadata["cook_id"].is_string();
                            let outcome = if cook_retry && retry.record.state().is_terminal() {
                                ControlPlaneActionOutcome::Failed
                            } else if cook_retry {
                                ControlPlaneActionOutcome::AcceptedPending
                            } else if retry.created {
                                ControlPlaneActionOutcome::Succeeded
                            } else {
                                ControlPlaneActionOutcome::AlreadySatisfied
                            };
                            (
                                outcome,
                                project_in_store(&self.lookup.store, &retry.record)?,
                                ControlPlaneActionPayload {
                                    schema: CONTROL_PLANE_RETRY_RESULT_SCHEMA.to_string(),
                                    data: {
                                        let data = serde_json::json!({
                                            "record": retry.record,
                                            "runnable": retry.run,
                                            "created": retry.created,
                                        });
                                        // A live retry with an execution fence
                                        // is scheduled by the local daemon.
                                        if !retry.record.state().is_terminal()
                                            && retry.record.execution_scheduling().is_some()
                                        {
                                            with_scheduling_blocker(data)
                                        } else {
                                            data
                                        }
                                    },
                                },
                                cook_retry.then(|| {
                                    if retry.record.state().is_terminal() {
                                        "Retry cannot run: its reservation is terminal.".to_string()
                                    } else {
                                        "Retry accepted; execution is pending.".to_string()
                                    }
                                }),
                            )
                        }
                        Err(error) => (
                            ControlPlaneActionOutcome::Failed,
                            project_in_store(&self.lookup.store, &record)?,
                            ControlPlaneActionPayload::empty(),
                            Some(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND)),
                        ),
                    }
                }
            }
        };
        if request.action == ControlPlaneAction::Cancel {
            if let Some((active, errors)) = cascade {
                let mut receipt =
                    serde_json::from_value::<ControlPlaneCancelResult>(result.data.clone())
                        .unwrap_or_else(|_| {
                            cancel_result_for_record(&record, Duration::ZERO, 0, message.clone())
                        });
                receipt.cook_id = Some(requested_id.to_string());
                receipt.cook_stopped = Some(true);
                receipt.cascaded_attempts = active
                    .into_iter()
                    .map(|attempt| attempt.observe(self, &errors, cancel_deadline))
                    .collect();
                if receipt
                    .cascaded_attempts
                    .iter()
                    .any(|attempt| !attempt.pending.is_empty())
                    || !errors.is_empty()
                {
                    receipt.disposition = ControlPlaneCancelDisposition::Requested;
                    receipt.terminal = false;
                }
                let mut summary = if receipt.terminal {
                    format!("cancelled cook {requested_id} (mission fenced; existing candidates preserved)")
                } else {
                    format!("cancellation requested for Cook {requested_id} (mission fenced)")
                };
                for attempt in &receipt.cascaded_attempts {
                    use std::fmt::Write;
                    let verb = if attempt.pending.is_empty() {
                        if attempt.state == "cancelled" {
                            "stopped"
                        } else {
                            "settled"
                        }
                    } else {
                        "not confirmed stopped"
                    };
                    let _ = write!(
                        summary,
                        "; {verb} {} (phase {}, runner {} job {})",
                        attempt.run_id,
                        attempt.phase.as_deref().unwrap_or("unknown"),
                        attempt.runner_id.as_deref().unwrap_or("none"),
                        attempt.runner_job_id.as_deref().unwrap_or("none")
                    );
                    for pending in &attempt.pending {
                        let _ = write!(summary, ": {pending}");
                    }
                }
                if !receipt.terminal {
                    if let Some(detail) = &message {
                        summary.push_str("; ");
                        summary.push_str(detail);
                    }
                }
                result = cancel_result_payload(receipt);
                message = Some(summary);
            } else if let Some(cook_id) = record.metadata["cook_id"]
                .as_str()
                .filter(|id| *id != record.run_id)
            {
                let stopped = cook_cancellation_fence(&self.lookup.store, &record).is_some();
                let current = self
                    .lookup
                    .store
                    .read_record(&record.run_id)
                    .map_err(map_lifecycle_error)?;
                let pending =
                    crate::agent_task_lifecycle::stop_owned_gate_jobs(&self.lookup.store, &current);
                let scope = if stopped {
                    "Cook is already stopped; no retry"
                } else {
                    "Cook is not stopped; operator cancellation does not automatically retry this attempt"
                };
                message = Some(format!(
                    "{}; Cook {cook_id}: {scope}",
                    message.as_deref().unwrap_or("attempt cancellation")
                ));
                if let Ok(mut receipt) =
                    serde_json::from_value::<ControlPlaneCancelResult>(result.data.clone())
                {
                    receipt.cook_id = Some(cook_id.into());
                    receipt.cook_stopped = Some(stopped);
                    if !pending.is_empty() {
                        let detail = pending.join("; ");
                        message = message.map(|message| format!("{message}; {detail}"));
                        receipt.observation_error = Some(detail);
                        receipt.disposition = ControlPlaneCancelDisposition::Requested;
                        receipt.terminal = false;
                    }
                    result = cancel_result_payload(receipt);
                }
            }
        }
        let result = ControlPlaneActionAcknowledgement {
            schema: CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA.to_string(),
            acknowledgement,
            run: RunId::new(&record.run_id)
                .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
            action: request.action,
            idempotency_key: request.idempotency_key.clone(),
            actor: request.actor.clone(),
            accepted_at,
            completed_at: now_timestamp(),
            outcome,
            resource,
            result,
            message,
        };
        // A lease starved of renewals while the action ran still records this
        // owner's finished result instead of failing the step (#19556).
        let result = observation
            .terminalize_finished_control_plane_effect(
                &request.effect_id,
                lease.lease_fence,
                &ControlPlaneEffectTerminal {
                    schema: CONTROL_PLANE_EFFECT_TERMINAL_SCHEMA.to_string(),
                    completed_at: result.completed_at.clone(),
                    acknowledgement: result.clone(),
                    audit: ControlPlaneEffectAudit {
                        schema: CONTROL_PLANE_EFFECT_AUDIT_SCHEMA.to_string(),
                        observed_at: now_timestamp(),
                        evidence: serde_json::json!({
                            "recovery_disposition": "terminal_acknowledgement_persisted",
                            "operation_key": operation_key,
                        }),
                    },
                },
            )
            .map_err(map_lifecycle_error)?
            .terminal
            .ok_or_else(|| {
                ControlPlaneError::unavailable("terminal action effect has no acknowledgement")
            })?
            .acknowledgement;
        ensure_action_events_in_store(
            &self.lookup.store,
            &record,
            request,
            &operation_key,
            &result,
        )?;
        Ok(result)
    }
    fn continue_run<R>(
        &self,
        requested_id: &RunId,
        request: &ControlPlaneActionRequest,
        record: &AgentTaskRunRecord,
        resolved: &str,
        resume: R,
    ) -> Result<
        (
            ControlPlaneActionOutcome,
            ControlPlaneRun,
            ControlPlaneActionPayload,
            Option<String>,
        ),
        ControlPlaneError,
    >
    where
        R: FnOnce(
            &str,
            &ControlPlaneActionRequest,
        ) -> homeboy_core::Result<
            crate::agent_task_service::AgentTaskRunResult<
                crate::agent_task_schedule::AgentTaskAggregate,
            >,
        >,
    {
        // Terminal runner-backed runs reproject durable evidence, which is
        // idempotent; every other continuation honours run eligibility.
        let terminal_reprojection = record.state().is_terminal()
            && record.runner_id().is_some()
            && record.runner_job_id().is_some();
        if !terminal_reprojection {
            let fenced = cook_cancellation_fence(&self.lookup.store, record).is_some();
            if let Some(reason) =
                eligibility_unavailability(record, ControlPlaneAction::Recover, fenced)
            {
                return Ok((
                    ControlPlaneActionOutcome::Failed,
                    project_in_store(&self.lookup.store, record)?,
                    ControlPlaneActionPayload::empty(),
                    Some(reason),
                ));
            }
        }
        Ok(if let Some(admission) = record.unmaterialized_admission() {
            if record.state().is_terminal() {
                let terminal_error = record
                    .cancellation_reason()
                    .or_else(|| {
                        record
                            .detached_handoff()
                            .and_then(crate::agent_task_lifecycle::DetachedHandoff::reason)
                    })
                    .map(str::to_string);
                (
                    ControlPlaneActionOutcome::AlreadySatisfied,
                    project_in_store(&self.lookup.store, &record)?,
                    ControlPlaneActionPayload {
                        schema: "homeboy/unmaterialized-cook-resume/v1".to_string(),
                        data: serde_json::json!({
                            "schema": "homeboy/unmaterialized-cook-resume/v1",
                            "status": admission.state.as_str(),
                            "run_id": record.run_id,
                            "idempotent": true,
                            "terminal": true,
                            "terminal_state": record.state(),
                            "error": terminal_error,
                        }),
                    },
                    None,
                )
            } else {
                let resumed = (|| -> homeboy_core::Result<_> {
                    let rearmed = crate::agent_task_lifecycle::rearm_unmaterialized_cook_admission(
                        requested_id.as_str(),
                    )?;
                    let reconciliation = scheduling_reconciliation(&rearmed);
                    let current = self.lookup.store.read_record(&resolved)?;
                    Ok((current, reconciliation))
                })();
                match resumed {
                    Ok((current, reconciliation)) => {
                        // The re-armed admission waits on the local
                        // controller daemon's scheduling.
                        let data = with_scheduling_blocker(serde_json::json!({
                            "schema": "homeboy/unmaterialized-cook-resume/v1",
                            "status": current
                                .unmaterialized_admission()
                                .map(|admission| admission.state.as_str()),
                            "run_id": requested_id,
                            "idempotent": true,
                            "reconciliation": reconciliation,
                            "execution_step_wait": crate::agent_task_service::execution_step_wait(&current),
                        }));
                        (
                            ControlPlaneActionOutcome::Succeeded,
                            project_in_store(&self.lookup.store, &current)?,
                            ControlPlaneActionPayload {
                                schema: "homeboy/unmaterialized-cook-resume/v1".to_string(),
                                data,
                            },
                            None,
                        )
                    }
                    Err(error) => (
                        ControlPlaneActionOutcome::Failed,
                        project_in_store(&self.lookup.store, &record)?,
                        ControlPlaneActionPayload::empty(),
                        Some(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND)),
                    ),
                }
            }
        } else {
            let needs_transport_recovery =
                crate::agent_task_service::terminal_transport_recovery_required(
                    requested_id.as_str(),
                );
            let terminal_projection_recovery = record.state().is_terminal()
                && record.runner_id().is_some()
                && record.runner_job_id().is_some();
            // A terminal runner-backed CandidateRecoverable record
            // holds an unpromoted candidate. Re-reading its terminal
            // evidence cannot verify or promote anything: the cook
            // continuation owns that recovery. Name the cause instead
            // of exiting 1 silently (#15668).
            let candidate_recoverable_continuation = terminal_projection_recovery
                && record.state() == RunExecutionState::CandidateRecoverable;
            let resumed = (|| -> homeboy_core::Result<_> {
                if terminal_projection_recovery {
                    crate::agent_task_service::reconcile_terminal_artifact_projection(&resolved)?;
                    let result = crate::agent_task_service::terminal_run_result(&resolved)?
                        .ok_or_else(|| {
                            homeboy_core::Error::internal_unexpected(
                                "terminal transport recovery has no terminal result",
                            )
                        })?;
                    let current = self.lookup.store.read_record(&resolved)?;
                    return Ok((result, current));
                }
                if needs_transport_recovery {
                    crate::agent_task_service::recover_terminal_transport_proxy_evidence(
                        requested_id.as_str(),
                    )?;
                }
                let result = resume(&resolved, request)?;
                if needs_transport_recovery {
                    crate::agent_task_service::reconcile_terminal_artifact_projection(
                        requested_id.as_str(),
                    )?;
                }
                let current = self.lookup.store.read_record(&resolved)?;
                Ok((result, current))
            })();
            match resumed {
                        Ok((_, current)) if candidate_recoverable_continuation => (
                            ControlPlaneActionOutcome::Failed,
                            project_in_store(&self.lookup.store, &current)?,
                            ControlPlaneActionPayload::empty(),
                            Some(redacted_bounded(
                                &format!(
                                    "run is candidate_recoverable holding an unpromoted candidate; resume only re-reads terminal evidence and cannot verify it: recover the cook with `homeboy agent-task recover {}`",
                                    record.metadata["cook_id"]
                                        .as_str()
                                        .unwrap_or(record.run_id.as_str())
                                ),
                                MESSAGE_BOUND,
                            )),
                        ),
                        Ok((result, current)) => (
                            if record.state().is_terminal() {
                                ControlPlaneActionOutcome::AlreadySatisfied
                            } else {
                                ControlPlaneActionOutcome::Succeeded
                            },
                            project_in_store(&self.lookup.store, &current)?,
                            ControlPlaneActionPayload {
                                schema: CONTROL_PLANE_RESUME_RESULT_SCHEMA.to_string(),
                                data: serde_json::json!({
                                    "aggregate": result.value,
                                    "exit_code": result.exit_code,
                                }),
                            },
                            None,
                        ),
                        Err(error) => (
                            ControlPlaneActionOutcome::Failed,
                            project_in_store(&self.lookup.store, &record)?,
                            ControlPlaneActionPayload::empty(),
                            Some(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND)),
                        ),
                    }
        })
    }
}

fn retry_action_run_id(
    record: &AgentTaskRunRecord,
    request: &ControlPlaneActionRequest,
    parameters: &ControlPlaneRetryParameters,
) -> String {
    parameters.new_run_id.clone().unwrap_or_else(|| {
        let identity = uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            format!("{}:retry:{}", record.run_id, request.idempotency_key).as_bytes(),
        );
        format!("retry-{identity}")
    })
}

fn agent_task_admission_fence(
    projection: &homeboy_core::observation::ControlPlaneResourceProjection,
    run: Option<&homeboy_core::observation::RunRecord>,
    action: ControlPlaneAction,
    fenced: bool,
) -> homeboy_core::Result<ControlPlaneActionFence> {
    let reason = match run {
        Some(run) => action_unavailability(
            &crate::agent_task_lifecycle::snapshot_from_run(run)?,
            action,
            fenced,
        ),
        None => Some("canonical control-plane resource not found".to_string()),
    };
    Ok(ControlPlaneActionFence {
        schema: CONTROL_PLANE_ACTION_FENCE_SCHEMA.to_string(),
        resource_updated_at: projection.version.clone(),
        eligible: reason.is_none(),
        reason,
    })
}

/// Project a record through its Cook index's mission fence.
pub(crate) fn project_in_store(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Result<ControlPlaneRun, ControlPlaneError> {
    let fence = cook_cancellation_fence(store, record);
    project_record(record, None, fence.as_ref())
}

/// Only a Cook ID closes the mission, and closing it keeps every candidate.
/// Only an exact attempt cancellation retires that attempt's candidate.
fn prepare_targeted_cancellation(
    store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    requested_id: &str,
    record: &AgentTaskRunRecord,
    actor: &str,
    reason: Option<&str>,
) -> homeboy_core::error::Result<()> {
    if store.cook_index_exists(requested_id) {
        crate::agent_task_lifecycle::persist_cook_cancellation_fence(
            store,
            requested_id,
            actor,
            reason,
        )?;
        return Ok(());
    }
    if requested_id != record.run_id {
        return Ok(());
    }
    crate::agent_task_lifecycle::request_cook_continuation_cancel(store, &record.run_id)?;
    // Retire the candidate once no continuation worker still owns it: a
    // terminated claimant leaves nothing to finish the cancel later (#19810).
    let current = store.read_record(&record.run_id)?;
    if current.state() == homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable
        && !current
            .cook_continuation_work()
            .is_some_and(|work| work.live_claim())
    {
        crate::agent_task_lifecycle::cancel_run_in_store(store, &record.run_id, reason)?;
    }
    Ok(())
}

/// The read projection is advisory, but an unavailable action must still be
/// rejected by the mutation service. This check is deliberately after the
/// idempotency claim: a failed request gets one durable terminal receipt rather
/// than an orphaned in-progress claim or a second caller-specific result.
fn action_unavailability(
    record: &AgentTaskRunRecord,
    action: ControlPlaneAction,
    fenced: bool,
) -> Option<String> {
    // These actions have explicit idempotent terminal dispositions below.
    if matches!(
        action,
        ControlPlaneAction::Recover | ControlPlaneAction::Cancel | ControlPlaneAction::Reconcile
    ) {
        return None;
    }
    eligibility_unavailability(record, action, fenced)
}

/// The lifecycle eligibility verdict for `action`: a fenced mission refuses
/// every action except reaching a candidate it preserved; otherwise the run's
/// eligibility report decides.
fn eligibility_unavailability(
    record: &AgentTaskRunRecord,
    action: ControlPlaneAction,
    fenced: bool,
) -> Option<String> {
    if fenced
        && !crate::agent_task_lifecycle::CookRunState::of(record)
            .with_cook_index_fence(true)
            .allows(ControlPlaneAction::Recover)
    {
        return Some("Cook mission is cancelled; no new attempts are admitted".into());
    }
    let report = lifecycle_action_eligibility_fenced(record, None, fenced);
    let eligibility = report
        .actions
        .into_iter()
        .find(|entry| entry.action == action)?;
    (eligibility.availability == ControlPlaneActionAvailability::Unavailable)
        .then_some(eligibility.reason)
}

fn recover_interrupted_action_acknowledgement(
    store: &AgentTaskLifecycleStore,
    original: &AgentTaskRunRecord,
    request: &ControlPlaneActionRequest,
    accepted_at: &str,
) -> Result<ControlPlaneActionAcknowledgement, ControlPlaneError> {
    let current = store
        .read_record(&original.run_id)
        .map_err(map_lifecycle_error)?;
    let failed = |message: &str| {
        Ok((
            ControlPlaneActionOutcome::Failed,
            project_in_store(store, &current)?,
            ControlPlaneActionPayload::empty(),
            Some(message.to_string()),
        ))
    };
    let (outcome, resource, result, message) = match request.action {
        ControlPlaneAction::Cancel if current.state().is_terminal() => (
            if current.state() == RunExecutionState::Cancelled {
                ControlPlaneActionOutcome::Succeeded
            } else {
                ControlPlaneActionOutcome::AlreadySatisfied
            },
            project_in_store(store, &current)?,
            cancel_result_payload(cancel_result_for_record(
                &current,
                Duration::ZERO,
                0,
                None,
            )),
            Some("recovered from the durable terminal run state".to_string()),
        ),
        ControlPlaneAction::Cancel => failed(
            "cancel was interrupted after acceptance and its external outcome is ambiguous; reconcile the run before issuing a new action",
        )?,
        ControlPlaneAction::Reconcile => failed(
            "reconcile was interrupted after acceptance and its external outcome is ambiguous; inspect current state before issuing a new action",
        )?,
        ControlPlaneAction::PlacementUpdate => failed(
            "placement update was interrupted after acceptance without authoritative completion evidence; no second route change was attempted",
        )?,
        ControlPlaneAction::Retry => {
            let parameters: ControlPlaneRetryParameters =
                serde_json::from_value(request.parameters.data.clone()).map_err(|error| {
                    ControlPlaneError::invalid_argument(format!("retry parameters: {error}"))
                })?;
            let retry_run_id = retry_action_run_id(original, request, &parameters);
            if store
                .record_exists(&retry_run_id)
                .map_err(map_lifecycle_error)?
            {
                let successor = store
                    .read_record(&retry_run_id)
                    .map_err(map_lifecycle_error)?;
                if successor.retry_of() == Some(original.run_id.as_str()) {
                    (
                        ControlPlaneActionOutcome::AlreadySatisfied,
                        project_in_store(store, &successor)?,
                        ControlPlaneActionPayload {
                            schema: CONTROL_PLANE_RETRY_RESULT_SCHEMA.to_string(),
                            data: serde_json::json!({
                                "record": successor,
                                "runnable": false,
                                "created": false,
                                "recovered": true,
                            }),
                        },
                        Some("recovered from the durable retry successor".to_string()),
                    )
                } else {
                    failed(
                        "retry was interrupted and the deterministic successor identity belongs to different lineage",
                    )?
                }
            } else {
                failed(
                    "retry was interrupted after acceptance without an authoritative durable successor; no second dispatch was attempted",
                )?
            }
        }
        ControlPlaneAction::Recover if current.state().is_terminal() && crate::agent_task_lifecycle::is_unmaterialized_cook_admission(&current) => (
            ControlPlaneActionOutcome::Failed,
            project_in_store(store, &current)?,
            ControlPlaneActionPayload {
                schema: homeboy_control_plane_contract::CONTROL_PLANE_RECOVER_RESULT_SCHEMA.into(),
                data: serde_json::json!({"report": crate::agent_task_service::ensure_recover_failure_contract(serde_json::json!({"run_id": current.run_id, "terminal": true, "terminal_state": current.state(), "recovered": true, "failure": {"code": "agent_task.recover_interrupted", "message": "an earlier recover of this admission-failed Cook was interrupted; its outcome is recorded on the Cook, so no second relaunch was attempted. Re-run recover with a fresh idempotency key to requeue it.", "next_command": format!("homeboy agent-task recover {}", current.run_id)}}), 2, &current.run_id), "exit_code": 2}),
            },
            Some("recovered from the durable terminal admission state".into()),
        ),
        ControlPlaneAction::Recover if current.state().is_terminal() => {
            match crate::agent_task_lifecycle::read_aggregate_in_store(store, &current.run_id) {
                Ok(aggregate) => {
                    let exit_code = crate::agent_task_service::aggregate_exit_code(&aggregate);
                    let aggregate =
                        crate::agent_task_artifacts::reviewer_facing_aggregate(&aggregate);
                    (
                        if exit_code == 0 { ControlPlaneActionOutcome::Succeeded } else { ControlPlaneActionOutcome::Failed },
                        project_in_store(store, &current)?,
                        ControlPlaneActionPayload {
                            schema: homeboy_control_plane_contract::CONTROL_PLANE_RECOVER_RESULT_SCHEMA.to_string(),
                            data: serde_json::json!({"report": aggregate, "exit_code": exit_code}),
                        },
                        Some("recovered from the durable terminal aggregate".to_string()),
                    )
                }
                Err(_) => failed(
                    "recover was interrupted and the terminal run has no authoritative aggregate; no second execution was attempted",
                )?,
            }
        }
        ControlPlaneAction::Recover => failed(
            "recover was interrupted after acceptance without authoritative terminal evidence; no second execution was attempted",
        )?,
    };

    Ok(ControlPlaneActionAcknowledgement {
        schema: CONTROL_PLANE_ACTION_ACKNOWLEDGEMENT_SCHEMA.to_string(),
        acknowledgement: format!(
            "{}:action:{}:{}",
            original.run_id,
            action_name(request.action),
            request.idempotency_key
        ),
        run: RunId::new(&original.run_id)
            .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
        action: request.action,
        idempotency_key: request.idempotency_key.clone(),
        actor: request.actor.clone(),
        accepted_at: accepted_at.to_string(),
        completed_at: now_timestamp(),
        outcome,
        resource,
        result,
        message,
    })
}

/// Action receipts live in migration 19, separate from the lifecycle record
/// that owns effect claims. The accepted receipt is committed before the effect;
/// the terminal receipt is retried from the immutable acknowledgement. A crash
/// after an external effect but before `complete_cook_operation_in_store` still
/// has the operation-claim recovery semantics documented by `operation_claims`;
/// filesystem projections and SQLite cannot form one atomic transaction.
fn ensure_action_events_in_store(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    request: &ControlPlaneActionRequest,
    operation_key: &str,
    acknowledgement: &ControlPlaneActionAcknowledgement,
) -> Result<(), ControlPlaneError> {
    if !action_event_receipt_exists(store, record, operation_key, "action.accepted")? {
        append_action_event_in_store(
            store,
            record,
            request,
            operation_key,
            "action.accepted",
            &acknowledgement.accepted_at,
            serde_json::json!({
                "operation_digest": action_operation_digest(operation_key),
                "action": acknowledgement.action,
                "acknowledgement": acknowledgement.acknowledgement,
                "actor": acknowledgement.actor,
                "expected_updated_at": request.expected_updated_at,
                "confirmed": request.confirmed,
                "parameters": request.parameters,
            }),
        )?;
    }
    let kind = match acknowledgement.outcome {
        ControlPlaneActionOutcome::AcceptedPending => "action.accepted",
        ControlPlaneActionOutcome::Succeeded => "action.succeeded",
        ControlPlaneActionOutcome::AlreadySatisfied => "action.already_satisfied",
        ControlPlaneActionOutcome::Failed => "action.failed",
    };
    if !action_event_receipt_exists(store, record, operation_key, kind)? {
        append_action_event_in_store(
            store,
            record,
            request,
            operation_key,
            kind,
            &acknowledgement.completed_at,
            serde_json::json!({
                "operation_digest": action_operation_digest(operation_key),
                "action": acknowledgement.action,
                "acknowledgement": acknowledgement.acknowledgement,
                "actor": acknowledgement.actor,
                "outcome": acknowledgement.outcome,
                "resource_state": acknowledgement.resource.state,
                "resource_updated_at": acknowledgement.resource.updated_at,
                "message": acknowledgement.message,
            }),
        )?;
    }
    Ok(())
}

fn action_event_receipt_exists(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    operation_key: &str,
    kind: &str,
) -> Result<bool, ControlPlaneError> {
    let run = RunId::new(&record.run_id)
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?;
    let digest = homeboy_engine_primitives::content_hash::sha256_hex(
        action_event_idempotency_key(operation_key, kind).as_bytes(),
    );
    store
        .open_observation_initialized()
        .and_then(|observation| observation.control_plane_event_receipt_exists(&run, &digest))
        .map_err(map_lifecycle_error)
}

fn append_action_event_in_store(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    request: &ControlPlaneActionRequest,
    operation_key: &str,
    kind: &str,
    occurred_at: &str,
    data: Value,
) -> Result<(), ControlPlaneError> {
    append_event_in_store(
        store,
        &RunId::new(&record.run_id)
            .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
        &ControlPlaneEventAppendRequest {
            schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
            idempotency_key: action_event_idempotency_key(operation_key, kind),
            actor: request.actor.clone(),
            kind: kind.to_string(),
            source: ControlPlaneEventSource {
                component: "control-plane".to_string(),
                instance: None,
            },
            occurred_at: Some(occurred_at.to_string()),
            task: None,
            attempt: None,
            execution: None,
            data,
            artifacts: Vec::new(),
            evidence: Vec::new(),
        },
    )
    .map(|_| ())
}

pub(crate) fn action_event_idempotency_key(operation_key: &str, kind: &str) -> String {
    format!(
        "{INTERNAL_ACTION_EVENT_KEY_PREFIX}{kind}:{}",
        action_operation_digest(operation_key)
    )
}

pub(crate) fn progress_event_idempotency_key(kind: &str, identity: &str) -> String {
    format!(
        "{INTERNAL_PROGRESS_EVENT_KEY_PREFIX}{kind}:{}",
        homeboy_engine_primitives::content_hash::sha256_hex(identity.as_bytes())
    )
}

pub(crate) fn prepare_control_plane_event_append(
    run: &RunId,
    record: &AgentTaskRunRecord,
    request: &ControlPlaneEventAppendRequest,
) -> Result<homeboy_core::observation::PreparedControlPlaneEventAppend, ControlPlaneError> {
    request.validate()?;
    let mut request = request.clone();
    request.actor = redacted_bounded(&request.actor, 256);
    request.kind = redacted_bounded(&request.kind, 128);
    request.source.component = redacted_bounded(&request.source.component, 128);
    request.source.instance = request
        .source
        .instance
        .as_deref()
        .and_then(|value| nonempty_redacted_bounded(value, 256));
    normalize_event_references(&mut request.artifacts)?;
    normalize_event_references(&mut request.evidence)?;
    request.data = homeboy_core::redaction::redact_json(&request.data);
    if !request
        .idempotency_key
        .starts_with(INTERNAL_PROGRESS_EVENT_KEY_PREFIX)
    {
        validate_event_scope(record, &request)?;
    }
    let idempotency_digest =
        homeboy_engine_primitives::content_hash::sha256_hex(request.idempotency_key.as_bytes());
    let request_digest = homeboy_engine_primitives::content_hash::sha256_hex(
        &serde_json::to_vec(&request)
            .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
    );
    Ok(homeboy_core::observation::PreparedControlPlaneEventAppend {
        run: run.clone(),
        request,
        idempotency_digest,
        request_digest,
    })
}

fn validate_external_event_append_request(
    request: &ControlPlaneEventAppendRequest,
) -> Result<(), ControlPlaneError> {
    if request
        .idempotency_key
        .starts_with(INTERNAL_ACTION_EVENT_KEY_PREFIX)
        || request
            .idempotency_key
            .starts_with(INTERNAL_PROGRESS_EVENT_KEY_PREFIX)
        || request.kind.starts_with("action.")
        || request.source.component == "control-plane"
    {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane action event identities are reserved for the controller",
        ));
    }
    Ok(())
}

fn action_operation_digest(operation_key: &str) -> String {
    homeboy_engine_primitives::content_hash::sha256_hex(operation_key.as_bytes())
}

fn review_cook_contract(
    recipe: &crate::agent_task_service::AgentTaskCookRecipe,
) -> Result<(&str, &Value), ControlPlaneError> {
    let base = recipe
        .finalization
        .get("base")
        .and_then(Value::as_str)
        .filter(|base| !base.trim().is_empty())
        .ok_or_else(|| {
            ControlPlaneError::invalid_argument(
                "durable Cook recipe is missing its declared promotion base",
            )
        })?;
    Ok((base, &recipe.gate_policy))
}

fn review_failure_reasons(
    aggregate: &crate::agent_task_schedule::AgentTaskAggregate,
) -> Vec<Value> {
    let mut diagnostics = Vec::new();
    for outcome in aggregate.outcomes.iter().filter(|outcome| {
        matches!(
            outcome.status,
            crate::agent_task::AgentTaskOutcomeStatus::Failed
                | crate::agent_task::AgentTaskOutcomeStatus::ProviderError
                | crate::agent_task::AgentTaskOutcomeStatus::Timeout
                | crate::agent_task::AgentTaskOutcomeStatus::UnableToRemediate
                | crate::agent_task::AgentTaskOutcomeStatus::Cancelled
        )
    }) {
        for diagnostic in &outcome.diagnostics {
            diagnostics.push(serde_json::json!({
                "task_id": outcome.task_id,
                "class": redacted_bounded(&diagnostic.class, STATE_BOUND),
                "message": redacted_bounded(&diagnostic.message, MESSAGE_BOUND),
                "source": "diagnostics",
            }));
        }
        collect_nested_diagnostics(&outcome.outputs, &outcome.task_id, &mut diagnostics);
        collect_nested_diagnostics(&outcome.metadata, &outcome.task_id, &mut diagnostics);
    }
    diagnostics.sort_by_key(|diagnostic| {
        let class = diagnostic["class"].as_str().unwrap_or_default();
        let priority = if class.contains("validation") || class.contains("fatal") {
            0
        } else if class.contains("registration") || class.contains("missing") {
            1
        } else {
            2
        };
        (
            priority,
            class.to_string(),
            diagnostic["message"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    });
    let mut seen = std::collections::BTreeSet::new();
    diagnostics
        .into_iter()
        .filter(|diagnostic| {
            seen.insert((
                diagnostic["class"].as_str().unwrap_or_default().to_string(),
                diagnostic["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            ))
        })
        .take(8)
        .collect()
}

fn collect_nested_diagnostics(value: &Value, task_id: &str, diagnostics: &mut Vec<Value>) {
    match value {
        Value::Object(object) => {
            if let Some(items) = object.get("diagnostics").and_then(Value::as_array) {
                for item in items {
                    if let (Some(class), Some(message)) = (
                        item.get("class").and_then(Value::as_str),
                        item.get("message").and_then(Value::as_str),
                    ) {
                        diagnostics.push(serde_json::json!({
                            "task_id": task_id,
                            "class": redacted_bounded(class, STATE_BOUND),
                            "message": redacted_bounded(message, MESSAGE_BOUND),
                            "source": "nested_diagnostics",
                        }));
                    }
                }
            }
            for nested in object.values() {
                collect_nested_diagnostics(nested, task_id, diagnostics);
            }
        }
        Value::Array(values) => {
            for nested in values {
                collect_nested_diagnostics(nested, task_id, diagnostics);
            }
        }
        _ => {}
    }
}

fn review_execution_states(
    aggregate: Option<&crate::agent_task_schedule::AgentTaskAggregate>,
    review: Option<&crate::agent_task_aggregate::AgentTaskAggregateReport>,
    canonical_candidate: &Value,
    delivery: Option<&CookDelivery>,
    resource: &ControlPlaneRun,
) -> Value {
    let candidate_state = canonical_candidate["state"]
        .as_str()
        .unwrap_or("not_available");
    let candidate_tasks = review
        .map(|review| {
            review
                .tasks
                .iter()
                .map(|task| {
                    let reason_code = if task.status
                        == crate::agent_task::AgentTaskOutcomeStatus::NoOp
                    {
                        "no_changes_produced"
                    } else {
                        match task.decision {
                            crate::agent_task_aggregate::AgentTaskReconciliationDecision::NoOp => {
                                "no_changes_produced"
                            }
                            crate::agent_task_aggregate::AgentTaskReconciliationDecision::ApplyCandidate => {
                                candidate_state
                            }
                            crate::agent_task_aggregate::AgentTaskReconciliationDecision::RetryCandidate => {
                                "provider_retry_required"
                            }
                            crate::agent_task_aggregate::AgentTaskReconciliationDecision::IssueReportCandidate => {
                                "issue_report_required"
                            }
                            crate::agent_task_aggregate::AgentTaskReconciliationDecision::ReviewCandidate => {
                                "review_required"
                            }
                        }
                    };
                    serde_json::json!({ "task_id": task.task_id, "state": task.decision, "reason_code": reason_code })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let candidate = delivery.and_then(|delivery| delivery.candidate.as_ref());
    let promotion = candidate.map(|candidate| candidate.promotion);
    let promotion_state = promotion.map_or("not_attempted".to_string(), promotion_label);
    let target_applied = candidate.is_some_and(|candidate| candidate.target_applied);
    let pending = promotion == Some(AgentTaskPromotionStatus::VerificationPending);
    let gates = delivery.map_or(&[][..], |delivery| delivery.gates.as_slice());
    // An existing candidate verified in place (#13144) runs its gates without
    // applying a new patch: its recorded gates are the gate truth.
    let verified_in_place =
        promotion == Some(AgentTaskPromotionStatus::VerifiedNoChanges) && !gates.is_empty();
    let gate_state = if !target_applied && !verified_in_place {
        "not_run"
    } else {
        match promotion {
            Some(status) if status.gate_failed() => "failed",
            Some(AgentTaskPromotionStatus::VerificationPending) => "pending",
            Some(
                AgentTaskPromotionStatus::Applied | AgentTaskPromotionStatus::VerifiedNoChanges,
            ) => "passed",
            _ => "not_run",
        }
    };
    let publication = delivery.and_then(|delivery| delivery.publication.as_ref());
    let finalized = publication.is_some_and(|publication| publication.published);
    let finalization_state = publication
        .map(|publication| match publication.status.as_str() {
            _ if publication.published => "completed",
            "review_ready" | "draft_published" | "succeeded_partial" | "completed" => "unknown",
            "failed" | "finalization_failed" => "finalization_failed",
            "pending" | "finalization_pending" => "finalization_pending",
            other => other,
        })
        .unwrap_or("not_attempted");
    serde_json::json!({
        "schema": "homeboy/agent-task-execution-states/v1",
        "provider": aggregate.map(|aggregate| aggregate.outcomes.iter().map(|outcome| {
            let failed = matches!(outcome.status, crate::agent_task::AgentTaskOutcomeStatus::Failed | crate::agent_task::AgentTaskOutcomeStatus::ProviderError | crate::agent_task::AgentTaskOutcomeStatus::Timeout | crate::agent_task::AgentTaskOutcomeStatus::UnableToRemediate | crate::agent_task::AgentTaskOutcomeStatus::Cancelled);
            serde_json::json!({ "task_id": outcome.task_id, "state": if failed { "failed" } else { "succeeded" }, "outcome_status": outcome.status, "failure_classification": outcome.failure_classification })
        }).collect::<Vec<_>>()).unwrap_or_default(),
        "candidate": { "state": candidate_state, "tasks": candidate_tasks },
        "gate": { "state": gate_state },
        "promotion": {
            "state": promotion_state,
            "patch_promoted": target_applied,
            "verified": target_applied && promotion == Some(AgentTaskPromotionStatus::Applied),
            "verification_phase": match (pending, target_applied) {
                (true, true) => "post_apply",
                (true, false) => "pre_apply",
                (false, _) => "not_pending",
            },
            "target": {
                "state": if target_applied { "applied" } else if candidate.is_some() { "not_applied" } else { "not_declared" },
                "worktree": delivery
                    .and_then(|delivery| delivery.destination.as_ref())
                    .and_then(|destination| destination.worktree.as_deref()),
                "candidate_fingerprint_matches": target_applied,
            },
        },
        "finalization": { "state": finalization_state, "finalized": finalized },
        "publication": resource.publication,
    })
}

/// Measure the recorded commits, not the current index or working tree. A
/// collected checkout or pruned object leaves the metrics unknown, not zero.
fn review_candidate_diff(
    record: &AgentTaskRunRecord,
    delivery: Option<&CookDelivery>,
    promotion: Option<&Value>,
    recipe_source: Option<&str>,
) -> Option<Value> {
    let candidate = record
        .candidate
        .as_ref()
        .or_else(|| delivery?.candidate.as_ref()?.candidate.as_ref())?;
    let (base, head) = (&candidate.base_sha, &candidate.candidate_sha);
    let is_oid =
        |sha: &str| matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit());
    let paths = [
        promotion.and_then(|report| report["candidate_repo_path"].as_str()),
        delivery.and_then(|delivery| delivery.destination.as_ref()?.path.as_deref()),
        recipe_source,
        record
            .metadata
            .pointer("/source_checkout/local_path")
            .and_then(Value::as_str),
    ];
    let metrics = paths.into_iter().flatten().find_map(|path| {
        let path = std::path::Path::new(path);
        if !path.is_absolute() || !is_oid(base) || !is_oid(head) {
            return None;
        }
        let diff = |format: &[&str]| {
            let mut args = vec![
                "--no-replace-objects",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
            ];
            args.extend_from_slice(format);
            args.extend([base.as_str(), head.as_str(), "--"]);
            homeboy_core::git::run_git_complete_output_timeout(
                path,
                &args,
                "measure immutable candidate diff",
                std::time::Duration::from_secs(5),
                32 * 1024 * 1024,
            )
            .ok()
            .map(|output| output.stdout)
        };
        let changed = diff(&["--name-only", "-z"])?;
        Some((
            changed.iter().filter(|&&b| b == 0).count(),
            diff(&["--patch"])?.len(),
        ))
    });
    Some(serde_json::json!({
        "base_sha": base,
        "candidate_sha": head,
        "changed_files": metrics.map(|(files, _)| files),
        "diff_bytes": metrics.map(|(_, bytes)| bytes),
    }))
}

fn review_canonical_candidate(
    delivery: Option<&CookDelivery>,
    review: Option<&crate::agent_task_aggregate::AgentTaskAggregateReport>,
    resource: &ControlPlaneRun,
) -> Value {
    let candidate = delivery.and_then(|delivery| delivery.candidate.as_ref());
    let target_applied = candidate.is_some_and(|candidate| candidate.target_applied);
    let verified = target_applied
        && candidate.map(|candidate| candidate.promotion)
            == Some(AgentTaskPromotionStatus::Applied);
    let finalized = delivery
        .and_then(|delivery| delivery.publication.as_ref())
        .is_some_and(|publication| publication.published);
    let retained = candidate.is_some_and(|candidate| {
        matches!(
            candidate.promotion,
            AgentTaskPromotionStatus::Applied
                | AgentTaskPromotionStatus::Gate(GateVerdict::GateFailed)
                | AgentTaskPromotionStatus::VerificationPending
        ) && candidate.candidate.is_some()
    });
    let state = if finalized {
        "finalized"
    } else if retained {
        "apply_ready"
    } else if review.is_some_and(|review| review.summary.apply_candidates > 0) {
        "patch_available"
    } else if review.is_some_and(|review| {
        !review.tasks.is_empty()
            && review
                .tasks
                .iter()
                .all(|task| task.status == crate::agent_task::AgentTaskOutcomeStatus::NoOp)
    }) {
        "no_changes_produced"
    } else {
        resource
            .candidate
            .as_ref()
            .map(|candidate| candidate.state.as_str())
            .unwrap_or("not_available")
    };
    serde_json::json!({
        "schema": "homeboy/agent-task-candidate/v1",
        "state": state,
        "id": resource.candidate.as_ref().and_then(|candidate| candidate.id.as_deref()),
        "target_applied": target_applied,
        "verified": verified,
        "finalized": finalized,
        "candidate": candidate.and_then(|candidate| candidate.candidate.as_ref()),
    })
}

/// The persisted spelling of a promotion status, which is also its
/// control-plane state label.
fn promotion_label(status: AgentTaskPromotionStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn review_next_actions(
    record: &AgentTaskRunRecord,
    review: Option<&crate::agent_task_aggregate::AgentTaskAggregateReport>,
    has_target: bool,
    recovery: Option<&ControlPlaneRecovery>,
) -> Vec<String> {
    if record.state() == RunExecutionState::Queued {
        return vec![
            "run this queued durable task with `homeboy agent-task run <run-id>`".to_string(),
        ];
    }
    if record.state() == RunExecutionState::Running {
        return vec!["inspect progress with `homeboy agent-task status <run-id>` and `homeboy runs logs <run-id>`".to_string()];
    }
    // The projected single recovery step outranks aggregate-derived actions:
    // it is what `agent-task recover` performs for this state (#15925, #16181).
    if let Some(recovery) = recovery {
        return vec![recovery.command.clone()];
    }
    let Some(review) = review else {
        return vec!["terminal run has no aggregate artifact; inspect lifecycle status for finalization errors".to_string()];
    };
    let mut actions = Vec::new();
    if review.summary.apply_candidates > 0 {
        actions.push(if has_target {
            "review `promotion_candidates` and run the generated promotion command".to_string()
        } else {
            format!(
                "rerun review with `homeboy agent-task review {} --to-worktree <managed-worktree>`",
                record.run_id
            )
        });
    }
    if review.summary.retry_candidates > 0 {
        actions.push(format!("retry provider-error or timeout candidates after fixing executor/preflight issues with `homeboy agent-task retry {} --run`", record.run_id));
        actions.push(format!("rerun the persisted plan through Lab with `homeboy --runner <runner-id> agent-task run-plan --plan @{} --record-run-id <new-run-id>`", record.plan_path));
    }
    if review.summary.issue_report_candidates > 0 {
        actions.push(
            "open or update the tracker with `issue_report_candidates` diagnostics and evidence"
                .to_string(),
        );
    }
    if review.summary.review_candidates > 0 {
        actions.push(
            "inspect `review_candidates` before deciding whether to retry, report, or ignore"
                .to_string(),
        );
    }
    if actions.is_empty() {
        actions.push("no promotion, retry, or issue-report candidates were produced; inspect task summaries for no-op completion".to_string());
    }
    actions
}

fn review_record_projection(record: &AgentTaskRunRecord) -> (Value, Vec<Value>) {
    let mut value = serde_json::to_value(record).unwrap_or(Value::Null);
    if let Some(receipt) = value.pointer_mut("/metadata/cook_delivery/artifacts/finalization") {
        crate::agent_task_finalization::render_finalization_report(receipt);
    }
    let Some(metadata) = value.get_mut("metadata").and_then(Value::as_object_mut) else {
        return (value, Vec::new());
    };
    let evidence = [
        "automatic_artifact_retention",
        "automatic_artifact_retention_inaccessible_roots",
    ]
    .into_iter()
    .filter_map(|key| {
        let details = metadata.remove(key)?;
        let count = details
            .get("worktree_count")
            .and_then(Value::as_u64)
            .or_else(|| details.as_array().map(|items| items.len() as u64))
            .or_else(|| details.get("worktrees").and_then(Value::as_array).map(|items| items.len() as u64))
            .unwrap_or(0);
        Some(serde_json::json!({
            "kind": key,
            "count": count,
            "details_omitted": true,
            "ref": format!("homeboy://agent-task/run/{}/status#metadata.{key}", record.run_id),
            "command": format!("homeboy agent-task status {}", record.run_id),
            "export_command": format!("homeboy agent-task status {} --output <path>", record.run_id),
        }))
    })
    .collect();
    (value, evidence)
}

fn bounded_review_evidence(value: Value) -> Value {
    let mut value = homeboy_core::redaction::redact_json(&value);
    redact_private_gate_programs(&mut value);
    let Some(fields) = value.as_object_mut() else {
        return value;
    };
    for field in fields.values_mut() {
        omit_oversized_review_field(field, REVIEW_EVIDENCE_FIELD_BOUND);
    }
    while json_size(&value) > REVIEW_EVIDENCE_BOUND {
        let largest = value.as_object().and_then(|fields| {
            fields
                .iter()
                .filter(|(_, field)| field.get("details_omitted").is_none())
                .max_by_key(|(_, field)| json_size(field))
                .map(|(key, _)| key.clone())
        });
        let Some(largest) = largest else {
            break;
        };
        let fields = value.as_object_mut().expect("review evidence object");
        let size = fields.get(&largest).map(json_size).unwrap_or_default();
        fields.insert(largest, omitted_review_field(size));
    }
    value
}

fn redact_private_gate_programs(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "private_verify" {
                    let count = value.as_array().map(Vec::len).unwrap_or(1);
                    *value = Value::Array(
                        std::iter::repeat_n(Value::String("[private]".to_string()), count)
                            .collect(),
                    );
                } else {
                    redact_private_gate_programs(value);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_private_gate_programs(value);
            }
        }
        _ => {}
    }
}

fn omit_oversized_review_field(value: &mut Value, limit: usize) {
    let size = json_size(value);
    if size > limit {
        *value = omitted_review_field(size);
    }
}

fn omitted_review_field(size_bytes: usize) -> Value {
    serde_json::json!({
        "details_omitted": true,
        "reason": "review_evidence_byte_limit",
        "size_bytes": size_bytes,
    })
}

fn json_size(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .unwrap_or(0)
}

impl OrchestrationService<LifecycleStoreLookup> {
    /// Reconcile an accepted cancellation through the canonical lifecycle owner.
    /// Runner probes stay disabled: cancellation convergence is controller-owned
    /// and a remote runner must not consume this bounded acknowledgement window.
    ///
    /// A finished provider's result is still imported after a cancellation.
    /// Cancelling one attempt leaves it joinable and returns at once; cancelling
    /// the whole Cook (`await_import`) waits for that import, because the Cook
    /// is not stopped until the worker performing it is.
    fn converge_cancellation(
        &self,
        accepted: &AgentTaskRunRecord,
        deadline: Instant,
        await_import: bool,
    ) -> (AgentTaskRunRecord, ControlPlaneCancelResult) {
        let started = Instant::now();
        let mut polls = 0;
        let mut observed = accepted.clone();
        loop {
            match crate::agent_task_lifecycle::reconcile_status_in_store(
                &self.lookup.store,
                &accepted.run_id,
                crate::agent_task_lifecycle::AgentTaskStatusOptions {
                    runner_probe: crate::agent_task_lifecycle::AgentTaskRunnerProbe::Never,
                },
                false,
            ) {
                Ok(status) => {
                    observed = status.record;
                    if observed.state().is_terminal()
                        || (!await_import
                            && observed
                                .cancellation()
                                .and_then(|c| c.deferred_for_terminal_provider.as_ref())
                                .is_some())
                    {
                        return (
                            observed.clone(),
                            cancel_result_for_record(&observed, started.elapsed(), polls, None),
                        );
                    }
                }
                Err(error) => {
                    return (
                        observed.clone(),
                        cancel_result_for_record(
                            &observed,
                            started.elapsed(),
                            polls,
                            Some(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND)),
                        ),
                    );
                }
            }
            if Instant::now() >= deadline {
                return (
                    observed.clone(),
                    cancel_result_for_record(&observed, started.elapsed(), polls, None),
                );
            }
            wait_for_next_cancel_poll();
            polls += 1;
        }
    }
}

#[cfg(test)]
thread_local! {
    static BETWEEN_CANCEL_POLLS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Let the owner of an unsettled run make progress before observing it again.
/// A test makes that progress itself instead of waiting for it.
fn wait_for_next_cancel_poll() {
    #[cfg(test)]
    if let Some(progress) = BETWEEN_CANCEL_POLLS.with(|slot| slot.borrow_mut().take()) {
        return progress();
    }
    std::thread::sleep(CANCEL_TERMINAL_POLL_INTERVAL);
}

struct CancellationAttempt {
    run_id: String,
    phase: Option<String>,
    runner_id: Option<String>,
    runner_job_id: Option<String>,
}

impl CancellationAttempt {
    fn capture(store: &AgentTaskLifecycleStore, record: AgentTaskRunRecord) -> Self {
        let phase =
            crate::agent_task_service::cook_timeline_phase_in_store(store, &record, Utc::now())
                .map(|phase| phase.step)
                .or_else(|| {
                    record
                        .promotion_progress()
                        .map(|progress| progress.phase.as_str())
                        .or_else(|| {
                            record
                                .metadata
                                .pointer("/cook_progress/phase")
                                .and_then(Value::as_str)
                        })
                        .map(str::to_owned)
                });
        let gate_job = record
            .promotion_progress()
            .and_then(|progress| progress.runner_job_id.as_deref())
            .and_then(|id| record.owned_gate_jobs.get_key_value(id))
            .or_else(|| {
                (record.owned_gate_jobs.len() == 1)
                    .then(|| record.owned_gate_jobs.first_key_value())
                    .flatten()
            });
        Self {
            phase,
            runner_id: gate_job
                .map(|(_, job)| job.runner_id.clone())
                .or_else(|| record.runner_id().map(str::to_owned)),
            runner_job_id: gate_job
                .map(|(id, _)| id.clone())
                .or_else(|| record.runner_job_id().map(str::to_owned)),
            run_id: record.run_id,
        }
    }

    fn observe(
        self,
        service: &OrchestrationService<LifecycleStoreLookup>,
        errors: &std::collections::BTreeMap<String, homeboy_core::Error>,
        deadline: Instant,
    ) -> homeboy_control_plane_contract::ControlPlaneCascadedAttempt {
        let mut pending = Vec::new();
        if let Some(error) = errors.get(&self.run_id) {
            pending.push(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND));
        }
        let mut state = String::from("unknown");
        match service.lookup.store.read_record(&self.run_id) {
            Ok(record) => {
                let (mut record, result) = if record.state().is_terminal() || !pending.is_empty() {
                    let result = cancel_result_for_record(&record, Duration::ZERO, 0, None);
                    (record, result)
                } else {
                    service.converge_cancellation(&record, deadline, true)
                };
                state = serde_json::to_value(record.state())
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or(state);
                if !result.terminal {
                    pending.push(
                        result
                            .observation_error
                            .unwrap_or_else(|| "attempt is still active".into()),
                    );
                } else if pending.is_empty() {
                    // An attempt that settled during this cancellation still
                    // names the worker that settled it.
                    let store = &service.lookup.store;
                    match crate::agent_task_lifecycle::stop_run_processes_in_store(
                        store,
                        &record.run_id,
                    )
                    .and_then(|()| store.read_record(&record.run_id))
                    {
                        Ok(stopped) => record = stopped,
                        Err(error) => pending
                            .push(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND)),
                    }
                }
                let mut pids =
                    crate::agent_task_lifecycle::run_owner::surviving_run_processes(&record)
                        .into_iter()
                        .map(|(pid, _)| pid)
                        .collect::<Vec<_>>();
                if let Some(survivors) = record
                    .cancellation()
                    .and_then(|c| c.live.as_ref())
                    .and_then(|live| live.get("surviving_pids"))
                    .and_then(Value::as_array)
                {
                    pids.extend(
                        survivors
                            .iter()
                            .filter_map(|pid| pid.as_u64().and_then(|pid| u32::try_from(pid).ok())),
                    );
                }
                pids.sort_unstable();
                pids.dedup();
                if !pids.is_empty() {
                    pending.push(format!("surviving process IDs: {pids:?}"));
                }
                if record
                    .cook_continuation_work()
                    .is_some_and(|work| work.live_claim())
                {
                    pending.push("continuation worker is still active".into());
                }
                pending.extend(
                    crate::agent_task_lifecycle::stop_owned_gate_jobs(
                        &service.lookup.store,
                        &record,
                    )
                    .into_iter()
                    .map(|detail| redacted_bounded(&detail, MESSAGE_BOUND)),
                );
            }
            Err(error) => {
                pending.push(redacted_bounded(&error.attributed_message(), MESSAGE_BOUND))
            }
        }
        homeboy_control_plane_contract::ControlPlaneCascadedAttempt {
            run_id: self.run_id,
            phase: self.phase,
            runner_id: self.runner_id,
            runner_job_id: self.runner_job_id,
            state,
            pending,
        }
    }
}

fn cancel_result_for_record(
    record: &AgentTaskRunRecord,
    waited: Duration,
    poll_count: u64,
    observation_error: Option<String>,
) -> ControlPlaneCancelResult {
    let disposition = if record.state() == RunExecutionState::Cancelled {
        ControlPlaneCancelDisposition::Cancelled
    } else if record.state().is_terminal() {
        ControlPlaneCancelDisposition::TerminalWithoutCancellation
    } else if record
        .cancellation()
        .and_then(|c| c.deferred_for_terminal_provider.as_ref())
        .is_some()
    {
        ControlPlaneCancelDisposition::DeferredForTerminalProvider
    } else {
        ControlPlaneCancelDisposition::Requested
    };
    let observation_error = if record.state().is_terminal() {
        observation_error
    } else {
        observation_error.or_else(|| {
            let cancellation = record.cancellation();
            let controller = cancellation
                .and_then(|c| c.controller_job.as_ref())
                .filter(|job| job.phase == ControllerCancellationPhase::Requested);
            let runner = cancellation.and_then(|c| c.runner_pending.as_ref());
            let (blocker, recovery_action) = if let Some(job) = controller {
                (
                    Some(format!(
                        "controller staging job {} is still cancelling",
                        job.controller_job_id
                    )),
                    job.request.recovery_action.as_deref(),
                )
            } else if let Some(job) = runner {
                (
                    Some(format!(
                        "runner job {} is still cancelling",
                        job.runner_job_id
                    )),
                    Some(job.recovery_action.as_str()),
                )
            } else if record
                .cancellation()
                .and_then(|c| c.runner_submission.as_ref())
                .is_some()
            {
                (
                    Some("runner submission acceptance could not be resolved".to_string()),
                    record
                        .cancellation()
                        .and_then(|c| c.runner_submission.as_ref()?.recovery_action.as_deref()),
                )
            } else if record
                .cancellation()
                .and_then(|c| c.deferred_for_terminal_provider.as_ref())
                .is_some()
            {
                (
                    Some("provider success is awaiting terminal aggregate import".to_string()),
                    Some("homeboy agent-task status <run-id>"),
                )
            } else {
                (None, None)
            };
            blocker.map(|blocker| {
                format!(
                    "{blocker}; recovery action: {}",
                    recovery_action
                        .unwrap_or("inspect the exact run with homeboy agent-task status")
                )
            })
        })
    };
    ControlPlaneCancelResult {
        schema: CONTROL_PLANE_CANCEL_RESULT_SCHEMA.to_string(),
        disposition,
        terminal: record.state().is_terminal(),
        wait_timeout_seconds: CANCEL_TERMINAL_WAIT.as_secs(),
        waited_seconds: waited.as_secs(),
        poll_count,
        observation_error,
        preserved_candidates: Vec::new(),
        cook_id: None,
        cook_stopped: None,
        cascaded_attempts: Vec::new(),
    }
}

/// A Cook-ID cancellation reports every candidate the fenced mission kept and
/// the command that reaches it; any other target reports none.
fn mission_cancel_result_payload(
    store: &AgentTaskLifecycleStore,
    requested_id: &str,
    mut result: ControlPlaneCancelResult,
) -> ControlPlaneActionPayload {
    result.preserved_candidates =
        crate::agent_task_lifecycle::preserved_cook_candidates_in_store(store, requested_id);
    cancel_result_payload(result)
}

fn cancel_result_payload(result: ControlPlaneCancelResult) -> ControlPlaneActionPayload {
    ControlPlaneActionPayload {
        schema: CONTROL_PLANE_CANCEL_RESULT_SCHEMA.to_string(),
        data: serde_json::to_value(result).expect("control-plane cancellation result serializes"),
    }
}

fn validate_action_request(request: &ControlPlaneActionRequest) -> Result<(), ControlPlaneError> {
    request.validate()?;
    Ok(())
}

const fn action_name(action: ControlPlaneAction) -> &'static str {
    match action {
        ControlPlaneAction::Recover => "recover",
        ControlPlaneAction::Cancel => "cancel",
        ControlPlaneAction::PlacementUpdate => "placement_update",
        ControlPlaneAction::Retry => "retry",
        ControlPlaneAction::Reconcile => "reconcile",
    }
}

fn map_lifecycle_error(error: homeboy_core::Error) -> ControlPlaneError {
    if error.code == homeboy_core::ErrorCode::ValidationInvalidArgument {
        ControlPlaneError::invalid_argument(error.attributed_message())
    } else {
        ControlPlaneError::unavailable(error.attributed_message())
    }
}

fn append_event_in_store(
    store: &AgentTaskLifecycleStore,
    run: &RunId,
    request: &ControlPlaneEventAppendRequest,
) -> Result<homeboy_control_plane_contract::ControlPlaneEvent, ControlPlaneError> {
    store
        .with_store_lock(|| {
            let record = store.read_record(run.as_str())?;
            let prepared =
                prepare_control_plane_event_append(run, &record, request).map_err(|error| {
                    homeboy_core::Error::validation_invalid_argument(
                        "control_plane_event",
                        error.message,
                        None,
                        None,
                    )
                })?;
            store
                .open_observation_initialized()?
                .append_control_plane_event(
                    run,
                    &prepared.request,
                    &prepared.idempotency_digest,
                    &prepared.request_digest,
                )
        })
        .map_err(map_lifecycle_error)
}

fn normalize_event_references(
    references: &mut [ControlPlaneEvidenceRef],
) -> Result<(), ControlPlaneError> {
    for reference in references {
        reference.id = redacted_bounded(&reference.id, ID_BOUND);
        reference.kind = redacted_bounded(&reference.kind, STATE_BOUND);
        reference.uri = redacted_reference_uri(&reference.uri, URI_BOUND);
        if reference.id.trim().is_empty()
            || reference.kind.trim().is_empty()
            || reference.uri.trim().is_empty()
        {
            return Err(ControlPlaneError::invalid_argument(
                "control-plane event reference fields must remain nonempty after redaction",
            ));
        }
    }
    Ok(())
}

fn validate_event_scope(
    record: &AgentTaskRunRecord,
    request: &ControlPlaneEventAppendRequest,
) -> Result<(), ControlPlaneError> {
    let Some(task) = request.task.as_ref() else {
        if request.attempt.is_some() || request.execution.is_some() {
            return Err(ControlPlaneError::invalid_argument(
                "control-plane event attempt and execution identities require a task identity",
            ));
        }
        return Ok(());
    };
    let task_count = record
        .tasks
        .iter()
        .filter(|candidate| candidate.task_id == task.as_str())
        .count();
    if task_count != 1 {
        return Err(ControlPlaneError::invalid_argument(format!(
            "control-plane event task does not uniquely belong to run {}",
            record.run_id
        )));
    }
    let Some(attempt_id) = request.attempt.as_ref() else {
        if request.execution.is_some() {
            return Err(ControlPlaneError::invalid_argument(
                "control-plane event execution identity requires an attempt identity",
            ));
        }
        return Ok(());
    };
    let attempts = provider_attempts(record, task)?;
    let attempt = attempts
        .iter()
        .find(|candidate| candidate.attempt == *attempt_id)
        .ok_or_else(|| {
            ControlPlaneError::invalid_argument(format!(
                "control-plane event attempt does not belong to run {} and task {task}",
                record.run_id
            ))
        })?;
    if request
        .execution
        .as_ref()
        .is_some_and(|execution| attempt.execution.as_ref() != Some(execution))
    {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane event execution does not belong to its run, task, and attempt",
        ));
    }
    Ok(())
}

impl<L: EventLookup> OrchestrationService<L> {
    pub fn events(
        &self,
        requested_id: &RunId,
        cursor: Option<&homeboy_control_plane_contract::EventCursor>,
    ) -> Result<homeboy_control_plane_contract::ControlPlaneEventPage, ControlPlaneError> {
        self.lookup.events(requested_id, cursor)?.ok_or_else(|| {
            ControlPlaneError::not_found(format!("agent-task run not found: {requested_id}"))
        })
    }

    pub fn event_retention(
        &self,
        requested_id: &RunId,
    ) -> Result<ControlPlaneEventRetention, ControlPlaneError> {
        self.lookup.event_retention(requested_id)?.ok_or_else(|| {
            ControlPlaneError::not_found(format!("agent-task run not found: {requested_id}"))
        })
    }
}

/// Project candidate evidence from the same durable record and aggregate used by status.
pub fn canonical_candidate_from_durable_record(
    record: &AgentTaskRunRecord,
    aggregate: Option<&crate::agent_task_schedule::AgentTaskAggregate>,
) -> homeboy_core::Result<Value> {
    let snapshot = RunSnapshot {
        record: record.clone(),
        plan: None,
        aggregate: aggregate.cloned(),
        cancellation_fence: None,
    };
    let resource = project_snapshot(&snapshot, false)
        .map_err(|error| homeboy_core::Error::internal_unexpected(error.message))?;
    let delivery = CookDelivery::from_run_metadata(&record.metadata);
    let review = aggregate.map(|aggregate| {
        crate::agent_task_aggregate::AgentTaskAggregateReport::from(aggregate.outcomes.clone())
    });
    Ok(review_canonical_candidate(
        delivery.as_ref(),
        review.as_ref(),
        &resource,
    ))
}

/// The Cook recovery plan a single-run projection built (#20473). `None` when
/// the run is not a Cook, so the projection planned nothing. Readers of the
/// same call reuse this plan instead of building it again.
pub type ProjectedCookRecoveryPlan =
    Option<homeboy_core::Result<crate::agent_task_service::CookRecoveryPlan>>;

/// Read one canonical run resource from the current controller installation.
pub fn run_exact_from_current_environment(run_id: &str) -> homeboy_core::Result<ControlPlaneRun> {
    run_exact_with_recovery_plan_from_current_environment(run_id).map(|(run, _)| run)
}

/// [`run_exact_from_current_environment`] and the Cook recovery plan its
/// projection built.
pub fn run_exact_with_recovery_plan_from_current_environment(
    run_id: &str,
) -> homeboy_core::Result<(ControlPlaneRun, ProjectedCookRecoveryPlan)> {
    let requested_id = parse_run_id(run_id)?;
    let store = AgentTaskLifecycleStore::from_environment()?;
    let record = store.read_record_bounded(requested_id.as_str())?;
    let snapshot = LifecycleStoreLookup::new(store)
        .snapshot(record)
        .map_err(|error| homeboy_core::Error::internal_unexpected(error.message))?;
    project_snapshot_with_recovery_plan(&snapshot, false)
        .map_err(|error| homeboy_core::Error::internal_unexpected(error.message))
}

/// Read a logical Cook or exact run through the shared subject resolver.
///
/// This is the same read the daemon's `GET /v1/control-plane/runs/:id` serves
/// ([`canonical_run`]), so `agent-task status` and the HTTP API cannot resolve
/// one id to two different resources (#13697: CLI JSON and daemon routes are
/// projections of one contract).
pub fn run_from_current_environment(run_id: &str) -> homeboy_core::Result<ControlPlaneRun> {
    run_with_recovery_plan_from_current_environment(run_id).map(|(run, _)| run)
}

/// [`run_from_current_environment`] and the Cook recovery plan its projection
/// built, so one command read plans the Cook once (#20473).
pub fn run_with_recovery_plan_from_current_environment(
    run_id: &str,
) -> homeboy_core::Result<(ControlPlaneRun, ProjectedCookRecoveryPlan)> {
    let requested_id = parse_run_id(run_id)?;
    canonical_run(&requested_id)
        .map_err(|error| run_boundary_error_to_homeboy(error, "run_id", Some(run_id)))
}

pub fn review_from_current_environment(
    run_id: &str,
    request: &ControlPlaneRunReviewRequest,
) -> homeboy_core::Result<ControlPlaneRunReview> {
    let requested_id = parse_run_id(run_id)?;
    let store = AgentTaskLifecycleStore::from_environment()?;
    OrchestrationService::new(LifecycleStoreLookup::new(store))
        .review(&requested_id, request)
        .map_err(|error| run_boundary_error_to_homeboy(error, "run_id", Some(run_id)))
}

pub fn execute_action_from_current_environment(
    run_id: &str,
    request: &ControlPlaneActionRequest,
) -> homeboy_core::Result<ControlPlaneActionAcknowledgement> {
    // The same dispatch the daemon's `POST /v1/control-plane/runs/:id/actions`
    // uses: fanout batch, mission-bound observation run, then the lifecycle
    // record with the default delegates (#13697).
    let requested = parse_run_id(run_id)?;
    register();
    homeboy_core::control_plane::execute_action(
        &requested,
        request,
        &homeboy_core::control_plane::ControlPlaneInvocationContext::default(),
    )
    .map_err(|error| run_boundary_error_to_homeboy(error, "action", None))
}

/// `run` is the caller's execution intent, not part of the immutable retry
/// intent: the action always reserves the successor, and this decides whether
/// the acknowledgement reports it as runnable for the caller to dispatch.
pub fn execute_retry_action_from_current_environment_with_preflight<F>(
    run_id: &str,
    request: &ControlPlaneActionRequest,
    run: bool,
    preflight: F,
) -> homeboy_core::Result<ControlPlaneActionAcknowledgement>
where
    F: Fn(&AgentTaskPlan) -> homeboy_core::Result<()>,
{
    execute_action_from_current_environment_with_delegates(
        run_id,
        request,
        |resolved, parameters, _intent| {
            crate::agent_task_service::retry(
                resolved,
                crate::agent_task_service::AgentTaskRetryOptions {
                    new_run_id: parameters.new_run_id.as_deref(),
                    run,
                    force: parameters.force,
                    preflight: Some(&preflight),
                    ..Default::default()
                },
            )
        },
        |resolved, _intent| default_resume(resolved),
    )
}

pub fn execute_recover_action_from_current_environment(
    run_id: &str,
    request: &ControlPlaneActionRequest,
    executor: crate::agent_task_scheduler::SharedAgentTaskExecutor,
) -> homeboy_core::Result<ControlPlaneActionAcknowledgement> {
    execute_action_from_current_environment_with_delegates(
        run_id,
        request,
        |resolved, parameters, _intent| default_retry(resolved, parameters),
        |resolved, _intent| crate::agent_task_service::resume(resolved.to_string(), executor),
    )
}

fn execute_action_from_current_environment_with_delegates<F, R>(
    run_id: &str,
    request: &ControlPlaneActionRequest,
    retry: F,
    resume: R,
) -> homeboy_core::Result<ControlPlaneActionAcknowledgement>
where
    F: FnOnce(
        &str,
        &ControlPlaneRetryParameters,
        &ControlPlaneActionRequest,
    ) -> homeboy_core::Result<crate::agent_task_service::AgentTaskRetryServiceResult>,
    R: FnOnce(
        &str,
        &ControlPlaneActionRequest,
    ) -> homeboy_core::Result<
        crate::agent_task_service::AgentTaskRunResult<
            crate::agent_task_schedule::AgentTaskAggregate,
        >,
    >,
{
    let requested_id = parse_run_id(run_id)?;
    let store = AgentTaskLifecycleStore::from_environment()?;
    OrchestrationService::new(LifecycleStoreLookup::new(store))
        .execute_action_with_delegates(&requested_id, request, retry, resume)
        .map_err(|error| run_boundary_error_to_homeboy(error, "action", None))
}

fn default_retry(
    run_id: &str,
    parameters: &ControlPlaneRetryParameters,
) -> homeboy_core::Result<crate::agent_task_service::AgentTaskRetryServiceResult> {
    if let Some(timeout_ms) = parameters.timeout_ms {
        if parameters.provider_route.is_some() || parameters.force {
            return Err(homeboy_core::Error::validation_invalid_argument(
                "timeout_ms",
                "a timeout-override retry cannot also set provider_route or force",
                Some(run_id.to_string()),
                None,
            ));
        }
        return crate::agent_task_service::retry(
            run_id,
            crate::agent_task_service::AgentTaskRetryOptions {
                new_run_id: parameters.new_run_id.as_deref(),
                timeout_override_ms: Some(timeout_ms),
                ..Default::default()
            },
        );
    }
    let route = parameters.provider_route.as_ref().map(|route| {
        crate::agent_task_service::CookProviderRouteOverride {
            backend: route.backend.clone(),
            selector: route.selector.clone(),
            model: route.model.clone(),
            acknowledge_model_override: route.acknowledge_model_override,
        }
    });
    // The action reserves the successor; dispatching it is the caller's own
    // step, so a CLI that runs the retry itself is not raced by this delegate.
    crate::agent_task_service::retry(
        run_id,
        crate::agent_task_service::AgentTaskRetryOptions {
            new_run_id: parameters.new_run_id.as_deref(),
            force: parameters.force,
            provider_route_override: route,
            ..Default::default()
        },
    )
}

fn default_resume(
    run_id: &str,
) -> homeboy_core::Result<
    crate::agent_task_service::AgentTaskRunResult<crate::agent_task_schedule::AgentTaskAggregate>,
> {
    crate::agent_task_service::resume(
        run_id.to_string(),
        std::sync::Arc::new(
            crate::agent_task_provider::ExtensionProviderAgentTaskExecutor::discover(),
        ),
    )
}

/// Project a durable record and optional plan the caller already loaded.
///
/// This is the single-run read shape: it carries `action_eligibility`, which
/// run-list rows deliberately omit (see [`project_run_summary`]).
/// `fence` is the Cook index's mission fence ([`cook_cancellation_fence`]).
pub fn project_record(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
    fence: Option<&Value>,
) -> Result<ControlPlaneRun, ControlPlaneError> {
    project_record_with_recovery_plan(record, plan, fence).map(|(run, _)| run)
}

/// [`project_record`] and the Cook recovery plan its `recovery` projects.
fn project_record_with_recovery_plan(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
    fence: Option<&Value>,
) -> Result<(ControlPlaneRun, ProjectedCookRecoveryPlan), ControlPlaneError> {
    // Status reads must expose a dead adoption owner without persisting the
    // interruption; the reconcile action remains the mutating path.
    let record = &project_dead_candidate_adoption(record);
    let mut resource = project_summary_fields(record, plan, fence)?;
    // A replaced attempt's own failure is history; the Cook continues through
    // the successor its recipe names (#20238).
    if record.state().is_terminal() {
        if let Some(successor) =
            crate::agent_task_service::superseding_attempt_of_run(&record.run_id)
        {
            resource.blocker = Some(superseded_blocker(&successor));
        }
    }
    // Both the recovery step and the eligibility report project the one
    // `CookRunState` and its `legal_actions()`: the step is the
    // `CookRecoveryPlan` that `recover` executes, gated on `Recover` being
    // legal, and the report is empty exactly when no action is legal. So a
    // projected step other than `none` always comes with a non-empty report.
    let recovery_plan = cook_recovery_plan(record);
    resource.recovery = projected_cook_recovery(record, &recovery_plan, fence.is_some());
    let mut eligibility = lifecycle_action_eligibility_fenced(record, plan, fence.is_some());
    // An empty report means no action is legal for this state; `recover`
    // joins a report only when the state admits some action.
    if !eligibility.actions.is_empty() {
        let recover =
            crate::agent_task_lifecycle::recover_entry(resource.recovery.as_ref(), &eligibility);
        eligibility
            .actions
            .retain(|entry| entry.action != ControlPlaneAction::Recover);
        eligibility.actions.insert(0, recover);
    }
    resource.action_eligibility = Some(eligibility);
    Ok((resource, recovery_plan))
}

/// Include recorded execution evidence in the existing blocker contract.
fn project_snapshot(
    snapshot: &RunSnapshot,
    summary: bool,
) -> Result<ControlPlaneRun, ControlPlaneError> {
    project_snapshot_with_recovery_plan(snapshot, summary).map(|(run, _)| run)
}

/// [`project_snapshot`] and the Cook recovery plan a full projection built;
/// a summary row plans nothing.
fn project_snapshot_with_recovery_plan(
    snapshot: &RunSnapshot,
    summary: bool,
) -> Result<(ControlPlaneRun, ProjectedCookRecoveryPlan), ControlPlaneError> {
    let fence = snapshot.cancellation_fence.as_ref();
    let (mut resource, recovery_plan) = if summary {
        (
            project_run_summary(&snapshot.record, snapshot.plan.as_ref(), fence)?,
            None,
        )
    } else {
        project_record_with_recovery_plan(&snapshot.record, snapshot.plan.as_ref(), fence)?
    };
    if resource.blocker.is_none()
        && resource.state.is_terminal()
        && !matches!(
            resource.state,
            ControlPlaneState::Succeeded | ControlPlaneState::Skipped
        )
    {
        resource.blocker = snapshot
            .aggregate
            .as_ref()
            .and_then(recorded_failure_blocker)
            .or_else(|| recorded_terminal_cause_blocker(&snapshot.record))
            .or_else(|| cook_outcome_blocker(&snapshot.record));
    }
    if resource.state == ControlPlaneState::CandidateRecoverable {
        if let Some(reason) = snapshot.aggregate.as_ref().and_then(|aggregate| {
            crate::agent_task_service::review_form_from_aggregate(aggregate)
                .ok()
                .flatten()?
                .incomplete_reason()
                .map(str::to_string)
        }) {
            let id = resource
                .mission
                .as_ref()
                .map(|id| id.as_str())
                .unwrap_or(&snapshot.record.run_id);
            // A candidate whose gates never passed can be re-gated first;
            // the review-form path stays available either way (#17802).
            let review_form = crate::agent_task_service::incomplete_review_recovery_command(id);
            let next = if crate::agent_task_service::applied_candidate_awaits_verification(
                &snapshot.record.run_id,
            ) {
                format!(
                    "{}; or publish with a complete review form: {review_form}",
                    crate::agent_task_service::regate_recovery_command(id)
                )
            } else {
                review_form
            };
            resource.blocker = Some(ControlPlaneBlocker {
                code: Some("review_form.incomplete".into()),
                // Agent-authored text is never truncated in JSON (#18930).
                message: homeboy_core::redaction::redact_string(&format!(
                    "The agent's review form declares the task incomplete: {reason}"
                )),
                reason: Some(next),
                // Bounded readers point here for the complete form.
                details: Some(serde_json::json!({
                    "review_form": format!("homeboy agent-task review {id}"),
                })),
                state: None,
                retry: None,
                daemon: None,
                output: None,
            });
        }
    }
    Ok((resource, recovery_plan))
}

/// Project a run-list row. List rows are summaries: they never compute or
/// carry `action_eligibility`; clients read the single run for its actions.
fn project_run_summary(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
    fence: Option<&Value>,
) -> Result<ControlPlaneRun, ControlPlaneError> {
    project_summary_fields(&project_dead_candidate_adoption(record), plan, fence)
}

fn project_summary_fields(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
    fence: Option<&Value>,
) -> Result<ControlPlaneRun, ControlPlaneError> {
    let run = RunId::new(&record.run_id)
        .map_err(|error| ControlPlaneError::invalid_argument(format!("durable run id: {error}")))?;
    let identities = identities_for_record(record)?;
    let mut resource = ControlPlaneRun::new(run);
    if let Some(identities) = identities {
        resource.mission = Some(identities.mission);
    }
    if let Some(mission) = fanout_mission(record)? {
        resource.mission = Some(mission);
    }
    let delivery = CookDelivery::from_run_metadata(&record.metadata);
    resource.state = run_state(record);
    resource.location = location(record);
    resource.placement = placement(record);
    resource.phase = phase(record);
    // An execution step held by runner admission (host pressure, capacity) has
    // not started: its phase is admission, whatever owner it already holds
    // (#18638). Read once; the blocker below carries the same wait.
    let step_wait = crate::agent_task_service::execution_step_wait(record);
    if step_wait.is_some() {
        resource.phase = Some(ADMISSION_PHASE.to_string());
    }
    // A recovery step queued in daemon admission blocks a settled Cook too.
    resource.blocker = if resource.state == ControlPlaneState::Succeeded && step_wait.is_none() {
        None
    } else {
        blocker(record, delivery.as_ref(), step_wait)
    };
    resource.owner = Some(owner(record));
    resource.runtime = runtime(record);
    resource.provider = assigned_provider(record);
    resource.provider_route_notes =
        crate::agent_task_route_notes::provider_route_notes(record, plan);
    resource.heartbeat_at = heartbeat_at(record);
    resource.progress = live_promotion_progress(record, Utc::now());
    resource.created_at = record.submitted_at.clone();
    resource.updated_at = record.updated_at.clone();
    resource.liveness = live_provider_liveness(record, plan, Utc::now());
    if let Some(observed_at) = resource
        .liveness
        .as_ref()
        .and_then(|liveness| liveness.last_observed_progress_at.as_deref())
    {
        resource.updated_at = newest_timestamp(resource.updated_at.as_deref(), Some(observed_at));
    }
    resource.candidate = candidate(record, delivery.as_ref());
    resource.gates = gates(record, delivery.as_ref());
    resource.publication = delivery.as_ref().and_then(publication);
    if resource.state != ControlPlaneState::Succeeded {
        if let Some(failure) =
            crate::agent_task_service::recorded_promotion_report(&record.metadata)
                .ok()
                .flatten()
                .and_then(|report| {
                    crate::agent_task_service::gate_failure_projection(&report, fence)
                })
                .filter(|failure| failure["error_code"] == "runner.lab_transport_failure")
        {
            resource.state = ControlPlaneState::Blocked;
            resource.blocker = Some(ControlPlaneBlocker {
                code: Some("runner.lab_transport_failure".into()),
                message: failure["message"]
                    .as_str()
                    .unwrap_or("runner transport unavailable")
                    .into(),
                reason: failure["next_action"].as_str().map(|connect| {
                    format!(
                        "{connect} && homeboy agent-task recover {} --regate",
                        homeboy_core::error::posix_quote_arg(&record.run_id)
                    )
                }),
                details: Some(failure),
                state: Some("blocked".into()),
                retry: None,
                daemon: None,
                output: None,
            });
        }
    }
    project_live_gate_verification(&mut resource, record);
    let cook_state = crate::agent_task_lifecycle::CookRunState::of(record);
    if let Some(live) = crate::agent_task_lifecycle::cook_live_phase(record).filter(|live| {
        live.phase == "waiting_for_cook_driver"
            || cook_state.phase == crate::agent_task_lifecycle::CookRunPhase::Continuing
    }) {
        let owner_pid = live.owner_pid;
        resource.state = ControlPlaneState::Running;
        let mut line = live.summary;
        if let Some(last) = live.last_progress {
            line.push_str(&format!("; last progress: {last}"));
        }
        if let Some(stall) = crate::agent_task_lifecycle::cook_continuation_stall(record) {
            line = stall.message;
        }
        resource.phase = Some(live.phase);
        resource.progress = Some(redacted_bounded(&line, MESSAGE_BOUND));
        resource.owner = Some(ControlPlaneOwner {
            kind: "cook_continuation".to_string(),
            id: owner_pid.map_or_else(|| "null".to_string(), |pid| pid.to_string()),
        });
        resource.blocker = None;
        if let Some(publication) = cook_state
            .live_publication
            .filter(|_| resource.publication.is_none())
        {
            resource.publication = Some(ControlPlaneStateSummary {
                id: None,
                state: publication.as_str().to_string(),
            });
        }
    }
    // A candidate the mission already produced keeps its own state: the fence
    // stops future work, not the regate and publication path.
    let preserved_candidate = fence.is_some()
        && crate::agent_task_lifecycle::CookRunState::of(record)
            .with_cook_index_fence(true)
            .allows(ControlPlaneAction::Recover);
    if let Some(fence) = fence.filter(|_| {
        !preserved_candidate && crate::agent_task_service::live_cook_continuation(record).is_none()
    }) {
        // The classifier's `fenced` fact; the public projection keeps its
        // historical `cancelled` label for a fenced mission.
        resource.state = ControlPlaneState::Cancelled;
        resource.phase = Some("cancelled".into());
        resource.blocker = Some(ControlPlaneBlocker {
            details: None,
            code: Some("mission_cancelled".into()),
            message: redacted_bounded(
                &format!(
                    "mission fenced at {}: {}",
                    fence["cancelled_at"].as_str().unwrap_or("unknown"),
                    fence["reason"].as_str().unwrap_or("cancel requested")
                ),
                MESSAGE_BOUND,
            ),
            state: Some("cancelled".into()),
            reason: None,
            retry: None,
            daemon: None,
            output: None,
        });
    }
    if resource.state.is_terminal() {
        resource.finished_at = record.updated_at.clone();
    }
    resource.evidence = evidence_refs(record);
    resource.artifacts = compact_status_artifact_refs(artifact_refs(record));
    Ok(resource)
}

/// Phase a Cook projects while a live driver verifies its promoted candidate.
pub const LIVE_GATE_VERIFYING_PHASE: &str = "verifying";

/// A promotion latches its attempt `candidate_recoverable` with a
/// `verification_pending` delivery before its gates run, so a controller that
/// dies mid-gate leaves a recoverable run (#16058). While the Cook driver is
/// still alive that latch is not the Cook's verdict: read surfaces project it
/// as running in the `verifying` phase, with no recovery step. The durable
/// run state is unchanged; this is a projection only.
fn project_live_gate_verification(resource: &mut ControlPlaneRun, record: &AgentTaskRunRecord) {
    if !awaits_gate_verification(record) {
        return;
    }
    // A live, heartbeating gate owner is verifying the candidate whoever
    // drives the Cook (#19108).
    if let Some(gate) = crate::agent_task_lifecycle::live_gate_owner(record) {
        project_live_gate_owner(resource, record, &gate);
        return;
    }
    if record.metadata.get("cook_id").is_some() {
        return;
    }
    let Ok(store) = crate::agent_task_service::CookRecipeStore::from_current_data_root() else {
        return;
    };
    project_live_gate_verification_in(resource, record, &store);
}

fn project_live_gate_owner(
    resource: &mut ControlPlaneRun,
    record: &AgentTaskRunRecord,
    gate: &crate::agent_task_lifecycle::LiveGateOwner,
) {
    resource.state = ControlPlaneState::Running;
    resource.phase = Some(LIVE_GATE_VERIFYING_PHASE.to_string());
    resource.blocker = None;
    resource.finished_at = None;
    if resource.progress.is_none() {
        resource.progress = promotion_progress_line(record, Utc::now())
            .or_else(|| Some(redacted_bounded(&gate.describe(), MESSAGE_BOUND)));
    }
}

fn awaits_gate_verification(record: &AgentTaskRunRecord) -> bool {
    record.state() == RunExecutionState::CandidateRecoverable
        && CookDelivery::from_run_metadata(&record.metadata)
            .is_some_and(|delivery| !delivery.published() && delivery.awaits_verification())
}

fn project_live_gate_verification_in(
    resource: &mut ControlPlaneRun,
    record: &AgentTaskRunRecord,
    store: &crate::agent_task_service::CookRecipeStore,
) {
    if !awaits_gate_verification(record) {
        return;
    }
    let Some(cook_id) = resource
        .mission
        .as_ref()
        .map(|mission| mission.as_str().to_string())
    else {
        return;
    };
    // Only the Cook's latest attempt is what its live driver is verifying.
    let latest = store.load_recipe(&cook_id).ok().map_or(true, |recipe| {
        recipe
            .attempts
            .iter()
            .max_by_key(|attempt| attempt.attempt)
            .map_or(true, |attempt| attempt.run_id == record.run_id)
    });
    if !latest || !matches!(store.foreign_cook_driver(&cook_id), Ok(Some(_))) {
        return;
    }
    resource.state = ControlPlaneState::Running;
    resource.phase = Some(LIVE_GATE_VERIFYING_PHASE.to_string());
}

/// The Cook whose recovery step a run projects, or `None` for a run that is
/// not a Cook.
fn cook_recovery_subject(record: &AgentTaskRunRecord) -> Option<String> {
    record
        .metadata
        .get("cook_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            // A live admission is rearmed by continuing the run; only a
            // terminal one is recovered as a Cook (`recovers_as_run`).
            (record.state().is_terminal()
                && crate::agent_task_lifecycle::is_unmaterialized_cook_admission(record))
            .then(|| record.run_id.clone())
        })
}

/// The recorded-evidence recovery plan of the run's Cook, built once per
/// single-run projection. The step belongs to the Cook, not this attempt: a
/// superseded attempt names the same `recover <cook>` command, so it projects
/// the Cook's plan.
fn cook_recovery_plan(record: &AgentTaskRunRecord) -> ProjectedCookRecoveryPlan {
    cook_recovery_subject(record)
        .map(|cook_id| crate::agent_task_service::plan_cook_recovery_recorded(&cook_id, &[record]))
}

/// The one recovery step (#15925) a Cook's durable state names, projected so
/// `status`, `diagnose`, the Cook verdict and `review` read the decision
/// the recorded-evidence recovery planner makes, without live worktree or
/// capacity probes. Execution admission may refine that observation. A state
/// with no step projects step `none` and the `diagnose`
/// command, which explains why, so no surface ever names a step `recover`
/// would not perform. Runs that are not Cooks project nothing.
fn projected_cook_recovery(
    record: &AgentTaskRunRecord,
    recovery_plan: &ProjectedCookRecoveryPlan,
    fenced: bool,
) -> Option<ControlPlaneRecovery> {
    let quote = homeboy_core::error::posix_quote_arg;
    let Ok(plan) = recovery_plan.as_ref()? else {
        let cook_id = cook_recovery_subject(record)?;
        return Some(ControlPlaneRecovery {
            run: RunId::new(&record.run_id).ok()?,
            step: "none".to_string(),
            candidate_ref: None,
            command: format!("homeboy agent-task diagnose {}", quote(&cook_id)),
            cook_id,
        });
    };
    let allowed = crate::agent_task_lifecycle::CookRunState::of(record)
        .with_cook_index_fence(fenced)
        .allows(ControlPlaneAction::Recover);
    let step = if allowed {
        plan.step.action_name().unwrap_or("none")
    } else {
        "none"
    }
    .to_string();
    let (candidate_ref, command) = match &plan.step {
        _ if !allowed => (
            None,
            format!("homeboy agent-task diagnose {}", quote(&plan.cook_id)),
        ),
        crate::agent_task_service::CookRecoveryStep::Adopt { candidate_ref } => (
            Some(candidate_ref.clone()),
            format!(
                "homeboy agent-task recover {} --candidate-ref {candidate_ref}",
                quote(&plan.cook_id)
            ),
        ),
        crate::agent_task_service::CookRecoveryStep::FeedbackHandoff { command } => {
            (None, command.clone())
        }
        step @ (crate::agent_task_service::CookRecoveryStep::Repair
        | crate::agent_task_service::CookRecoveryStep::Regate
        | crate::agent_task_service::CookRecoveryStep::RepairTarget
        | crate::agent_task_service::CookRecoveryStep::Reverify) => {
            (None, step.next_action("homeboy", &plan.cook_id).command)
        }
        step if step.is_none() => (
            None,
            format!("homeboy agent-task diagnose {}", quote(&plan.cook_id)),
        ),
        _ => (
            None,
            format!("homeboy agent-task recover {}", quote(&plan.cook_id)),
        ),
    };
    Some(ControlPlaneRecovery {
        run: RunId::new(&plan.run_id).ok()?,
        cook_id: plan.cook_id.clone(),
        step,
        candidate_ref,
        command,
    })
}

fn project_dead_candidate_adoption(record: &AgentTaskRunRecord) -> AgentTaskRunRecord {
    let mut projected = record.clone();
    crate::agent_task_lifecycle::project_interrupted_adoption(&mut projected);
    projected
}

/// Apply one opaque resume cursor and a fixed page bound to an ordered stream.
pub fn event_page(
    run: RunId,
    events: Vec<homeboy_control_plane_contract::ControlPlaneEvent>,
    cursor: Option<&homeboy_control_plane_contract::EventCursor>,
) -> Result<homeboy_control_plane_contract::ControlPlaneEventPage, ControlPlaneError> {
    event_page_with_filter(run, events, cursor, false, |_| true)
}

pub(crate) fn event_page_with_filter(
    run: RunId,
    events: Vec<homeboy_control_plane_contract::ControlPlaneEvent>,
    cursor: Option<&EventCursor>,
    tail: bool,
    include: impl Fn(&homeboy_control_plane_contract::ControlPlaneEvent) -> bool,
) -> Result<homeboy_control_plane_contract::ControlPlaneEventPage, ControlPlaneError> {
    let stream = EVENT_STREAM_DURABLE_PROGRESS;
    use homeboy_control_plane_contract::{ControlPlaneEventPage, CONTROL_PLANE_EVENT_PAGE_SCHEMA};

    let (earliest_sequence, latest_sequence) = validate_event_stream(&run, &events)?;
    let after = cursor
        .map(|cursor| decode_event_cursor(cursor, &run, stream))
        .transpose()?
        .unwrap_or(0);
    if cursor.is_some() && events.is_empty() {
        return Err(ControlPlaneError::cursor_expired(
            "control-plane event cursor has expired; the retained stream is empty",
        ));
    }
    if let Some(earliest) = earliest_sequence {
        if cursor.is_some() && after < earliest.saturating_sub(1) {
            return Err(ControlPlaneError::cursor_expired(format!(
                "control-plane event cursor has expired; earliest retained sequence is {earliest}"
            )));
        }
    }
    if latest_sequence.is_some_and(|latest| after > latest) {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane event cursor is ahead of the retained stream",
        ));
    }
    let skip = if tail && cursor.is_none() {
        events
            .iter()
            .filter(|event| include(event))
            .count()
            .saturating_sub(EVENT_PAGE_BOUND)
    } else {
        0
    };
    let mut remaining = events
        .into_iter()
        .filter(|event| event.sequence > after && include(event))
        .skip(skip);
    let page_events: Vec<_> = remaining.by_ref().take(EVENT_PAGE_BOUND).collect();
    let has_more = remaining.next().is_some();
    let next_sequence = if has_more {
        page_events.last().map(|event| event.sequence)
    } else {
        latest_sequence
    };
    let next_cursor = next_sequence
        .map(|sequence| encode_event_cursor_for_stream(&run, sequence, stream))
        .or_else(|| cursor.cloned().map(Ok))
        .transpose()?;

    Ok(ControlPlaneEventPage {
        schema: CONTROL_PLANE_EVENT_PAGE_SCHEMA.to_string(),
        run,
        events: page_events,
        next_cursor,
        has_more,
    })
}

pub fn event_retention(
    run: RunId,
    events: &[homeboy_control_plane_contract::ControlPlaneEvent],
) -> Result<ControlPlaneEventRetention, ControlPlaneError> {
    let (earliest_sequence, latest_sequence) = validate_event_stream(&run, events)?;
    Ok(ControlPlaneEventRetention {
        schema: CONTROL_PLANE_EVENT_RETENTION_SCHEMA.to_string(),
        run,
        earliest_sequence,
        latest_sequence,
    })
}

fn validate_event_stream(
    run: &RunId,
    events: &[homeboy_control_plane_contract::ControlPlaneEvent],
) -> Result<(Option<u64>, Option<u64>), ControlPlaneError> {
    let mut previous_sequence = None;
    let mut event_ids = std::collections::BTreeSet::new();
    for event in events {
        if event.run != *run
            || event.sequence == 0
            || previous_sequence.is_some_and(|previous| event.sequence <= previous)
            || !event_ids.insert(event.event.clone())
        {
            return Err(ControlPlaneError::invalid_argument(
                "control-plane event stream is not strictly ordered and unique for this run",
            ));
        }
        previous_sequence = Some(event.sequence);
    }
    Ok((
        events.first().map(|event| event.sequence),
        events.last().map(|event| event.sequence),
    ))
}

#[cfg(test)]
fn encode_event_cursor(run: &RunId, sequence: u64) -> Result<EventCursor, ControlPlaneError> {
    encode_event_cursor_for_stream(run, sequence, EVENT_STREAM_DURABLE_PROGRESS)
}

fn encode_event_cursor_for_stream(
    run: &RunId,
    sequence: u64,
    stream: &str,
) -> Result<EventCursor, ControlPlaneError> {
    let bytes = serde_json::to_vec(&EventCursorPayload {
        schema: EVENT_CURSOR_SCHEMA.to_string(),
        run_id: run.as_str().to_string(),
        sequence,
        stream: stream.to_string(),
    })
    .map_err(|error| ControlPlaneError::unavailable(error.to_string()))?;
    EventCursor::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))
}

fn decode_event_cursor(
    cursor: &EventCursor,
    run: &RunId,
    stream: &str,
) -> Result<u64, ControlPlaneError> {
    if cursor.as_str().parse::<u64>().is_ok() {
        return Err(ControlPlaneError::cursor_expired(format!(
            "control-plane event cursor v1 numeric offset is not valid for stream {stream}; retry without a cursor to reset"
        )));
    }
    if cursor.as_str().len() > RUN_CURSOR_BOUND {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane event cursor exceeds the size bound",
        ));
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.as_str())
        .map_err(|_| {
            ControlPlaneError::invalid_argument("control-plane event cursor is invalid")
        })?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| {
        ControlPlaneError::invalid_argument("control-plane event cursor is invalid")
    })?;
    match payload.get("schema").and_then(Value::as_str) {
        Some(EVENT_CURSOR_SCHEMA_V1) => {
            return Err(ControlPlaneError::cursor_expired(format!(
                "control-plane event cursor v1 is not valid for stream {stream}; retry without a cursor to reset"
            )))
        }
        Some(EVENT_CURSOR_SCHEMA) => {}
        _ => {
            return Err(ControlPlaneError::invalid_argument(
                "control-plane event cursor is invalid",
            ))
        }
    }
    let payload: EventCursorPayload = serde_json::from_value(payload).map_err(|_| {
        ControlPlaneError::invalid_argument("control-plane event cursor is invalid")
    })?;
    if payload.run_id != run.as_str() || payload.sequence == 0 {
        return Err(ControlPlaneError::invalid_argument(
            "control-plane event cursor is invalid for this run",
        ));
    }
    if payload.stream != stream {
        return Err(ControlPlaneError::cursor_expired(format!(
            "control-plane event cursor stream {} is not valid for stream {stream}; retry without a cursor to reset",
            payload.stream
        )));
    }
    Ok(payload.sequence)
}

fn identities_for_record(
    record: &AgentTaskRunRecord,
) -> Result<Option<CanonicalControlPlaneIdentities>, ControlPlaneError> {
    canonical_control_plane_identities(record)
        .map_err(|error| ControlPlaneError::invalid_argument(error.attributed_message()))
}

fn fanout_mission(record: &AgentTaskRunRecord) -> Result<Option<MissionId>, ControlPlaneError> {
    crate::agent_task_lifecycle::canonical_fanout_mission(&record.metadata)
        .map_err(|error| ControlPlaneError::invalid_argument(error.attributed_message()))
}

pub(crate) fn run_state(record: &AgentTaskRunRecord) -> ControlPlaneState {
    if record.metadata.get("cook_id").is_some() {
        use crate::agent_task_lifecycle::{CookRunPhase, CookRunState};
        return match CookRunState::of(record).phase {
            CookRunPhase::Queued => ControlPlaneState::Queued,
            CookRunPhase::Running | CookRunPhase::Continuing => ControlPlaneState::Running,
            CookRunPhase::CandidateRecoverable => ControlPlaneState::CandidateRecoverable,
            CookRunPhase::Succeeded => ControlPlaneState::Succeeded,
            CookRunPhase::PartialFailure => ControlPlaneState::PartialFailure,
            CookRunPhase::Failed => ControlPlaneState::Failed,
            CookRunPhase::Cancelled => ControlPlaneState::Cancelled,
            CookRunPhase::Unknown => ControlPlaneState::Failed,
        };
    }
    if (record.state() == RunExecutionState::CandidateRecoverable
        && record.owner_process_is_running())
        || record.has_live_execution_step_owner()
    {
        return ControlPlaneState::Running;
    }
    if record.is_stale_running() {
        return ControlPlaneState::Stale;
    }
    match record.state() {
        // A run whose stored state this binary cannot read is reported as
        // failed so it does not stay an open resource forever.
        RunExecutionState::Unknown => ControlPlaneState::Failed,
        state => state.into(),
    }
}

fn location(record: &AgentTaskRunRecord) -> Option<ControlPlaneLocation> {
    if record.is_controller_pre_provider_phase() {
        return None;
    }
    let runner_id = record.runner_id().map(str::to_string);
    let transport = record
        .remote_run_id()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string);
    if runner_id.is_none() && transport.is_none() {
        return None;
    }
    Some(ControlPlaneLocation {
        runner_id,
        remote_run_id: transport,
    })
}

pub(crate) fn placement(record: &AgentTaskRunRecord) -> Option<ControlPlaneRunPlacement> {
    use homeboy_lab_contract::{EffectiveExecutionPlacement, Placement};

    let decision = record.execution_placement_decision()?;
    if !decision.is_valid() {
        return None;
    }
    // Detached Cook admission creates a controller-local submission stamp
    // before its executable plan exists. The immutable admission binding has
    // already selected the Lab runner, so expose that selection instead of
    // reporting the transport placeholder as controller execution.
    if decision.is_submission_stamp() {
        if let Some(runner_id) = record
            .unmaterialized_admission()
            .and_then(crate::agent_task_lifecycle::UnmaterializedAdmission::runner_ref)
            .filter(|runner_id| !runner_id.trim().is_empty())
        {
            let requested = match record
                .unmaterialized_admission()
                .and_then(|admission| admission.binding["placement"]["requested"].as_str())
            {
                Some("lab") => ControlPlaneRunPlacementRequested::Lab,
                Some("lab_or_local") => ControlPlaneRunPlacementRequested::LabOrLocal,
                Some("local") => ControlPlaneRunPlacementRequested::Local,
                _ => ControlPlaneRunPlacementRequested::Auto,
            };
            return ControlPlaneRunPlacement::new(
                format!("unmaterialized-cook-{}", record.run_id),
                requested,
                format!("lab:{runner_id}"),
                "durable Lab admission binding".to_string(),
                None,
            )
            .ok();
        }
    }
    let outcome = record.execution_placement_outcome().filter(|outcome| {
        decision
            .outcome(outcome.effective, outcome.runner_id.clone())
            .as_ref()
            == Some(*outcome)
    });
    let local_fallback = decision.selected == EffectiveExecutionPlacement::Lab
        && outcome
            .as_ref()
            .is_some_and(|outcome| outcome.effective == EffectiveExecutionPlacement::Local);
    let preacceptance = local_fallback
        && record.lab_preacceptance().is_some_and(|receipt| {
            receipt.decision.decision_id == decision.decision_id && receipt.fallback.is_some()
        });
    let runner = decision.runner.as_ref();
    let (decided, reason) = match runner {
        Some(runner) if local_fallback => (
            "local".to_string(),
            if preacceptance {
                format!(
                    "Lab preacceptance failed on {}; fell back to local",
                    runner.runner_id
                )
            } else {
                format!(
                    "routing fell back to local from Lab runner {}",
                    runner.runner_id
                )
            },
        ),
        Some(runner) => (
            format!("lab:{}", runner.runner_id),
            match runner.source {
                homeboy_lab_contract::RunnerSelectionSource::Explicit => {
                    "explicit runner selection"
                }
                homeboy_lab_contract::RunnerSelectionSource::Policy => {
                    "policy selected the Lab runner"
                }
            }
            .to_string(),
        ),
        None => (
            "local".to_string(),
            decision
                .fallback
                .reason
                .as_ref()
                .or(decision.override_authorization.authority.as_ref())
                .cloned()
                .unwrap_or_else(|| format!("{} selected local", decision.policy_id)),
        ),
    };
    // A preacceptance fallback pins the destination before provisioning, not
    // proof of a provider execution. Other outcomes are recorded by routing.
    let ran = (if decided == "local" && (preacceptance || outcome.is_none()) {
        !record.is_runner_backed() && record.provider_executions_consumed() > 0
    } else {
        outcome.is_some()
    })
    .then(|| decided.clone());
    ControlPlaneRunPlacement::new(
        &decision.decision_id,
        match decision.requested {
            Placement::Auto => ControlPlaneRunPlacementRequested::Auto,
            Placement::Local => ControlPlaneRunPlacementRequested::Local,
            Placement::Lab => ControlPlaneRunPlacementRequested::Lab,
            Placement::LabOrLocal => ControlPlaneRunPlacementRequested::LabOrLocal,
        },
        decided,
        reason,
        ran,
    )
    .ok()
}

pub(crate) fn phase(record: &AgentTaskRunRecord) -> Option<String> {
    // Terminal durable failures outrank stale staging/progress and owner hints.
    if matches!(
        record.state(),
        RunExecutionState::Failed | RunExecutionState::PartialFailure
    ) {
        return Some(
            if record.runner_phase().failure().is_object() && !record.has_cook_agent_progress() {
                "pre_execution_failure"
            } else if crate::agent_task_lifecycle::CookRunState::of(record).recoverable {
                "candidate_recoverable"
            } else {
                "failed"
            }
            .to_string(),
        );
    }
    if record.state() == RunExecutionState::CandidateRecoverable
        && record.runner_phase().transport_follow_up_failure.is_some()
        && crate::agent_task_lifecycle::CookRunState::of(record).recoverable
    {
        return Some("candidate_recoverable".to_string());
    }
    if record.is_controller_pre_provider_phase() && record.is_materializing_source() {
        return Some("source_materialization".to_string());
    }
    // A queued execution step, or one parked in `pending_resource_admission`,
    // is waiting on admission, not running gates (#18638).
    if !record.state().is_terminal()
        && record.execution_scheduling().is_some_and(|scheduling| {
            homeboy_core::pending_admission::PendingAdmission::is_pending(
                scheduling.admission_wait(),
            )
        })
    {
        return Some(ADMISSION_PHASE.to_string());
    }
    if record.has_live_execution_step_owner() {
        if record.state() == RunExecutionState::Queued {
            return Some(ADMISSION_PHASE.to_string());
        }
        return Some("promotion_gates".to_string());
    }
    if has_running_provider_execution(record) {
        return Some("provider_execution".to_string());
    }
    if record.owner_process_is_running() {
        if let Some(progress) = record.promotion_progress() {
            return Some(bounded(&progress.phase, STATE_BOUND));
        }
        if record.metadata["cook_progress"]["phase"] == "provider_execution" {
            return Some("provider_execution".to_string());
        }
    }
    record
        .metadata
        .pointer("/cook_progress/phase")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .map(|value| bounded(value, STATE_BOUND))
        .or_else(|| {
            record
                .candidate_adoption
                .as_ref()
                .map(|adoption| bounded(&adoption.phase, STATE_BOUND))
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            record
                .runner_phase()
                .phase
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(|value| bounded(value, STATE_BOUND))
        })
}

fn has_running_provider_execution(record: &AgentTaskRunRecord) -> bool {
    record.state() == RunExecutionState::Running
        && record.metadata["provider_executions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|execution| execution["state"].as_str() == Some("running"))
}

/// Read metadata for the finite stream references recorded at provider launch.
/// No provider content is opened and no artifact directory is enumerated.
fn live_provider_liveness(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
    now: DateTime<Utc>,
) -> Option<ControlPlaneLiveness> {
    if record.state() != RunExecutionState::Running {
        return None;
    }
    let executions = record.metadata["provider_executions"].as_array()?;
    let execution = executions
        .iter()
        .rev()
        .find(|execution| execution["state"].as_str() == Some("running"))?;
    let window_seconds = execution
        .get("task_id")
        .and_then(Value::as_str)
        .and_then(|task_id| {
            plan.and_then(|plan| {
                plan.tasks
                    .iter()
                    .find(|task| task.task_id == task_id)
                    .and_then(|task| task.limits.liveness_timeout_ms)
            })
        })
        .map(|milliseconds| milliseconds.saturating_add(999) / 1_000)
        .unwrap_or_else(|| {
            crate::agent_task_timeout::effective_provider_liveness_timeout_ms(None)
                .saturating_add(999)
                / 1_000
        });
    let started_at = execution
        .get("started_at")
        .and_then(Value::as_str)
        .and_then(parse_timestamp);
    let latest = record.latest_job_progress();
    let (source, observed_at) = match latest {
        Some((source, observed_at)) => (Some(source), Some(observed_at)),
        None => (None, started_at),
    };
    let age_seconds = observed_at
        .map(|observed_at| now.signed_duration_since(observed_at).num_seconds().max(0) as u64)
        .unwrap_or(u64::MAX);
    Some(ControlPlaneLiveness {
        state: if age_seconds <= window_seconds {
            "active"
        } else {
            "silent"
        }
        .to_string(),
        source,
        last_observed_progress_at: observed_at.map(|observed_at| observed_at.to_rfc3339()),
        age_seconds,
        window_seconds,
    })
}

fn parse_timestamp(timestamp: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

fn newest_timestamp(existing: Option<&str>, observed: Option<&str>) -> Option<String> {
    match (
        existing.and_then(parse_timestamp),
        observed.and_then(parse_timestamp),
    ) {
        (Some(existing), Some(observed)) => Some(existing.max(observed).to_rfc3339()),
        (Some(existing), None) => Some(existing.to_rfc3339()),
        (None, Some(observed)) => Some(observed.to_rfc3339()),
        (None, None) => None,
    }
}

fn missing_argument_details(details: &Value) -> Option<Value> {
    details.get("args").map(|args| {
        serde_json::json!({
            "args": homeboy_core::redaction::redact_json(args)
        })
    })
}

/// The projected phase of a Cook whose execution waits on admission.
const ADMISSION_PHASE: &str = "admission";

fn blocker(
    record: &AgentTaskRunRecord,
    delivery: Option<&CookDelivery>,
    step_wait: Option<Value>,
) -> Option<ControlPlaneBlocker> {
    if let Some(wait) = step_wait {
        return Some(ControlPlaneBlocker {
            details: Some(wait.clone()),
            code: wait["reason"].as_str().map(str::to_string),
            message: wait["message"].as_str().unwrap_or_default().to_string(),
            state: Some("waiting".to_string()),
            reason: wait["reason"].as_str().map(str::to_string),
            retry: None,
            daemon: None,
            output: Some(wait.to_string()),
        });
    }
    if let Some(reason) = record.stale_running_reason() {
        return Some(ControlPlaneBlocker {
            details: None,
            code: Some("stale".to_string()),
            message: redacted_bounded(reason, MESSAGE_BOUND),
            state: None,
            reason: None,
            retry: None,
            daemon: None,
            output: None,
        });
    }
    if record.state().is_terminal() {
        if let Some(failure) = record.execution_step_failure() {
            if let Some(message) = failure["message"].as_str() {
                return Some(ControlPlaneBlocker {
                    details: failure["diagnostic"]
                        .get("data")
                        .cloned()
                        .or_else(|| missing_argument_details(&failure["diagnostic"]["details"])),
                    code: failure["diagnostic"]["data"]["wait_reason"]
                        .as_str()
                        .or_else(|| failure["diagnostic"]["code"].as_str())
                        .map(str::to_string),
                    message: homeboy_core::redaction::redact_string(message),
                    state: failure["classification"].as_str().map(str::to_string),
                    reason: Some(redacted_bounded(message, MESSAGE_BOUND)),
                    retry: None,
                    daemon: None,
                    output: None,
                });
            }
        }
    }
    if record.state().is_terminal() {
        if let Some(reason) = record
            .detached_admission()
            .and_then(crate::agent_task_lifecycle::DetachedAdmission::reason)
            .filter(|reason| !reason.trim().is_empty())
        {
            return Some(ControlPlaneBlocker {
                details: None,
                code: Some("detached_handoff_failed".to_string()),
                message: redacted_bounded(reason, MESSAGE_BOUND),
                state: None,
                reason: Some(redacted_bounded(reason, MESSAGE_BOUND)),
                retry: None,
                daemon: None,
                output: None,
            });
        }
    }
    if let Some(admission) = record.unmaterialized_admission() {
        if let Some((state, reason, retry, daemon)) =
            unmaterialized_admission_blocker(record, admission)
        {
            return Some(ControlPlaneBlocker {
                details: Some(crate::agent_task_service::cook_admission_wait(record)),
                code: Some(state.clone()),
                message: reason.clone(),
                state: Some(state),
                reason: Some(reason),
                retry,
                daemon,
                output: None,
            });
        }
    }
    // The current delivery blocker outranks controller failure history, as
    // it does in `diagnose`.
    if let Some(blocker) = delivery.and_then(|delivery| delivery.blocker.as_ref()) {
        return Some(delivery_blocker(blocker));
    }
    // Retain the original failure message even when agent evidence disproves
    // a legacy pre-execution classification.
    let phase = record.runner_phase();
    if let Some(failure) = phase
        .transport_follow_up_failure
        .as_ref()
        .or(phase.pre_execution_failure.as_ref())
    {
        if let Some(message) = failure["message"]
            .as_str()
            .filter(|message| !message.trim().is_empty())
        {
            return Some(ControlPlaneBlocker {
                details: missing_argument_details(&failure["details"]),
                code: failure["error_code"]
                    .as_str()
                    .map(|code| bounded(code, STATE_BOUND)),
                message: homeboy_core::redaction::redact_string(message),
                state: None,
                reason: None,
                retry: None,
                daemon: None,
                output: None,
            });
        }
    }
    if let Some(message) = record
        .metadata
        .pointer("/cook_controller_failure/message")
        .or_else(|| record.metadata.pointer("/cook_controller_failure/detail"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
    {
        return Some(ControlPlaneBlocker {
            details: None,
            code: Some("controller_failure".to_string()),
            message: homeboy_core::redaction::redact_string(message),
            state: None,
            reason: None,
            retry: None,
            daemon: None,
            output: None,
        });
    }
    if matches!(
        record.state(),
        RunExecutionState::Failed | RunExecutionState::PartialFailure
    ) {
        if let Some(stop) = record.resource_guard_stop() {
            return Some(ControlPlaneBlocker {
                details: None,
                code: Some(stop.violation.blocker_code()),
                message: redacted_bounded(&stop.violation.observed_summary(), MESSAGE_BOUND),
                state: None,
                reason: Some(redacted_bounded(&stop.violation.remedy(), MESSAGE_BOUND)),
                retry: None,
                daemon: None,
                output: None,
            });
        }
    }
    record
        .candidate_adoption
        .as_ref()
        .and_then(|adoption| adoption.terminal_error.as_deref())
        .filter(|value| !value.trim().is_empty())
        .map(|message| ControlPlaneBlocker {
            details: None,
            code: Some("adoption".to_string()),
            message: homeboy_core::redaction::redact_string(message),
            state: None,
            reason: None,
            retry: None,
            daemon: None,
            output: None,
        })
}

/// The cause already recorded on a terminal record that has no aggregate
/// outcome to explain it: the authoritative runner job's own failure for a
/// projected Lab offload, or the cancellation provenance for a cancelled run.
/// Without it these terminal states read as "no failure diagnostic was
/// recorded" although the evidence is on the record.
fn superseded_blocker(successor: &str) -> ControlPlaneBlocker {
    let message = redacted_bounded(&format!("superseded by {successor}"), MESSAGE_BOUND);
    ControlPlaneBlocker {
        details: Some(serde_json::json!({ "superseded_by": successor })),
        code: Some("superseded".to_string()),
        message,
        state: None,
        reason: None,
        retry: None,
        daemon: None,
        output: None,
    }
}

fn cook_outcome_blocker(record: &AgentTaskRunRecord) -> Option<ControlPlaneBlocker> {
    let outcome = crate::agent_task_service::CookOutcome::from_run_metadata(&record.metadata)?;
    let status = outcome.status.filter(|status| !status.is_in_flight())?;
    // The candidate projection already gives this outcome a more useful
    // explanation and points to the agent's review summary.
    if status
        == homeboy_core::cook_status::CookStatus::Gate(
            homeboy_core::cook_status::GateVerdict::NoChanges,
        )
        && outcome.stop_reason.is_none()
    {
        return None;
    }
    let message = outcome
        .stop_reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
        .map(|reason| format!("{status}: {reason}"))
        .unwrap_or_else(|| format!("Cook ended as {status}; inspect execution evidence"));
    Some(ControlPlaneBlocker {
        code: Some(format!("outcome.{status}")),
        message: redacted_bounded(&message, MESSAGE_BOUND),
        details: None,
        state: None,
        reason: None,
        retry: None,
        daemon: None,
        output: None,
    })
}

fn recorded_terminal_cause_blocker(record: &AgentTaskRunRecord) -> Option<ControlPlaneBlocker> {
    match record.state() {
        RunExecutionState::Failed | RunExecutionState::PartialFailure => {
            runner_job_failure_blocker(record)
        }
        RunExecutionState::Cancelled => cancellation_blocker(record),
        _ => None,
    }
}

/// The failing runner job's error event: the remote command's own envelope
/// diagnostic when it printed one, else the error with its stderr tail.
pub(crate) fn runner_job_failure_blocker(
    record: &AgentTaskRunRecord,
) -> Option<ControlPlaneBlocker> {
    const STDERR_TAIL_LINES: usize = 5;
    let terminal = record.runner_job_terminal()?;
    let data = terminal.error_data()?;
    let details = &data["error_details"];
    let envelope = terminal.error_command_envelope();
    let declared = envelope.as_ref().and_then(|envelope| {
        let message = envelope["diagnostics"]["message"]
            .as_str()
            .or_else(|| envelope["summary"].as_str())?
            .trim();
        (!message.is_empty()).then(|| {
            (
                envelope["diagnostics"]["code"].as_str().map(str::to_string),
                message.to_string(),
            )
        })
    });
    // A dependency or tool step records the stderr of the command that
    // actually failed under its diagnostic cause; it explains more than the
    // outer command's progress stream.
    let cause_stderr = envelope
        .as_ref()
        .and_then(|envelope| envelope["diagnostics"]["details"]["cause"]["stderr"].as_str());
    let stderr_tail = cause_stderr.or(details["stderr"].as_str()).map(|stderr| {
        let lines = stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("HOMEBOY_PROGRESS "))
            .collect::<Vec<_>>();
        lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..].join("\n")
    });
    let (code, message) = match declared {
        Some(declared) => declared,
        None => {
            let error = data["error"].as_str().unwrap_or("runner job failed").trim();
            let mut message = match details["exit_code"].as_i64() {
                Some(code) => format!("{error} (exit {code})"),
                None => error.to_string(),
            };
            if let Some(tail) = stderr_tail.as_deref().filter(|tail| !tail.is_empty()) {
                message.push_str(": ");
                message.push_str(tail);
            }
            (None, message)
        }
    };
    let code = code.or_else(|| data["error_code"].as_str().map(str::to_string));
    Some(ControlPlaneBlocker {
        details: Some(serde_json::json!({
            "exit_code": details["exit_code"],
            "error_code": data["error_code"],
            "runner_job_id": record.runner_job_id(),
            "stderr_tail": stderr_tail.map(|tail| homeboy_core::redaction::redact_string(&tail)),
        })),
        code: code.map(|code| bounded(&code, STATE_BOUND)),
        message: redacted_bounded(&message, MESSAGE_BOUND),
        state: None,
        reason: None,
        retry: None,
        daemon: None,
        output: None,
    })
}

/// Who cancelled the run and why, including the Cook that superseded it.
fn cancellation_blocker(record: &AgentTaskRunRecord) -> Option<ControlPlaneBlocker> {
    let cancellation = record.cancellation()?;
    let provenance = cancellation.provenance.as_ref().unwrap_or(&Value::Null);
    let reason = provenance["reason"]
        .as_str()
        .or(cancellation.reason.as_deref())
        .map(str::trim)
        .filter(|reason| !reason.is_empty())?;
    let mut message = match provenance["actor"].as_str() {
        Some(actor) => format!("cancelled by {actor}: {}", reason.replace('_', " ")),
        None => format!("cancelled: {}", reason.replace('_', " ")),
    };
    let superseded = record.active_cook_workspace_owner();
    if let Some(owner) = superseded {
        message.push_str(&format!(
            " (active Cook `{}` owns `{}`)",
            owner.cook_id, owner.worktree
        ));
    }
    Some(ControlPlaneBlocker {
        details: Some(serde_json::json!({
            "cancel_reason": reason,
            "recovery_action": provenance["recovery_action"],
            "superseded_by_active_cook": superseded,
        })),
        code: Some(format!(
            "cancelled.{}",
            provenance["cause"].as_str().unwrap_or("recorded")
        )),
        message: redacted_bounded(&message, MESSAGE_BOUND),
        state: None,
        reason: None,
        retry: None,
        daemon: None,
        output: None,
    })
}

/// Preserve the first non-success outcome's own classification and first
/// diagnostic. No second reason is stored: this fills the shared blocker.
fn recorded_failure_blocker(
    aggregate: &crate::agent_task_schedule::AgentTaskAggregate,
) -> Option<ControlPlaneBlocker> {
    use crate::agent_task::{
        AgentTaskFailureClassification as Class, AgentTaskOutcomeStatus as Status,
    };
    let outcome = aggregate
        .outcomes
        .iter()
        .find(|outcome| !matches!(outcome.status, Status::Succeeded | Status::NoOp))?;
    let diagnostic = outcome.diagnostics.first();
    let class = outcome
        .failure_classification
        .and_then(|class| serde_json::to_value(class).ok())
        .and_then(|value| value.as_str().map(str::to_string))
        .or_else(|| diagnostic.map(|diagnostic| diagnostic.class.clone()))
        .unwrap_or_else(|| outcome.status.as_str().to_string());
    let detail = diagnostic
        .map(|diagnostic| diagnostic.message.as_str())
        .or(outcome.summary.as_deref())
        .filter(|message| !message.trim().is_empty())
        .unwrap_or("no diagnostic was recorded");
    let timeout = outcome
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.class == "timeout")
        .map(|diagnostic| diagnostic.message.as_str());
    let message = match timeout {
        Some(timeout) if timeout != detail => format!("{class}: {detail} ({timeout})"),
        _ => format!("{class}: {detail}"),
    };
    let action = if outcome.status == Status::CandidateRecoverable {
        "recover the harvested candidate through controller gates; do not rerun the provider"
    } else if detail.contains("No API key found")
        || outcome.failure_classification == Some(Class::ProviderCredentialsExhausted)
    {
        "configure credentials for the resolved provider or select a credentialed route before retrying"
    } else if diagnostic.is_some_and(|diagnostic| diagnostic.class.contains("harvest")) {
        "inspect and recover the harvested candidate and its Lab snapshot provenance before retrying; do not rerun the provider blindly"
    } else {
        match outcome.failure_classification {
            Some(Class::Timeout) => "raise the provider timeout or retry with a different route",
            Some(Class::Stalled) => "retry with a different provider route; inspect the provider process for missing progress",
            Some(Class::Provider | Class::Transient | Class::RateLimited | Class::ProviderAccountBlocked | Class::ProviderQuotaExhausted | Class::ProviderBillingBlocked) => "inspect the provider diagnostic and retry with a different available route",
            _ => "inspect the recorded diagnostic and execution evidence before retrying",
        }
    };
    Some(ControlPlaneBlocker {
        details: None,
        code: Some(bounded(&format!("outcome.{class}"), STATE_BOUND)),
        message: redacted_bounded(&message, MESSAGE_BOUND),
        state: Some(outcome.status.as_str().to_string()),
        reason: Some(action.to_string()),
        retry: None,
        daemon: None,
        output: None,
    })
}

fn unmaterialized_admission_blocker(
    record: &AgentTaskRunRecord,
    admission: &crate::agent_task_lifecycle::UnmaterializedAdmission,
) -> Option<(
    String,
    String,
    Option<ControlPlaneAdmissionRetry>,
    Option<ControlPlaneBlockerDaemon>,
)> {
    use crate::agent_task_lifecycle::UnmaterializedAdmissionState as State;
    // Once a live step leaves the queue, its current wait (if any) is
    // authoritative, not the readiness snapshot taken at submission.
    if record.state() != RunExecutionState::Queued && record.has_live_execution_step_owner() {
        return None;
    }
    if !matches!(
        admission.state,
        State::Queued | State::BlockedRunnerUnavailable | State::BlockedRunnerStale
    ) {
        return None;
    }
    let state = admission.state.as_str();
    let reason = Some(admission.reason.as_str())
        .filter(|reason| !reason.trim().is_empty())
        .map(|reason| redacted_bounded(reason, MESSAGE_BOUND))
        .unwrap_or_else(|| redacted_bounded(state, MESSAGE_BOUND));
    let scheduling = record.execution_scheduling();
    let attempts = scheduling.map_or(0, |scheduling| scheduling.recovery_failures);
    let max_attempts = 20;
    let next_attempt_at = scheduling.and_then(|scheduling| scheduling.next_attempt_at.clone());
    let disposition = if attempts >= max_attempts {
        ControlPlaneAdmissionRetryDisposition::Exhausted
    } else {
        ControlPlaneAdmissionRetryDisposition::AutomaticReconciliationScheduled
    };
    // The scheduled reconciliation runs on the local controller daemon, so the
    // admission's own freshness report decides whether waiting can ever
    // schedule the work (#16181). An exhausted budget names no daemon: nothing
    // is waiting on scheduling anymore.
    let daemon = (disposition
        == ControlPlaneAdmissionRetryDisposition::AutomaticReconciliationScheduled)
        .then(crate::agent_task_service::scheduling_daemon_evidence)
        .flatten();
    Some((
        state.to_string(),
        reason,
        Some(ControlPlaneAdmissionRetry {
            policy: "bounded_exponential".to_string(),
            attempts,
            max_attempts,
            next_attempt_at,
            disposition,
        }),
        daemon,
    ))
}

/// Actions that queue daemon-scheduled work start the local controller daemon
/// (#17506) and carry its blocker only when it cannot be started (#16181).
/// The scheduling fence an admission reconciliation leaves on the run.
fn scheduling_reconciliation(record: &crate::agent_task_lifecycle::AgentTaskRunRecord) -> Value {
    serde_json::to_value(record.execution_scheduling()).unwrap_or(Value::Null)
}

fn with_scheduling_blocker(mut data: Value) -> Value {
    if let Some(blocker) = crate::agent_task_service::ensure_scheduling_daemon() {
        data["blocker"] = blocker;
    }
    data
}

fn owner(record: &AgentTaskRunRecord) -> ControlPlaneOwner {
    if record.is_controller_pre_provider_phase() {
        return ControlPlaneOwner {
            kind: "local_controller".to_string(),
            id: "local_controller".to_string(),
        };
    }
    match record.runner_id() {
        Some(runner_id) => ControlPlaneOwner {
            kind: "runner".to_string(),
            id: bounded(runner_id, ID_BOUND),
        },
        None => ControlPlaneOwner {
            kind: "local_controller".to_string(),
            id: "local_controller".to_string(),
        },
    }
}

fn runtime(record: &AgentTaskRunRecord) -> Option<ControlPlaneRuntime> {
    record
        .metadata
        .pointer("/controller_runtime/originating/build_identity")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .map(|value| ControlPlaneRuntime {
            build_identity: redacted_bounded(value, MESSAGE_BOUND),
        })
}

fn assigned_provider(record: &AgentTaskRunRecord) -> Option<ControlPlaneProviderSummary> {
    let model = executed_provider_model(record);
    if let Some(evidence) = record.latest_executor_evidence.as_ref() {
        return Some(ControlPlaneProviderSummary {
            id: bounded(&evidence.backend, ID_BOUND),
            state: None,
            session: evidence
                .provider_run_id
                .as_deref()
                .and_then(|id| ProviderSessionId::new(id).ok()),
            model,
        });
    }
    if let Some(handle) = record.provider_handles.first() {
        return Some(ControlPlaneProviderSummary {
            id: bounded(&handle.backend, ID_BOUND),
            state: handle.state.as_ref().map(|state| {
                bounded(
                    &serde_json::to_value(state)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_string))
                        .unwrap_or_else(|| "unknown".to_string()),
                    STATE_BOUND,
                )
            }),
            session: ProviderSessionId::new(&handle.provider_run_id).ok(),
            model,
        });
    }
    record
        .metadata
        .get("provider_executions")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .find(|execution| {
            execution.get("state").and_then(|value| value.as_str()) == Some("running")
        })
        .and_then(|execution| {
            let id = execution.get("backend").and_then(|value| value.as_str())?;
            Some(ControlPlaneProviderSummary {
                id: bounded(id, ID_BOUND),
                state: Some("running".to_string()),
                session: execution
                    .get("provider_run_id")
                    .and_then(|value| value.as_str())
                    .and_then(|id| ProviderSessionId::new(id).ok()),
                model,
            })
        })
}

/// The model this run's provider actually dispatched with (#15854).
///
/// The durable execution ledger records the admitted route at reservation, so
/// its latest entry names the readiness-bound model, not rotation entry 0.
/// Planned routes and executor evidence fall back to the compiled request's
/// configured primary when nothing ran, so they are not execution facts and a
/// run that never dispatched names no model.
fn executed_provider_model(record: &AgentTaskRunRecord) -> Option<String> {
    let non_empty = |model: &str| (!model.trim().is_empty()).then(|| bounded(model, ID_BOUND));
    record
        .metadata
        .get("provider_executions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .rev()
        .find_map(|execution| {
            execution
                .get("model")
                .and_then(Value::as_str)
                .and_then(non_empty)
        })
        .or_else(|| {
            record.provider_handles.iter().find_map(|handle| {
                handle
                    .metadata
                    .get("model")
                    .and_then(Value::as_str)
                    .and_then(non_empty)
            })
        })
}

/// What a live promotion owner is doing right now: the gate (or phase), its
/// latest output line, and how long the phase has run.
fn live_promotion_progress(record: &AgentTaskRunRecord, now: DateTime<Utc>) -> Option<String> {
    if !record.owner_process_is_running() {
        return None;
    }
    promotion_progress_line(record, now)
}

/// The recorded promotion progress as one line, without checking its owner.
fn promotion_progress_line(record: &AgentTaskRunRecord, now: DateTime<Utc>) -> Option<String> {
    let progress = record.promotion_progress()?;
    if !progress.active {
        return None;
    }
    fn text(value: Option<&str>) -> Option<&str> {
        value.map(str::trim).filter(|value| !value.is_empty())
    }
    let subject = text(progress.gate.as_deref()).or_else(|| text(Some(&progress.phase)))?;
    let latest = text(progress.output_tail.as_deref())
        .and_then(|tail| {
            tail.lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
        })
        .or_else(|| text(progress.detail.as_deref()));
    let elapsed = text(progress.started_at.as_deref())
        .and_then(|started| DateTime::parse_from_rfc3339(started).ok())
        .map(|started| (now - started.with_timezone(&Utc)).num_seconds().max(0) as u64);
    let mut line = match latest {
        Some(latest) => format!("{subject}: {latest}"),
        None => subject.to_string(),
    };
    if let Some(elapsed) = elapsed {
        line.push_str(&format!(" ({}m{:02}s)", elapsed / 60, elapsed % 60));
    }
    Some(redacted_bounded(&line, MESSAGE_BOUND))
}

/// The run's last owner write. Every owner progress write stamps the record's
/// `updated_at`, so that timestamp is the heartbeat; the progress and adoption
/// timestamps cover a record written without one.
fn heartbeat_at(record: &AgentTaskRunRecord) -> Option<String> {
    record
        .updated_at
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            record
                .promotion_progress()
                .and_then(|progress| progress.updated_at.as_deref())
                .map(str::to_string)
        })
        .or_else(|| {
            record
                .metadata
                .pointer("/cook_progress/updated_at")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            record
                .candidate_adoption
                .as_ref()
                .map(|adoption| adoption.heartbeat_at.clone())
                .filter(|value| !value.trim().is_empty())
        })
}

/// The delivery blocker projected into the existing contract field: `reason`
/// carries the next legal action, as it does for resource-guard stops.
fn delivery_blocker(blocker: &CookDeliveryBlocker) -> ControlPlaneBlocker {
    ControlPlaneBlocker {
        details: None,
        code: Some(blocker.code.as_str().to_string()),
        message: homeboy_core::redaction::redact_string(&blocker.message),
        state: None,
        reason: blocker
            .next_action
            .as_deref()
            .map(|action| redacted_bounded(action, MESSAGE_BOUND)),
        retry: None,
        daemon: None,
        output: blocker
            .output
            .as_deref()
            .filter(|output| !output.trim().is_empty())
            .map(|output| redacted_bounded(output, GATE_OUTPUT_BOUND)),
    }
}

fn candidate(
    record: &AgentTaskRunRecord,
    delivery: Option<&CookDelivery>,
) -> Option<ControlPlaneStateSummary> {
    if let Some(adoption) = record.candidate_adoption.as_ref() {
        return Some(ControlPlaneStateSummary {
            id: nonempty_bounded(&adoption.candidate_sha, ID_BOUND),
            state: bounded(&adoption.state, STATE_BOUND),
        });
    }
    if let Some(candidate) = delivery.and_then(|delivery| delivery.candidate.as_ref()) {
        return Some(ControlPlaneStateSummary {
            id: candidate
                .task_id
                .as_deref()
                .and_then(|task| nonempty_bounded(task, ID_BOUND)),
            state: promotion_label(candidate.promotion),
        });
    }
    if matches!(record.state(), RunExecutionState::CandidateRecoverable) {
        return record
            .artifact_refs
            .iter()
            .find(|artifact| artifact.kind == "patch")
            .map(|artifact| ControlPlaneStateSummary {
                id: nonempty_redacted_bounded(
                    artifact.label.as_deref().unwrap_or(&artifact.task_id),
                    ID_BOUND,
                ),
                state: "patch_available".to_string(),
            });
    }
    None
}

fn gates(
    record: &AgentTaskRunRecord,
    delivery: Option<&CookDelivery>,
) -> Vec<ControlPlaneStateSummary> {
    let mut gates: Vec<ControlPlaneStateSummary> = delivery
        .map(|delivery| delivery.gates.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|gate| ControlPlaneStateSummary {
            id: gate
                .id
                .as_deref()
                .and_then(|id| nonempty_bounded(id, ID_BOUND)),
            state: gate_label(gate.state),
        })
        .take(GATE_BOUND)
        .collect();
    if record.owner_process_is_running() {
        if let Some(gate) = record
            .promotion_progress()
            .and_then(|progress| progress.gate.as_deref())
            .filter(|gate| !gate.trim().is_empty())
        {
            if !gates
                .iter()
                .any(|candidate| candidate.id.as_deref() == Some(gate))
            {
                gates.insert(
                    0,
                    ControlPlaneStateSummary {
                        id: nonempty_bounded(gate, ID_BOUND),
                        state: "running".to_string(),
                    },
                );
                gates.truncate(GATE_BOUND);
            }
        }
    }
    gates
}

fn gate_label(status: AgentTaskGateStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn publication(delivery: &CookDelivery) -> Option<ControlPlaneStateSummary> {
    let publication = delivery.publication.as_ref()?;
    if publication.status.is_empty() {
        return None;
    }
    Some(ControlPlaneStateSummary {
        id: publication
            .pr_url
            .clone()
            .or_else(|| publication.pr_identity())
            .and_then(|identity| nonempty_redacted_bounded(&identity, MESSAGE_BOUND)),
        state: bounded(&publication.status, STATE_BOUND),
    })
}

fn evidence_refs(record: &AgentTaskRunRecord) -> Vec<ControlPlaneEvidenceRef> {
    record
        .latest_executor_evidence
        .iter()
        .flat_map(|evidence| evidence.refs())
        .map(|evidence| {
            let kind = redacted_bounded(&evidence.kind, STATE_BOUND);
            let uri = redacted_reference_uri(&evidence.uri, URI_BOUND);
            ControlPlaneEvidenceRef {
                id: stable_reference_id("evidence", &[&kind, &uri]),
                kind,
                uri,
            }
        })
        .take(REF_BOUND)
        .collect()
}

fn artifact_refs(record: &AgentTaskRunRecord) -> Vec<ControlPlaneEvidenceRef> {
    record
        .artifact_refs
        .iter()
        .map(|artifact| {
            let task_id = redacted_bounded(&artifact.task_id, ID_BOUND);
            let kind = redacted_bounded(&artifact.kind, STATE_BOUND);
            let uri = redacted_reference_uri(&artifact.uri, URI_BOUND);
            let role = artifact
                .role
                .as_deref()
                .map(|role| redacted_bounded(role, STATE_BOUND))
                .unwrap_or_default();
            let semantic_key = artifact
                .semantic_key
                .as_deref()
                .map(|key| redacted_bounded(key, ID_BOUND))
                .unwrap_or_default();
            ControlPlaneEvidenceRef {
                id: stable_reference_id("artifact", &[&task_id, &kind, &uri, &role, &semantic_key]),
                kind,
                uri,
            }
        })
        .take(REF_BOUND)
        .collect()
}

fn compact_status_artifact_refs(
    artifacts: Vec<ControlPlaneEvidenceRef>,
) -> Vec<ControlPlaneEvidenceRef> {
    let mut seen = std::collections::HashSet::new();
    artifacts
        .into_iter()
        .filter(|artifact| seen.insert(artifact.id.clone()))
        .take(STATUS_ARTIFACT_REF_BOUND)
        .collect()
}

fn bounded(value: &str, max: usize) -> String {
    let mut chars = value.chars();
    let truncated: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        truncated
    } else {
        value.to_string()
    }
}

fn stable_reference_id(prefix: &str, parts: &[&str]) -> String {
    let digest = homeboy_engine_primitives::content_hash::sha256_hex(parts.join("\0").as_bytes());
    format!("{prefix}-{}", &digest[..32])
}

fn redacted_reference_uri(value: &str, max: usize) -> String {
    if let Some(reference) = crate::agent_task_service::selected_artifact_reference_uri(value)
        .or_else(|| crate::agent_task_service::selected_runner_evidence_uri(value))
    {
        // Truncating a selector changes its identity. Only emit the complete
        // owned locator; other references retain the bounded collection form.
        if reference.chars().count() <= max {
            return reference;
        }
    }
    let without_fragment = value.split_once('#').map_or(value, |(uri, _)| uri);
    bounded(
        &homeboy_core::redaction::RedactionPolicy::default().redact_url(without_fragment),
        max,
    )
}

fn nonempty_bounded(value: &str, max: usize) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| bounded(trimmed, max))
}

pub(crate) fn redacted_bounded(value: &str, max: usize) -> String {
    bounded(&homeboy_core::redaction::redact_string(value), max)
}

fn nonempty_redacted_bounded(value: &str, max: usize) -> Option<String> {
    nonempty_bounded(&homeboy_core::redaction::redact_string(value), max)
}

fn is_run_not_found(error: &homeboy_core::Error) -> bool {
    error.code == homeboy_core::ErrorCode::ValidationInvalidArgument
        && error.message.contains("not found")
}

fn generic_observation_run(
    store: &homeboy_core::observation::ObservationStore,
    record: &homeboy_core::observation::RunRecord,
) -> Result<ControlPlaneRun, ControlPlaneError> {
    let mut resource = generic_observation_run_summary(store, record)?;
    resource.action_eligibility = record
        .metadata_json
        .pointer("/control_plane/actions")
        .cloned()
        .map(|actions| {
            serde_json::from_value(actions).map(|actions| {
                let mut report =
                    homeboy_control_plane_contract::ControlPlaneActionEligibilityReport::new(
                        resource.run.clone(),
                    );
                report.actions = actions;
                report
            })
        })
        .transpose()
        .map_err(|error| {
            ControlPlaneError::invalid_argument(format!(
                "generic control-plane action eligibility is invalid: {error}"
            ))
        })?;
    Ok(resource)
}

/// Run-list row for a generic observation run; omits `action_eligibility`.
fn generic_observation_run_summary(
    store: &homeboy_core::observation::ObservationStore,
    record: &homeboy_core::observation::RunRecord,
) -> Result<ControlPlaneRun, ControlPlaneError> {
    let run = RunId::new(&record.id)
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?;
    let mut resource = ControlPlaneRun::new(run);
    resource.mission = store
        .get_run_mission(&record.id)
        .map_err(map_lifecycle_error)?
        .map(MissionId::new)
        .transpose()
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?;
    resource.state = generic_observation_state(&record.status);
    resource.phase = record
        .metadata_json
        .pointer("/control_plane/phase")
        .and_then(Value::as_str)
        .and_then(|value| nonempty_redacted_bounded(value, STATE_BOUND));
    resource.created_at = record.started_at.clone();
    resource.updated_at = record
        .finished_at
        .clone()
        .or_else(|| Some(record.started_at.clone()));
    resource.finished_at = record.finished_at.clone();
    resource.blocker = record
        .metadata_json
        .pointer("/control_plane/blocker")
        .and_then(Value::as_str)
        .map(|message| ControlPlaneBlocker {
            details: None,
            code: None,
            message: homeboy_core::redaction::redact_string(message),
            state: None,
            reason: None,
            retry: None,
            daemon: None,
            output: None,
        });
    resource.artifacts = generic_observation_artifacts(record);
    Ok(resource)
}

fn generic_observation_state(status: &str) -> ControlPlaneState {
    homeboy_core::observation::RunStatus::from_label(status)
        .map(homeboy_core::observation::RunStatus::control_plane_state)
        .unwrap_or(ControlPlaneState::Unknown)
}

fn generic_task_state(value: &str) -> ControlPlaneState {
    match value {
        "queued" => ControlPlaneState::Queued,
        "blocked" => ControlPlaneState::Blocked,
        "running" => ControlPlaneState::Running,
        "succeeded" => ControlPlaneState::Succeeded,
        "partial_failure" => ControlPlaneState::PartialFailure,
        "failed" => ControlPlaneState::Failed,
        "cancelled" => ControlPlaneState::Cancelled,
        "timed_out" => ControlPlaneState::TimedOut,
        "skipped" => ControlPlaneState::Skipped,
        _ => ControlPlaneState::Unknown,
    }
}

fn generic_observation_artifacts(
    record: &homeboy_core::observation::RunRecord,
) -> Vec<ControlPlaneEvidenceRef> {
    record
        .metadata_json
        .pointer("/control_plane/artifacts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(REF_BOUND)
        .filter_map(|artifact| {
            Some(ControlPlaneEvidenceRef {
                id: nonempty_redacted_bounded(artifact.get("id")?.as_str()?, ID_BOUND)?,
                kind: nonempty_redacted_bounded(artifact.get("kind")?.as_str()?, STATE_BOUND)?,
                uri: nonempty_bounded(artifact.get("uri")?.as_str()?, URI_BOUND)
                    .map(|uri| redacted_reference_uri(&uri, URI_BOUND))?,
            })
        })
        .collect()
}

fn generic_observation_tasks(
    store: &homeboy_core::observation::ObservationStore,
    record: &homeboy_core::observation::RunRecord,
) -> Result<Vec<ControlPlaneTask>, ControlPlaneError> {
    let run = RunId::new(&record.id)
        .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?;
    let mission = store
        .get_run_mission(&record.id)
        .map_err(map_lifecycle_error)?
        .ok_or_else(|| {
            ControlPlaneError::not_found(format!("control-plane run not found: {}", record.id))
        })?;
    let mission = Some(
        MissionId::new(mission)
            .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
    );
    let mut tasks = record
        .metadata_json
        .pointer("/control_plane/tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|task| {
            let task_id = task.get("id").and_then(Value::as_str).ok_or_else(|| {
                ControlPlaneError::invalid_argument("generic control-plane task is missing its id")
            })?;
            Ok(ControlPlaneTask {
                schema: CONTROL_PLANE_TASK_SCHEMA.to_string(),
                mission: mission.clone(),
                run: run.clone(),
                task: TaskId::new(task_id)
                    .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
                state: generic_task_state(
                    task.get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown"),
                ),
            })
        })
        .collect::<Result<Vec<_>, ControlPlaneError>>()?;
    tasks.sort_by(|left, right| left.task.as_str().cmp(right.task.as_str()));
    if tasks.windows(2).any(|pair| pair[0].task == pair[1].task) {
        return Err(ControlPlaneError::invalid_argument(format!(
            "run {} contains duplicate task identities",
            record.id
        )));
    }
    Ok(tasks)
}

fn generic_observation_task(
    store: &homeboy_core::observation::ObservationStore,
    record: &homeboy_core::observation::RunRecord,
    requested: &TaskId,
) -> Result<ControlPlaneTask, ControlPlaneError> {
    generic_observation_tasks(store, record)?
        .into_iter()
        .find(|task| &task.task == requested)
        .ok_or_else(|| {
            ControlPlaneError::not_found(format!(
                "task not found in run {}: {requested}",
                record.id
            ))
        })
}

fn generic_observation_attempt(
    store: &homeboy_core::observation::ObservationStore,
    record: &homeboy_core::observation::RunRecord,
    task: &TaskId,
) -> Result<ControlPlaneAttempt, ControlPlaneError> {
    let task_resource = generic_observation_task(store, record, task)?;
    Ok(ControlPlaneAttempt {
        schema: CONTROL_PLANE_ATTEMPT_SCHEMA.to_string(),
        run: task_resource.run.clone(),
        task: task.clone(),
        attempt: AttemptId::new(format!("{}:{task}:attempt-1", record.id))
            .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
        attempt_number: 1,
        state: task_resource.state,
        started_at: record.started_at.clone(),
        finished_at: record.finished_at.clone(),
        execution: Some(
            ExecutionId::new(format!("{}:{task}:attempt-1:execution", record.id))
                .map_err(|error| ControlPlaneError::invalid_argument(error.to_string()))?,
        ),
    })
}

fn generic_observation_execution(
    store: &homeboy_core::observation::ObservationStore,
    record: &homeboy_core::observation::RunRecord,
    task: &TaskId,
) -> Result<ControlPlaneExecution, ControlPlaneError> {
    let attempt = generic_observation_attempt(store, record, task)?;
    Ok(ControlPlaneExecution {
        schema: CONTROL_PLANE_EXECUTION_SCHEMA.to_string(),
        run: attempt.run,
        task: attempt.task,
        attempt: attempt.attempt,
        execution: attempt.execution.expect("generic attempt has execution"),
        state: attempt.state,
        started_at: attempt.started_at,
        finished_at: attempt.finished_at,
    })
}

/// The one canonical run read: generic observation run, or agent-task
/// lifecycle record. Every control-plane read
/// of a single run, from the CLI or the daemon, resolves through here.
fn canonical_run(
    requested_id: &RunId,
) -> Result<(ControlPlaneRun, ProjectedCookRecoveryPlan), ControlPlaneError> {
    let store = AgentTaskLifecycleStore::from_environment()
        .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
    let observation = store
        .open_observation_readonly()
        .map_err(map_lifecycle_error)?;
    if let Some(record) = observation
        .get_run(requested_id.as_str())
        .map_err(map_lifecycle_error)?
    {
        if record.kind != "agent-task" {
            if observation
                .get_run_mission(&record.id)
                .map_err(map_lifecycle_error)?
                .is_none()
            {
                return Err(ControlPlaneError::not_found(format!(
                    "control-plane run not found: {requested_id}"
                )));
            }
            return Ok((generic_observation_run(&observation, &record)?, None));
        }
    }
    OrchestrationService::new(LifecycleStoreLookup::new(store)).run_projection(requested_id, false)
}

struct RegisteredProvider;

impl ControlPlaneProvider for RegisteredProvider {
    fn capabilities(&self) -> ControlPlaneCapabilities {
        OrchestrationService::<LifecycleStoreLookup>::capabilities()
    }

    fn authorize_extension_execution(
        &self,
        extension_id: &str,
        run: &RunId,
        task: &TaskId,
    ) -> Result<bool, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let plan = store
            .read_controller_plan(run.as_str())
            .map_err(map_lifecycle_error)?;
        let request = plan
            .tasks
            .iter()
            .find(|request| request.task_id == task.as_str())
            .ok_or_else(|| {
                ControlPlaneError::not_found(format!(
                    "control-plane task not found in run {run}: {task}"
                ))
            })?;
        Ok(plan
            .metadata
            .pointer(&format!(
                "/control_plane/extension_owners/{}",
                request.task_id.replace('~', "~0").replace('/', "~1")
            ))
            .and_then(Value::as_str)
            == Some(extension_id))
    }

    fn run(&self, requested_id: &RunId) -> Result<ControlPlaneRun, ControlPlaneError> {
        canonical_run(requested_id).map(|(run, _)| run)
    }

    fn mission(&self, requested_id: &MissionId) -> Result<ControlPlaneMission, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store)).mission(requested_id)
    }

    fn missions(
        &self,
        request: &ControlPlaneMissionListRequest,
    ) -> Result<ControlPlaneMissionPage, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store)).missions(request)
    }

    fn runs(
        &self,
        request: &ControlPlaneRunListRequest,
    ) -> Result<ControlPlaneRunPage, ControlPlaneError> {
        request.validate()?;
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let decoded = request.cursor.as_ref().map(decode_run_cursor).transpose()?;
        if let Some((_, cursor_mission)) = &decoded {
            if cursor_mission.as_ref() != request.mission.as_ref() {
                return Err(ControlPlaneError::invalid_argument(
                    "control-plane run cursor does not match the mission filter",
                ));
            }
        }
        let after = decoded.map(|(position, _)| homeboy_core::observation::RunCursor {
            started_at: position.started_at,
            id: position.run_id,
        });
        let observation = store
            .open_observation_readonly()
            .map_err(map_lifecycle_error)?;
        let page = if let Some(mission) = request.mission.as_ref() {
            observation.list_mission_runs_page(
                mission.as_str(),
                after.as_ref(),
                request.limit as usize,
            )
        } else {
            observation.list_control_plane_runs_page(after.as_ref(), request.limit as usize)
        }
        .map_err(map_lifecycle_error)?;
        let lookup = LifecycleStoreLookup::new(store);
        let runs = page
            .runs
            .iter()
            .map(|record| {
                if record.kind == "agent-task" {
                    let snapshot = lookup.exact(&record.id)?;
                    project_snapshot(&snapshot, true)
                } else {
                    generic_observation_run_summary(&observation, record)
                }
            })
            .collect::<Result<Vec<_>, ControlPlaneError>>()?;
        let next_cursor = page
            .next_cursor
            .as_ref()
            .map(|cursor| {
                encode_run_cursor(
                    &RunPagePosition {
                        started_at: cursor.started_at.clone(),
                        run_id: cursor.id.clone(),
                    },
                    request.mission.as_ref(),
                )
            })
            .transpose()?;
        Ok(ControlPlaneRunPage {
            schema: CONTROL_PLANE_RUN_PAGE_SCHEMA.to_string(),
            runs,
            has_more: next_cursor.is_some(),
            next_cursor,
        })
    }

    fn task(&self, run: &RunId, task: &TaskId) -> Result<ControlPlaneTask, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let observation = store
            .open_observation_readonly()
            .map_err(map_lifecycle_error)?;
        if let Some(record) = observation
            .get_run(run.as_str())
            .map_err(map_lifecycle_error)?
        {
            if record.kind != "agent-task" {
                return generic_observation_task(&observation, &record, task);
            }
        }
        OrchestrationService::new(LifecycleStoreLookup::new(store)).task(run, task)
    }

    fn tasks(
        &self,
        run: &RunId,
        request: &ControlPlaneTaskListRequest,
    ) -> Result<ControlPlaneTaskPage, ControlPlaneError> {
        request.validate()?;
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let observation = store
            .open_observation_readonly()
            .map_err(map_lifecycle_error)?;
        if let Some(record) = observation
            .get_run(run.as_str())
            .map_err(map_lifecycle_error)?
        {
            if record.kind != "agent-task" {
                let after = request
                    .cursor
                    .as_ref()
                    .map(|cursor| decode_task_cursor(cursor, run))
                    .transpose()?;
                let mut tasks = generic_observation_tasks(&observation, &record)?;
                if let Some(after) = after {
                    tasks.retain(|task| task.task.as_str() > after.as_str());
                }
                let has_more = tasks.len() > request.limit as usize;
                tasks.truncate(request.limit as usize);
                let next_cursor = has_more
                    .then(|| tasks.last().map(|task| encode_task_cursor(run, &task.task)))
                    .flatten()
                    .transpose()?;
                return Ok(ControlPlaneTaskPage {
                    schema: CONTROL_PLANE_TASK_PAGE_SCHEMA.to_string(),
                    run: run.clone(),
                    tasks,
                    has_more,
                    next_cursor,
                });
            }
        }
        OrchestrationService::new(LifecycleStoreLookup::new(store)).tasks(run, request)
    }

    fn attempt(
        &self,
        run: &RunId,
        task: &TaskId,
        attempt_number: u32,
    ) -> Result<ControlPlaneAttempt, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let observation = store
            .open_observation_readonly()
            .map_err(map_lifecycle_error)?;
        if let Some(record) = observation
            .get_run(run.as_str())
            .map_err(map_lifecycle_error)?
        {
            if record.kind != "agent-task" {
                if attempt_number != 1 {
                    return Err(ControlPlaneError::not_found(format!(
                        "attempt {attempt_number} not found for task {task}"
                    )));
                }
                return generic_observation_attempt(&observation, &record, task);
            }
        }
        OrchestrationService::new(LifecycleStoreLookup::new(store)).attempt(
            run,
            task,
            attempt_number,
        )
    }

    fn attempts(
        &self,
        run: &RunId,
        task: &TaskId,
        request: &ControlPlaneAttemptListRequest,
    ) -> Result<ControlPlaneAttemptPage, ControlPlaneError> {
        request.validate()?;
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let observation = store
            .open_observation_readonly()
            .map_err(map_lifecycle_error)?;
        if let Some(record) = observation
            .get_run(run.as_str())
            .map_err(map_lifecycle_error)?
        {
            if record.kind != "agent-task" {
                let after = request
                    .cursor
                    .as_ref()
                    .map(|cursor| decode_attempt_cursor(cursor, run, task))
                    .transpose()?;
                let attempts = if after.is_some() {
                    Vec::new()
                } else {
                    vec![generic_observation_attempt(&observation, &record, task)?]
                };
                return Ok(ControlPlaneAttemptPage {
                    schema: CONTROL_PLANE_ATTEMPT_PAGE_SCHEMA.to_string(),
                    run: run.clone(),
                    task: task.clone(),
                    attempts,
                    has_more: false,
                    next_cursor: None,
                });
            }
        }
        OrchestrationService::new(LifecycleStoreLookup::new(store)).attempts(run, task, request)
    }

    fn execution(
        &self,
        run: &RunId,
        task: &TaskId,
        attempt_number: u32,
        execution: &ExecutionId,
    ) -> Result<ControlPlaneExecution, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let observation = store
            .open_observation_readonly()
            .map_err(map_lifecycle_error)?;
        if let Some(record) = observation
            .get_run(run.as_str())
            .map_err(map_lifecycle_error)?
        {
            if record.kind != "agent-task" {
                if attempt_number != 1 {
                    return Err(ControlPlaneError::not_found(format!(
                        "attempt {attempt_number} not found for task {task}"
                    )));
                }
                let projected = generic_observation_execution(&observation, &record, task)?;
                if &projected.execution != execution {
                    return Err(ControlPlaneError::not_found(format!(
                        "execution {execution} not found for task {task}"
                    )));
                }
                return Ok(projected);
            }
        }
        OrchestrationService::new(LifecycleStoreLookup::new(store)).execution(
            run,
            task,
            attempt_number,
            execution,
        )
    }

    fn executions(
        &self,
        run: &RunId,
        task: &TaskId,
        attempt_number: u32,
    ) -> Result<ControlPlaneExecutionPage, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let observation = store
            .open_observation_readonly()
            .map_err(map_lifecycle_error)?;
        if let Some(record) = observation
            .get_run(run.as_str())
            .map_err(map_lifecycle_error)?
        {
            if record.kind != "agent-task" {
                if attempt_number != 1 {
                    return Err(ControlPlaneError::not_found(format!(
                        "attempt {attempt_number} not found for task {task}"
                    )));
                }
                let attempt = generic_observation_attempt(&observation, &record, task)?;
                return Ok(ControlPlaneExecutionPage {
                    schema: CONTROL_PLANE_EXECUTION_PAGE_SCHEMA.to_string(),
                    run: run.clone(),
                    task: task.clone(),
                    attempt: attempt.attempt,
                    executions: vec![generic_observation_execution(&observation, &record, task)?],
                });
            }
        }
        OrchestrationService::new(LifecycleStoreLookup::new(store)).executions(
            run,
            task,
            attempt_number,
        )
    }

    fn reference(
        &self,
        run: &RunId,
        reference_type: ControlPlaneReferenceType,
        reference: &ReferenceId,
    ) -> Result<ControlPlaneReference, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store)).reference(
            run,
            reference_type,
            reference,
        )
    }

    fn references(
        &self,
        run: &RunId,
        reference_type: ControlPlaneReferenceType,
    ) -> Result<ControlPlaneReferencePage, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store)).references(run, reference_type)
    }

    fn register_reference(
        &self,
        run: &RunId,
        reference_type: ControlPlaneReferenceType,
        request: &ControlPlaneReferenceRegistration,
    ) -> Result<ControlPlaneReference, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store)).register_reference(
            run,
            reference_type,
            request,
        )
    }

    fn submit(
        &self,
        request: &ControlPlaneSubmissionRequest,
    ) -> Result<ControlPlaneSubmissionAcknowledgement, ControlPlaneError> {
        if request.run.as_str().len() > 256
            || homeboy_core::paths::sanitize_path_segment(request.run.as_str())
                != request.run.as_str()
        {
            return Err(ControlPlaneError::invalid_argument(
                "staged control-plane submission requires a canonical path-segment run id of at most 256 bytes",
            ));
        }
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let plan_path = store.controller_plan_path(request.run.as_str());
        match plan_path.try_exists() {
            Ok(true) => {}
            Ok(false) => {
                return Err(ControlPlaneError::not_found(format!(
                    "prepared controller plan not found for run: {}",
                    request.run
                )))
            }
            Err(error) => return Err(ControlPlaneError::unavailable(error.to_string())),
        }
        let plan = store
            .read_controller_plan(request.run.as_str())
            .map_err(map_lifecycle_error)?;
        let executor = crate::agent_task_provider::ExtensionProviderAgentTaskExecutor::discover();
        let already_admitted = store
            .open_observation_readonly()
            .and_then(|observation| observation.get_run(request.run.as_str()))
            .map_err(map_lifecycle_error)?
            .is_some();
        if !already_admitted {
            store
                .write_controller_plan(request.run.as_str(), &plan)
                .map_err(map_lifecycle_error)?;
        }
        let prepared = crate::agent_task_submission_service::PreparedAgentTaskSubmission::new(plan)
            .with_lifecycle_store(store);
        let outcome = if request.queue_only {
            crate::agent_task_submission_service::queue_prepared_plan(request, prepared)
        } else {
            crate::agent_task_submission_service::submit_prepared_plan(
                request,
                prepared,
                std::sync::Arc::new(executor),
            )
        }
        .map_err(map_lifecycle_error)?;
        Ok(outcome.acknowledgement)
    }

    fn review(
        &self,
        requested_id: &RunId,
        request: &ControlPlaneRunReviewRequest,
    ) -> Result<ControlPlaneRunReview, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store)).review(requested_id, request)
    }

    fn events(
        &self,
        requested_id: &RunId,
        cursor: Option<&homeboy_control_plane_contract::EventCursor>,
    ) -> Result<homeboy_control_plane_contract::ControlPlaneEventPage, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store)).events(requested_id, cursor)
    }

    fn append_event(
        &self,
        requested_id: &RunId,
        request: &ControlPlaneEventAppendRequest,
    ) -> Result<homeboy_control_plane_contract::ControlPlaneEvent, ControlPlaneError> {
        validate_external_event_append_request(request)?;
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        append_event_in_store(&store, requested_id, request)
    }

    fn event_retention(
        &self,
        requested_id: &RunId,
    ) -> Result<ControlPlaneEventRetention, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store)).event_retention(requested_id)
    }

    fn execute_action(
        &self,
        requested_id: &RunId,
        request: &ControlPlaneActionRequest,
        context: &homeboy_core::control_plane::ControlPlaneInvocationContext,
    ) -> Result<ControlPlaneActionAcknowledgement, ControlPlaneError> {
        validate_action_request(request)?;
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        let observation = store
            .open_observation_initialized()
            .map_err(map_lifecycle_error)?;
        if let Some(record) = observation
            .get_run(requested_id.as_str())
            .map_err(map_lifecycle_error)?
        {
            if record.kind != "agent-task" {
                let resource = generic_observation_run(&observation, &record)?;
                if resource.mission.is_none() {
                    return Err(ControlPlaneError::not_found(format!(
                        "control-plane run not found: {requested_id}"
                    )));
                }
                let available = resource.action_eligibility.as_ref().is_some_and(|report| {
                    report.actions.iter().any(|eligibility| {
                        eligibility.action == request.action
                            && eligibility.availability == ControlPlaneActionAvailability::Available
                    })
                });
                return homeboy_core::control_plane::execute_delegated_action(
                    &observation,
                    &record,
                    request,
                    "observation_run",
                    record.finished_at.as_deref().unwrap_or(&record.started_at),
                    available,
                    (!available).then(|| {
                        format!("control-plane action is unavailable for run {requested_id}")
                    }),
                    context,
                    || {
                        let current = observation
                            .get_run(requested_id.as_str())
                            .map_err(map_lifecycle_error)?
                            .ok_or_else(|| {
                                ControlPlaneError::not_found(format!(
                                    "control-plane run not found: {requested_id}"
                                ))
                            })?;
                        generic_observation_run(&observation, &current)
                    },
                )?
                .ok_or_else(|| {
                    ControlPlaneError::invalid_argument(format!(
                        "control-plane actions are unavailable for run kind '{}'",
                        record.kind
                    ))
                });
            }
        }
        OrchestrationService::new(LifecycleStoreLookup::new(store))
            .execute_action(requested_id, request)
    }

    fn effect_status(
        &self,
        requested_id: &RunId,
        effect_id: &EffectId,
    ) -> Result<ControlPlaneEffectStatus, ControlPlaneError> {
        let store = AgentTaskLifecycleStore::from_environment()
            .map_err(|error| ControlPlaneError::unavailable(error.attributed_message()))?;
        OrchestrationService::new(LifecycleStoreLookup::new(store))
            .effect_status(requested_id, effect_id)
    }
}

/// Register the orchestration service as the HTTP control-plane provider.
pub fn register() {
    register_control_plane_provider(Box::new(RegisteredProvider));
}

#[cfg(test)]
#[path = "orchestration_status_tests.rs"]
mod status_tests;

#[cfg(test)]
mod tests {
    use super::{
        bounded_review_evidence, decode_event_cursor, decode_mission_cursor, encode_event_cursor,
        encode_mission_cursor, event_page, live_provider_liveness, normalize_event_references,
        phase, project_record, project_snapshot, references_for_record,
        register_reference_in_store, review_failure_reasons, run_state, validate_event_scope,
        validate_external_event_append_request, LifecycleStoreLookup, OrchestrationService,
        RegisteredProvider, RunListLookup, RunLookup, RunPagePosition, RunSnapshot,
        RunSnapshotPage, EVENT_STREAM_DURABLE_PROGRESS, REVIEW_EVIDENCE_BOUND,
    };
    use crate::agent_task_lifecycle::observed_file_timestamp;
    use crate::agent_task_lifecycle::{
        AgentTaskArtifactRef, AgentTaskLifecycleStore, AgentTaskRunRecord, AgentTaskRunTask,
    };
    use crate::agent_task_schedule::AgentTaskPlan;
    use base64::Engine;
    use homeboy_control_plane_contract::{
        ControlPlaneAction, ControlPlaneActionAvailability, ControlPlaneActionEligibilityReport,
        ControlPlaneActionIntent, ControlPlaneActionOutcome, ControlPlaneActionPayload,
        ControlPlaneActionRequest, ControlPlaneActionResource,
        ControlPlaneAdmissionRetryDisposition, ControlPlaneAttemptListRequest,
        ControlPlaneCancelDisposition, ControlPlaneCancelResult, ControlPlaneEffectExecutionState,
        ControlPlaneErrorClass, ControlPlaneEvent, ControlPlaneEventAppendRequest,
        ControlPlaneEventSource, ControlPlaneEvidenceRef, ControlPlaneMissionListRequest,
        ControlPlaneOperation, ControlPlaneRef, ControlPlaneReferenceRegistration,
        ControlPlaneReferenceType, ControlPlaneRunListRequest, ControlPlaneRunReviewRequest,
        ControlPlaneState, ControlPlaneSubmissionRequest, ControlPlaneTaskListRequest, EffectId,
        EventCursor, EventId, ExecutionId, MissionId, ReferenceId, RunCursor, RunId, TaskId,
        CONTROL_PLANE_ACTION_ELIGIBILITY_SCHEMA, CONTROL_PLANE_ACTION_INTENT_SCHEMA,
        CONTROL_PLANE_ACTION_REQUEST_SCHEMA, CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA,
        CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA, CONTROL_PLANE_EVENT_SCHEMA,
        CONTROL_PLANE_REFERENCE_REGISTRATION_SCHEMA, CONTROL_PLANE_RETRY_PARAMETERS_SCHEMA,
        CONTROL_PLANE_RETRY_RESULT_SCHEMA, CONTROL_PLANE_RUN_SCHEMA,
        CONTROL_PLANE_SUBMISSION_REQUEST_SCHEMA,
    };
    use homeboy_core::control_plane::ControlPlaneProvider;
    use homeboy_core::test_support::with_isolated_home;
    use homeboy_lifecycle_contract::RunExecutionState;
    use serde_json::{json, Value};
    use std::collections::BTreeMap;

    const AGENT_TASK_COOK: &str = "agent-task-301a2b9a-a63d-446b-a918-e21b2ff6421e";
    const AGENT_TASK_RUN: &str =
        "agent-task-301a2b9a-a63d-446b-a918-e21b2ff6421e-attempt-1-ea6a6751";

    #[test]
    fn status_artifact_reference_selects_the_exact_producing_task() {
        let mut service = service();
        let mut source = snapshot(AGENT_TASK_RUN, None);
        source.record.artifact_refs = ["first", "second"]
            .into_iter()
            .map(|task| AgentTaskArtifactRef {
                task_id: task.to_string(),
                kind: "patch".to_string(),
                uri: format!(
                    "homeboy://agent-task/run/{AGENT_TASK_RUN}/artifacts#task={task}&artifact=patch&token=private-value"
                ),
                role: Some("patch".to_string()),
                label: None,
                semantic_key: None,
                size_bytes: None,
            })
            .collect();
        service
            .lookup
            .snapshots
            .insert(AGENT_TASK_RUN.to_string(), source);
        let resource = service
            .run(&RunId::new(AGENT_TASK_RUN).expect("run"))
            .expect("status");
        let aggregate = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-aggregate/v1",
            "plan_id": "artifact-reference",
            "status": "succeeded",
            "totals": {"skipped": 0},
            "outcomes": [
                {"task_id": "first", "status": "succeeded", "artifacts": [{"id": "patch", "kind": "patch"}]},
                {"task_id": "second", "status": "succeeded", "artifacts": [{"id": "patch", "kind": "patch"}]}
            ]
        })).expect("aggregate");

        assert_eq!(resource.artifacts.len(), 2);
        assert_ne!(resource.artifacts[0].id, resource.artifacts[1].id);
        for (reference, task) in resource.artifacts.iter().zip(["first", "second"]) {
            assert!(!reference.uri.contains("private-value"));
            let hydrated = crate::agent_task_service::hydrate_evidence_ref(
                AGENT_TASK_RUN,
                &crate::agent_task::AgentTaskEvidenceRef {
                    kind: reference.kind.clone(),
                    uri: reference.uri.clone(),
                    label: None,
                },
                None,
                None,
                Some(&aggregate),
            );
            assert_eq!(hydrated.status, "ok");
            assert_eq!(hydrated.content["task_id"], task);
            assert_eq!(hydrated.content["artifact"]["id"], "patch");
        }
    }

    #[test]
    fn default_status_payload_deduplicates_and_bounds_top_level_artifacts() {
        let mut service = service();
        let mut retry_rotation = snapshot(AGENT_TASK_RUN, None);
        retry_rotation.record.artifact_refs = (0..20)
            .map(|index| AgentTaskArtifactRef {
                task_id: "cook-detached-6ef40d1a-7ea5-49be-9107-2f7ab7f762b3".to_string(),
                kind: "transcript".to_string(),
                uri: format!("artifact://retry-rotation/{}", index % 18),
                role: Some("provider_output".to_string()),
                label: None,
                semantic_key: Some(format!("artifact-{}", index % 18)),
                size_bytes: None,
            })
            .collect();
        service
            .lookup
            .snapshots
            .insert(AGENT_TASK_RUN.to_string(), retry_rotation.clone());
        let resource = service
            .run(&RunId::new(AGENT_TASK_RUN).expect("run id"))
            .expect("control-plane status resource");
        let payload = serde_json::to_value(resource).expect("serialized status payload");
        let status_artifacts = payload["artifacts"].as_array().expect("status artifacts");
        let ids = status_artifacts
            .iter()
            .map(|artifact| artifact["id"].as_str().unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(status_artifacts.len(), 12);
        assert_eq!(ids.len(), 12);
        assert_eq!(payload["schema"], CONTROL_PLANE_RUN_SCHEMA);
        // Full evidence stays resolvable through the artifacts reference list.
        let resolvable =
            references_for_record(&retry_rotation.record, ControlPlaneReferenceType::Artifact)
                .expect("full control-plane artifact reference list");
        assert_eq!(resolvable.len(), 18);
        assert!(resolvable
            .iter()
            .any(|reference| reference.uri == "artifact://retry-rotation/17"));
    }

    fn interrupt_action_after_effect(
        service: &OrchestrationService<LifecycleStoreLookup>,
        run: &RunId,
        request: &ControlPlaneActionRequest,
        effect: impl FnOnce(),
    ) -> String {
        let record = service
            .lookup
            .store
            .read_record(run.as_str())
            .expect("action record");
        let operation_key = format!(
            "control-plane-action:{}:{}",
            super::action_name(request.action),
            request.effect_id.0
        );
        let accepted_at = super::now_timestamp();
        let intent = ControlPlaneActionIntent {
            schema: CONTROL_PLANE_ACTION_INTENT_SCHEMA.to_string(),
            effect_id: request.effect_id.clone(),
            resource: ControlPlaneActionResource {
                resource: ControlPlaneRef::Run(run.clone()),
                run: run.clone(),
                original_alias: None,
            },
            request: request.clone(),
            request_digest: homeboy_engine_primitives::content_hash::sha256_hex(
                serde_json::to_vec(request)
                    .expect("request bytes")
                    .as_slice(),
            ),
            accepted_at: accepted_at.clone(),
        };
        let observation = service
            .lookup
            .store
            .open_observation_initialized()
            .expect("observation");
        observation
            .enqueue_control_plane_action_intent(
                &intent,
                "agent_task_run",
                &homeboy_engine_primitives::content_hash::sha256_hex(
                    request.idempotency_key.as_bytes(),
                ),
                |projection, run| {
                    super::agent_task_admission_fence(projection, run, request.action, false)
                },
            )
            .expect("enqueue action effect");
        observation
            .lease_control_plane_effect_by_id(
                &request.effect_id,
                "interrupted-test-owner",
                "2000-01-01T00:00:00Z",
                "2000-01-01T00:00:01Z",
            )
            .expect("lease action effect")
            .expect("leased action effect");
        super::append_action_event_in_store(
            &service.lookup.store,
            &record,
            request,
            &operation_key,
            "action.accepted",
            &accepted_at,
            json!({
                "operation_digest": super::action_operation_digest(&operation_key),
                "action": request.action,
                "acknowledgement": format!(
                    "{}:action:{}:{}",
                    record.run_id,
                    super::action_name(request.action),
                    request.idempotency_key
                ),
                "actor": request.actor,
                "expected_updated_at": request.expected_updated_at,
                "confirmed": request.confirmed,
                "parameters": request.parameters,
            }),
        )
        .expect("accepted receipt");
        effect();
        operation_key
    }

    #[derive(Clone)]
    struct MapLookup {
        snapshots: BTreeMap<String, RunSnapshot>,
    }

    impl RunLookup for MapLookup {
        fn get(
            &self,
            id: &RunId,
        ) -> Result<Option<RunSnapshot>, homeboy_control_plane_contract::ControlPlaneError>
        {
            Ok(self.snapshots.get(id.as_str()).cloned())
        }
    }

    impl RunListLookup for MapLookup {
        fn list(
            &self,
            mission: Option<&MissionId>,
            after: Option<&RunPagePosition>,
            limit: usize,
        ) -> Result<RunSnapshotPage, homeboy_control_plane_contract::ControlPlaneError> {
            let mut snapshots = self.snapshots.values().cloned().collect::<Vec<_>>();
            if let Some(mission) = mission {
                snapshots = snapshots
                    .into_iter()
                    .map(|snapshot| {
                        let projected = project_snapshot(&snapshot, false)?;
                        Ok((snapshot, projected.mission))
                    })
                    .collect::<Result<Vec<_>, homeboy_control_plane_contract::ControlPlaneError>>()?
                    .into_iter()
                    .filter_map(|(snapshot, projected_mission)| {
                        (projected_mission.as_ref() == Some(mission)).then_some(snapshot)
                    })
                    .collect();
            }
            snapshots.sort_by(|left, right| {
                right
                    .record
                    .submitted_at
                    .cmp(&left.record.submitted_at)
                    .then_with(|| right.record.run_id.cmp(&left.record.run_id))
            });
            if let Some(after) = after {
                snapshots.retain(|snapshot| {
                    snapshot.record.submitted_at < after.started_at
                        || (snapshot.record.submitted_at == after.started_at
                            && snapshot.record.run_id < after.run_id)
                });
            }
            let has_more = snapshots.len() > limit;
            snapshots.truncate(limit);
            let next_position = has_more.then(|| {
                let last = snapshots.last().expect("nonempty truncated page");
                RunPagePosition {
                    started_at: last.record.submitted_at.clone(),
                    run_id: last.record.run_id.clone(),
                }
            });
            Ok(RunSnapshotPage {
                snapshots,
                next_position,
            })
        }
    }

    fn record(run_id: &str) -> AgentTaskRunRecord {
        let mut record: AgentTaskRunRecord = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-run/v1",
            "run_id": run_id,
            "plan_id": "plan",
            "state": "succeeded",
            "submitted_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:01:00Z",
            "plan_path": "/plan",
            "artifact_refs": [{
                "task_id": "review",
                "kind": "review_form",
                "uri": "homeboy://artifact/review"
            }],
            "provider_handles": [{
                "task_id": "review",
                "backend": "claude",
                "provider_run_id": "sess-1"
            }],
            "metadata": {
                "cook_attempt": 1,
                "cook_progress": { "phase": "terminal" },
                "controller_runtime": {
                    "originating": { "build_identity": "homeboy 0.1.0+test" }
                },
                "cook_controller_failure": {
                    "message": "provider failed token=super-secret"
                }
            }
        }))
        .expect("record");
        crate::agent_task_service::edit_cook_delivery_for_test(&mut record.metadata, |artifacts| {
            artifacts.promotion = Some(json!({
                "status": "applied",
                "task_id": "review",
                "deterministic_gates": [{ "id": "test", "status": "passed" }]
            }));
            artifacts.finalization = Some(json!({
                "status": "published",
                "pr_url": "https://example.invalid/pr/1"
            }));
        });
        record.plan_path = "/secret/workspace".to_string();
        record.set_runner_binding_for_test(Some("homeboy-lab"), Some("job-1"));
        record.set_remote_run_id("remote-1");
        record
    }

    fn live_gate_driver_candidate() -> AgentTaskRunRecord {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::CandidateRecoverable);
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/promotion/status",
            json!("verification_pending"),
        );
        record
    }

    #[test]
    fn gate_verification_projects_running_only_while_the_driver_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let store =
            crate::agent_task_service::CookRecipeStore::from_data_root(temp.path().to_path_buf());
        let record = live_gate_driver_candidate();
        let driver = store
            .try_acquire_cook_driver(AGENT_TASK_COOK)
            .unwrap()
            .expect("driver lock");

        // Observed from another thread, as another controller would.
        let projected = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let mut resource = super::project_summary_fields(&record, None, None).unwrap();
                    assert_eq!(resource.state, ControlPlaneState::CandidateRecoverable);
                    super::project_live_gate_verification_in(&mut resource, &record, &store);
                    resource
                })
                .join()
                .unwrap()
        });
        assert_eq!(projected.state, ControlPlaneState::Running);
        assert_eq!(
            projected.phase.as_deref(),
            Some(super::LIVE_GATE_VERIFYING_PHASE)
        );
        assert!(projected.recovery.is_none());
        // Releasing the driver exposes the same durable recovery latch again.
        drop(driver);
        let mut resource = super::project_summary_fields(&record, None, None).unwrap();
        super::project_live_gate_verification_in(&mut resource, &record, &store);
        assert_eq!(resource.state, ControlPlaneState::CandidateRecoverable);
        assert_ne!(
            resource.phase.as_deref(),
            Some(super::LIVE_GATE_VERIFYING_PHASE)
        );
        assert_eq!(record.state(), RunExecutionState::CandidateRecoverable);
    }

    /// A Cook attempt whose gates a live owner is still running
    /// projects as verifying with its gate progress, not as a finished
    /// recoverable candidate, whoever holds the Cook driver.
    #[test]
    fn live_gate_owner_projects_a_gating_cook_attempt_as_verifying() {
        let mut record = live_gate_driver_candidate();
        let now = chrono::Utc::now();
        record.metadata["cook_id"] = json!(AGENT_TASK_COOK);
        record.set_promotion_progress_for_test(Some(
            serde_json::from_value(json!({
                "active": true,
                "phase": "gate",
                "gate": "cargo check",
                "detail": "gate elapsed=204000ms last-progress=100ms",
                "started_at": (now - chrono::Duration::seconds(204)).to_rfc3339(),
                "updated_at": now.to_rfc3339(),
            }))
            .unwrap(),
        ));
        let promotion_owner = |pid| {
            crate::agent_task_lifecycle::StoredRunOwner::for_test(
                crate::agent_task_lifecycle::RunOwnerRole::Promotion,
                pid,
                None,
            )
        };
        record.set_run_owner_for_test(promotion_owner(std::process::id()));
        let projected = project_record(&record, None, None).expect("project run");
        assert_eq!(projected.state, ControlPlaneState::Running);
        assert_eq!(
            projected.phase.as_deref(),
            Some(super::LIVE_GATE_VERIFYING_PHASE)
        );
        assert!(projected.blocker.is_none());
        let progress = projected.progress.expect("gate progress");
        assert!(progress.starts_with("cargo check: "), "{progress}");
        assert_ne!(
            projected
                .recovery
                .as_ref()
                .map(|recovery| recovery.step.as_str()),
            Some("regate")
        );

        // The owner stopped heartbeating: the latch is the verdict again.
        record.set_run_owner_for_test(promotion_owner(99_999_999u32));
        let projected = project_record(&record, None, None).expect("project run");
        assert_eq!(projected.state, ControlPlaneState::CandidateRecoverable);
    }

    /// Status projection names the model the provider actually dispatched
    /// with: the readiness-bound route from the durable execution ledger, not
    /// the configured primary the plan and evidence fall back to (#15854).
    #[test]
    fn provider_summary_names_the_bound_model() {
        // Evidence falls back to the configured primary; nothing dispatched,
        // so status names no model rather than the unready primary.
        let mut bound = record_with_bound_executor_evidence(
            "bound-model-provider-summary",
            Some("anthropic/claude-sonnet-5".to_string()),
        );
        let projected = project_record(&bound, None, None).expect("project run");
        let provider = projected.provider.as_ref().expect("provider summary");
        assert_eq!(provider.id, "anthropic");
        assert_eq!(provider.model, None);

        // Readiness skipped the primary and the ledger reserved the fallback.
        bound.metadata["provider_executions"] = json!([{
            "key": "review:1",
            "task_id": "review",
            "attempt": 1,
            "backend": "pi",
            "model": "openai/gpt-6-luna",
            "state": "failed",
        }]);
        let projected = project_record(&bound, None, None).expect("project run");
        assert_eq!(
            projected.provider.as_ref().expect("provider summary").model,
            Some("openai/gpt-6-luna".to_string())
        );

        // A running execution without executor evidence names its own model.
        let mut running = record("bound-model-running-execution");
        running.provider_handles.clear();
        running.metadata["provider_executions"] = json!([{
            "key": "review:1",
            "task_id": "review",
            "attempt": 1,
            "backend": "pi",
            "model": "openai/gpt-6-luna",
            "state": "running",
        }]);
        let projected = project_record(&running, None, None).expect("project run");
        let provider = projected.provider.as_ref().expect("provider summary");
        assert_eq!(provider.state.as_deref(), Some("running"));
        assert_eq!(provider.model.as_deref(), Some("openai/gpt-6-luna"));
    }

    fn record_with_bound_executor_evidence(
        run_id: &str,
        executed_model: Option<String>,
    ) -> AgentTaskRunRecord {
        let mut bound = record(run_id);
        bound.latest_executor_evidence = Some(
            crate::agent_task_lifecycle::AgentTaskLatestExecutorEvidence {
                task_id: "review".to_string(),
                backend: "anthropic".to_string(),
                selector: None,
                model: executed_model,
                input_ref: crate::agent_task::AgentTaskEvidenceRef {
                    kind: "executor-input".to_string(),
                    uri: "homeboy://artifact/input".to_string(),
                    label: None,
                },
                normalized_output_ref: crate::agent_task::AgentTaskEvidenceRef {
                    kind: "executor-normalized-output".to_string(),
                    uri: "homeboy://artifact/output".to_string(),
                    label: None,
                },
                outcome_ref: crate::agent_task::AgentTaskEvidenceRef {
                    kind: "executor-outcome".to_string(),
                    uri: "homeboy://artifact/outcome".to_string(),
                    label: None,
                },
                provider_run_id: None,
                component_contracts: Vec::new(),
                runtime_component_paths: Vec::new(),
                expected_artifacts: Vec::new(),
                typed_artifact_expectations: Vec::new(),
            },
        );
        bound
    }

    fn runner_placement_decision(
        requested: homeboy_lab_contract::Placement,
        fallback: bool,
    ) -> homeboy_lab_contract::ExecutionPlacementDecision {
        use homeboy_lab_contract::{
            EffectiveExecutionPlacement, ExecutionPlacementFallback, ExecutionPlacementIdentity,
            ExecutionPlacementOverrideAuthorization, ExecutionPlacementRequirement,
            ExecutionPlacementRunnerSelection, RunnerSelectionSource,
        };

        homeboy_lab_contract::ExecutionPlacementDecision::new(
            "route",
            "1",
            ExecutionPlacementIdentity {
                repository: "repo".to_string(),
                workspace: "workspace".to_string(),
                task: "task".to_string(),
                candidate: None,
                base: None,
            },
            requested,
            if fallback {
                ExecutionPlacementRequirement::Either
            } else {
                ExecutionPlacementRequirement::Lab
            },
            EffectiveExecutionPlacement::Lab,
            Some(ExecutionPlacementRunnerSelection {
                runner_id: "runner-1".to_string(),
                source: RunnerSelectionSource::Policy,
            }),
            ExecutionPlacementFallback {
                local_allowed: fallback,
                reason: None,
            },
            ExecutionPlacementOverrideAuthorization {
                authorized: false,
                authority: None,
            },
        )
    }

    fn event(run: &RunId, sequence: u64) -> ControlPlaneEvent {
        ControlPlaneEvent {
            schema: CONTROL_PLANE_EVENT_SCHEMA.to_string(),
            event: EventId::new(format!("{}:event:{sequence}", run.as_str())).expect("event"),
            sequence,
            occurred_at: None,
            mission: None,
            run: run.clone(),
            task: None,
            attempt: None,
            execution: None,
            kind: "run.progress".to_string(),
            source: ControlPlaneEventSource {
                component: "test".to_string(),
                instance: None,
            },
            data: json!({ "sequence": sequence }),
            artifacts: Vec::new(),
            evidence: Vec::new(),
        }
    }

    fn event_append_request() -> ControlPlaneEventAppendRequest {
        ControlPlaneEventAppendRequest {
            schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
            idempotency_key: "progress-1".to_string(),
            actor: "broker:controller".to_string(),
            kind: "task.progress".to_string(),
            source: ControlPlaneEventSource {
                component: "runner".to_string(),
                instance: None,
            },
            occurred_at: None,
            task: None,
            attempt: None,
            execution: None,
            data: json!({}),
            artifacts: Vec::new(),
            evidence: Vec::new(),
        }
    }

    #[test]
    fn live_provider_liveness_projects_newer_structured_progress_without_reading_content() {
        let temp = tempfile::tempdir().expect("tempdir");
        let runtime_output = temp.path().join("provider-runtime-stdout.log");
        let structured_progress = temp.path().join("provider-progress.jsonl");
        std::fs::write(&runtime_output, "runtime output").expect("runtime output");
        std::fs::write(&structured_progress, "provider-secret-content").expect("progress");
        let runtime_output_at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        let structured_progress_at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_005);
        std::fs::File::open(&runtime_output)
            .expect("open runtime output")
            .set_times(std::fs::FileTimes::new().set_modified(runtime_output_at))
            .expect("set runtime output timestamp");
        std::fs::File::open(&structured_progress)
            .expect("open structured progress")
            .set_times(std::fs::FileTimes::new().set_modified(structured_progress_at))
            .expect("set structured progress timestamp");
        let observed_at =
            observed_file_timestamp(&format!("file://{}", structured_progress.display()))
                .expect("structured progress timestamp");
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::Running);
        record.updated_at = Some("1970-01-01T00:00:01Z".to_string());
        record.metadata["provider_executions"] = json!([{
            "task_id": "review",
            "state": "running",
            "started_at": "2020-01-01T00:00:00Z",
            "runtime_evidence": {
                "stdout": format!("file://{}", runtime_output.display()),
                "structured_progress": format!("file://{}", structured_progress.display()),
            },
        }]);

        let liveness =
            live_provider_liveness(&record, None, observed_at + chrono::Duration::seconds(5))
                .expect("running provider liveness");

        assert_eq!(liveness.state, "active");
        assert_eq!(liveness.source.as_deref(), Some("structured_progress"));
        assert_eq!(
            liveness.last_observed_progress_at.as_deref(),
            Some(observed_at.to_rfc3339().as_str())
        );
        assert_eq!(liveness.age_seconds, 5);
        assert_eq!(phase(&record).as_deref(), Some("provider_execution"));
        assert!(!serde_json::to_string(&liveness)
            .expect("liveness JSON")
            .contains("provider-secret-content"));

        let resource = project_record(&record, None, None).expect("project running record");
        assert_eq!(
            resource.updated_at.as_deref(),
            Some(observed_at.to_rfc3339().as_str())
        );
    }

    #[test]
    fn terminal_staging_failure_overrides_in_flight_progress() {
        let mut record =
            AgentTaskRunRecord::new_queued(AGENT_TASK_RUN, "plan", "/plan", "2026-01-01T00:00:00Z");
        let mut active = record.clone();
        record.set_state_for_test(RunExecutionState::Failed);
        record.runner_phase_for_test().phase = Some("in_flight".into());
        record.metadata["cook_progress"] = json!({"phase": "in_flight"});
        record.runner_phase_for_test().pre_execution_failure = Some(json!({
            "phase": "lab_staging_controller",
            "error_code": "checkpoint.stage_intent",
            "message": "checkpoint.stage_intent failed closed",
            "details": {},
            "provider_executions_consumed": 0
        }));
        let resource = project_record(&record, None, None).expect("project failed attempt");
        assert_eq!(resource.phase.as_deref(), Some("pre_execution_failure"));
        let blocker = resource.blocker.expect("root cause");
        assert_eq!(blocker.code.as_deref(), Some("checkpoint.stage_intent"));
        assert_eq!(blocker.message, "checkpoint.stage_intent failed closed");

        active.set_state_for_test(RunExecutionState::Running);
        active.metadata["cook_progress"] = json!({"phase": "in_flight"});
        let resource = project_record(&active, None, None).expect("project staging attempt");
        assert_eq!(resource.phase.as_deref(), Some("in_flight"));
    }

    #[test]
    fn silent_provider_becomes_silent_after_its_liveness_window() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::Running);
        record.metadata["provider_executions"] = json!([{
            "task_id": "review",
            "state": "running",
            "started_at": "2020-01-01T00:00:00Z",
        }]);

        let liveness = live_provider_liveness(
            &record,
            None,
            chrono::DateTime::parse_from_rfc3339("2020-01-02T00:00:00Z")
                .expect("timestamp")
                .with_timezone(&chrono::Utc),
        )
        .expect("running provider liveness");

        assert_eq!(liveness.state, "silent");
        assert_eq!(liveness.source, None);
        assert_eq!(
            liveness.last_observed_progress_at.as_deref(),
            Some("2020-01-01T00:00:00+00:00")
        );
        assert!(liveness.age_seconds > liveness.window_seconds);
    }

    #[test]
    fn aggregate_absence_keeps_active_provider_execution_phase() {
        let mut record: AgentTaskRunRecord = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-run/v1",
            "run_id": "aggregate-absent-provider",
            "plan_id": "plan",
            "state": "running",
            "submitted_at": "2026-01-01T00:00:00Z",
            "plan_path": "/plan",
            "metadata": {
                "provider_executions": [{
                    "state": "running",
                    "task_id": "provider"
                }],
                "cook_progress": {
                    "phase": "provider_execution",
                    "updated_at": "2026-01-01T00:00:05Z"
                }
            },
            "run_owners": [{ "role": "provider", "pid": std::process::id() }]
        }))
        .expect("record");
        record.metadata["aggregate_absent"] = json!(true);
        assert_eq!(
            project_record(&record, None, None)
                .expect("projected status")
                .phase,
            Some("provider_execution".to_string())
        );
    }

    #[test]
    fn source_materialization_projects_controller_ownership_before_runner_acceptance() {
        let record: AgentTaskRunRecord = serde_json::from_value(json!({
            "schema": "homeboy/agent-task-run/v1",
            "run_id": "materializing",
            "plan_id": "plan",
            "state": "queued",
            "submitted_at": chrono::Utc::now().to_rfc3339(),
            "updated_at": chrono::Utc::now().to_rfc3339(),
            "plan_path": "/plan",
            "runner_phase": {"phase": "source_materialization"},
            "metadata": {
                "runner_id": "selected-lab",
                "cook_progress": {"phase": "provider_start", "updated_at": "1970-01-01T00:00:01Z"}
            }
        }))
        .expect("pre-handoff record");
        let projected = project_record(&record, None, None).expect("materializing status");
        assert_eq!(projected.phase.as_deref(), Some("source_materialization"));
        assert_eq!(
            projected.owner.as_ref().expect("controller owner").kind,
            "local_controller"
        );
        assert!(projected.location.is_none());
        assert!(record.has_fresh_controller_pre_provider_heartbeat());
    }

    #[test]
    fn live_provider_liveness_uses_durable_workspace_activity() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::Running);
        record.metadata["provider_executions"] = json!([{
            "task_id": "review",
            "state": "running",
            "started_at": "2020-01-01T00:00:00Z",
            "workspace_activity_observed_at": "2020-01-01T00:00:05Z",
        }]);

        let liveness = live_provider_liveness(
            &record,
            None,
            chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:10Z")
                .expect("timestamp")
                .with_timezone(&chrono::Utc),
        )
        .expect("running provider liveness");

        assert_eq!(liveness.state, "active");
        assert_eq!(liveness.source.as_deref(), Some("workspace_activity"));
        assert_eq!(
            liveness.last_observed_progress_at.as_deref(),
            Some("2020-01-01T00:00:05+00:00")
        );
        record.metadata["provider_executions"][0]["heartbeat_at"] = json!("2020-01-01T00:00:08Z");
        record.metadata["provider_executions"][0]["heartbeat_source"] =
            json!("descendant_activity");
        let liveness = live_provider_liveness(
            &record,
            None,
            chrono::DateTime::parse_from_rfc3339("2020-01-01T00:00:10Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        )
        .unwrap();
        assert_eq!(liveness.source.as_deref(), Some("descendant_activity"));
        assert_eq!(
            liveness.last_observed_progress_at.as_deref(),
            Some("2020-01-01T00:00:08+00:00")
        );
    }

    #[test]
    fn event_pages_are_bounded_and_resume_after_the_opaque_cursor() {
        let run = RunId::new("run-events").expect("run");
        let events = (1..=101).map(|sequence| event(&run, sequence)).collect();
        let first = event_page(run.clone(), events, None).expect("first page");
        assert_eq!(first.events.len(), 100);
        assert!(first.has_more);
        let cursor = first.next_cursor.as_ref().expect("next cursor");
        assert_ne!(cursor.as_str(), "100");
        assert_eq!(
            decode_event_cursor(cursor, &run, EVENT_STREAM_DURABLE_PROGRESS).expect("cursor"),
            100
        );

        let second = event_page(
            run,
            vec![event(&RunId::new("run-events").unwrap(), 101)],
            first.next_cursor.as_ref(),
        )
        .expect("second page");
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].sequence, 101);
        assert!(!second.has_more);
    }

    #[test]
    fn event_cursors_are_run_bound_and_expire_before_retention() {
        let run = RunId::new("run-events").expect("run");
        let other = RunId::new("other-run").expect("other run");
        let wrong_run = encode_event_cursor(&other, 4).expect("cursor");
        let error = event_page(run.clone(), vec![event(&run, 5)], Some(&wrong_run))
            .expect_err("run-bound cursor");
        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);

        let expired = encode_event_cursor(&run, 2).expect("expired cursor");
        let error = event_page(run.clone(), vec![event(&run, 5)], Some(&expired))
            .expect_err("expired cursor");
        assert_eq!(error.class, ControlPlaneErrorClass::CursorExpired);
        assert_eq!(error.http_status(), 410);

        let retained_boundary = encode_event_cursor(&run, 4).expect("retained boundary");
        let page = event_page(run.clone(), vec![event(&run, 5)], Some(&retained_boundary))
            .expect("retained cursor boundary");
        assert_eq!(page.events[0].sequence, 5);

        let legacy = EventCursor::new("4").expect("legacy cursor");
        let error = event_page(run.clone(), vec![event(&run, 5)], Some(&legacy))
            .expect_err("legacy numeric cursor");
        assert_eq!(error.class, ControlPlaneErrorClass::CursorExpired);

        let v1_bytes = serde_json::to_vec(&json!({
            "schema": "homeboy/control-plane-event-cursor/v1",
            "run_id": run.as_str(),
            "sequence": 4,
        }))
        .expect("v1 cursor payload");
        let v1 =
            EventCursor::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v1_bytes))
                .expect("v1 cursor");
        let error =
            event_page(run.clone(), vec![event(&run, 5)], Some(&v1)).expect_err("v1 schema cursor");
        assert_eq!(error.class, ControlPlaneErrorClass::CursorExpired);

        let error = event_page(run, Vec::new(), Some(&retained_boundary))
            .expect_err("fully evicted stream");
        assert_eq!(error.class, ControlPlaneErrorClass::CursorExpired);
    }

    #[test]
    fn appended_event_scope_is_bound_to_the_exact_run_graph() {
        let mut record = record(AGENT_TASK_RUN);
        record.tasks.push({
            let mut task = AgentTaskRunTask::queued("review".to_string(), "claude".to_string());
            task.set_state_for_test(ControlPlaneState::Succeeded);
            task
        });
        let attempt = format!("{AGENT_TASK_RUN}:review:1");
        let execution = format!("{attempt}:execution");
        record.metadata["provider_executions"] = json!([{
            "task_id": "review",
            "attempt": 1,
            "owner_identity": attempt,
            "execution_identity": execution,
            "state": "succeeded",
            "started_at": "2026-01-01T00:00:00Z",
            "finished_at": "2026-01-01T00:01:00Z"
        }]);
        let mut request = event_append_request();
        request.task = Some(TaskId::new("review").expect("task"));
        request.attempt = Some(
            homeboy_control_plane_contract::AttemptId::new(format!("{AGENT_TASK_RUN}:review:1"))
                .expect("attempt"),
        );
        request.execution = Some(ExecutionId::new(execution).expect("execution"));
        validate_event_scope(&record, &request).expect("exact scope");

        request.execution = Some(ExecutionId::new("foreign:execution").expect("foreign"));
        assert_eq!(
            validate_event_scope(&record, &request)
                .expect_err("foreign execution")
                .class,
            ControlPlaneErrorClass::InvalidArgument
        );
        request.task = None;
        assert_eq!(
            validate_event_scope(&record, &request)
                .expect_err("orphan identities")
                .class,
            ControlPlaneErrorClass::InvalidArgument
        );
    }

    #[test]
    fn appended_event_references_are_redacted_and_bounded_before_persistence() {
        let mut references = vec![ControlPlaneEvidenceRef {
            id: format!("evidence-token=secret-{}", "x".repeat(200)),
            kind: format!("transcript-token=secret-{}", "x".repeat(100)),
            uri: "https://user:password@example.invalid/log?token=secret#fragment".to_string(),
        }];
        normalize_event_references(&mut references).expect("normalize references");
        let encoded = serde_json::to_string(&references).expect("references");
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("password"));
        assert!(!encoded.contains("fragment"));
        assert!(references[0].id.len() <= super::ID_BOUND);
        assert!(references[0].kind.len() <= super::STATE_BOUND);
        assert!(references[0].uri.len() <= super::URI_BOUND);
    }

    #[test]
    fn external_event_append_cannot_claim_controller_action_namespaces() {
        let mut reserved_key = event_append_request();
        reserved_key.idempotency_key = "homeboy-internal-action:action.accepted:digest".to_string();
        let mut reserved_kind = event_append_request();
        reserved_kind.kind = "action.accepted".to_string();
        let mut reserved_source = event_append_request();
        reserved_source.source.component = "control-plane".to_string();

        for request in [reserved_key, reserved_kind, reserved_source] {
            assert_eq!(
                validate_external_event_append_request(&request)
                    .expect_err("reserved namespace")
                    .class,
                ControlPlaneErrorClass::InvalidArgument
            );
        }
    }

    #[test]
    fn event_pages_reject_non_monotonic_or_foreign_streams() {
        let run = RunId::new("run-events").expect("run");
        let error = event_page(run.clone(), vec![event(&run, 2), event(&run, 1)], None)
            .expect_err("non-monotonic stream");
        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);

        let foreign = RunId::new("foreign-run").expect("foreign run");
        let error =
            event_page(run.clone(), vec![event(&foreign, 1)], None).expect_err("foreign stream");
        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);

        let cursor = EventCursor::new("not-a-provider-cursor").expect("typed opaque cursor");
        let error = event_page(run, Vec::new(), Some(&cursor)).expect_err("invalid cursor");
        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);
    }

    /// A terminal record carrying none of the fixture's controller failure
    /// or delivery history, so only the cause under test can explain it.
    fn bare_terminal_snapshot(run_id: &str, state: RunExecutionState) -> RunSnapshot {
        let mut snapshot = snapshot(run_id, None);
        let metadata = snapshot.record.metadata.as_object_mut().expect("metadata");
        metadata.remove("cook_controller_failure");
        metadata.retain(|key, _| !key.starts_with("cook_delivery"));
        snapshot.record.set_state_for_test(state);
        snapshot
    }

    fn snapshot(run_id: &str, plan: Option<AgentTaskPlan>) -> RunSnapshot {
        RunSnapshot {
            record: record(run_id),
            plan,
            aggregate: None,
            cancellation_fence: None,
        }
    }

    /// A failed run with no aggregate outcome names the failure its runner
    /// job recorded: the remote command's envelope diagnostic and the stderr
    /// of the step that failed, not "no failure diagnostic was recorded".
    #[test]
    fn failed_runner_job_without_aggregate_projects_its_command_failure() {
        let mut snapshot = bare_terminal_snapshot("lab-offload-failed", RunExecutionState::Failed);
        let stdout = serde_json::to_string_pretty(&json!({
            "success": false,
            "data": {"setup_log": "npm ci: fetching package\n".repeat(500)},
            "summary": "Dependency step 'dependency.setup' failed for component 'demo'",
            "diagnostics": {
                "code": "dependency_step_failed",
                "message": "Dependency step 'dependency.setup' failed for component 'demo'",
                "details": {"cause": {"stderr": "npm ci\ndeps-runner.sh: line 133: lib.sh: No such file or directory\n"}},
            },
        }))
        .unwrap();
        snapshot.record.set_lab_handoff(
            &crate::agent_task_lifecycle::SealedWrite::for_test(),
            Some(
                crate::agent_task_lifecycle::AgentTaskLabHandoff::pending(
                    "homeboy-lab",
                    "2026-01-01T00:00:00Z".to_string(),
                    "2026-01-01T00:02:00Z".to_string(),
                )
                .accepted("job-1", "2026-01-01T00:01:00Z".to_string()),
            ),
        );
        snapshot.record.observe_runner_job_events(&[homeboy_core::api_jobs::JobEvent {
            sequence: 1,
            job_id: uuid::Uuid::nil(),
            kind: homeboy_core::api_jobs::JobEventKind::Error,
            timestamp_ms: 0,
            message: None,
            data: Some(json!({
                "error": "Remote command failed",
                "error_code": "remote.command_failed",
                "error_details": {"exit_code": 20, "stdout": format!("HOMEBOY_PROGRESS {{}}\n{stdout}\n"), "stderr": "HOMEBOY_PROGRESS {}\n"},
            })),
        }]);
        for summary in [false, true] {
            let blocker = project_snapshot(&snapshot, summary)
                .unwrap()
                .blocker
                .expect("runner job failure blocker");
            assert_eq!(blocker.code.as_deref(), Some("dependency_step_failed"));
            assert!(blocker.message.contains("dependency.setup"), "{blocker:?}");
            let details = blocker.details.expect("details");
            assert_eq!(details["exit_code"], 20);
            assert_eq!(details["runner_job_id"], "job-1");
            assert!(details["stderr_tail"]
                .as_str()
                .unwrap()
                .contains("No such file or directory"));
        }

        // Without an envelope, the error and its stderr tail are the cause.
        snapshot
            .record
            .observe_runner_job_events(&[homeboy_core::api_jobs::JobEvent {
                sequence: 1,
                job_id: uuid::Uuid::nil(),
                kind: homeboy_core::api_jobs::JobEventKind::Error,
                timestamp_ms: 0,
                message: None,
                data: Some(json!({
                    "error": "Remote command failed",
                    "error_details": {"exit_code": 2, "stderr": "fatal: no such checkout\n"},
                })),
            }]);
        let blocker = project_snapshot(&snapshot, false).unwrap().blocker.unwrap();
        assert_eq!(
            blocker.message,
            "Remote command failed (exit 2): fatal: no such checkout"
        );
    }

    /// A cancelled run names who cancelled it and why.
    #[test]
    fn cancelled_run_projects_its_cancellation_provenance() {
        let mut snapshot =
            bare_terminal_snapshot("superseded-attempt", RunExecutionState::Cancelled);
        snapshot
            .record
            .set_cancellation_for_test(crate::agent_task_lifecycle::RunCancellation {
                reason: Some("superseded_by_active_cook".into()),
                provenance: Some(json!({
                    "actor": "controller",
                    "cause": "operator_requested",
                    "reason": "superseded_by_active_cook",
                })),
                ..Default::default()
            });
        snapshot
            .record
            .cook_workspace_binding_for_test()
            .superseded_by_active_cook =
            Some(crate::agent_task_lifecycle::ActiveCookWorkspaceOwner {
                cook_id: "cook-2".into(),
                worktree: "repo@branch".into(),
                path: "/repo".into(),
            });
        let blocker = project_snapshot(&snapshot, false).unwrap().blocker.unwrap();
        assert_eq!(
            blocker.code.as_deref(),
            Some("cancelled.operator_requested")
        );
        assert_eq!(
            blocker.message,
            "cancelled by controller: superseded by active cook (active Cook `cook-2` owns `repo@branch`)"
        );
    }

    #[test]
    fn incomplete_review_snapshot_exposes_reason_and_override_command() {
        let mut snapshot = snapshot("incomplete-attempt", None);
        snapshot
            .record
            .set_state_for_test(RunExecutionState::CandidateRecoverable);
        snapshot.aggregate = Some(
            serde_json::from_value(json!({
                "plan_id": "incomplete-attempt",
                "totals": {"total": 1, "succeeded": 1, "failed": 0, "cancelled": 0, "skipped": 0},
                "outcomes": [{
                    "task_id": "task", "status": "succeeded",
                    "outputs": {"review_form": {
                        "pr_title": "Candidate", "summary": "Partial", "what_changed": ["Change"],
                        "completion": "incomplete", "incomplete_reason": "Regression still missing"
                    }}
                }]
            }))
            .unwrap(),
        );
        for summary in [false, true] {
            let resource = project_snapshot(&snapshot, summary).unwrap();
            let blocker = resource.blocker.unwrap();
            assert_eq!(blocker.code.as_deref(), Some("review_form.incomplete"));
            assert!(blocker.message.contains("Regression still missing"));
            assert_eq!(
                blocker.reason.unwrap(),
                crate::agent_task_service::incomplete_review_recovery_command("incomplete-attempt")
            );
        }
    }

    fn service() -> OrchestrationService<MapLookup> {
        let mut snapshots = BTreeMap::new();
        snapshots.insert(AGENT_TASK_RUN.to_string(), snapshot(AGENT_TASK_RUN, None));
        OrchestrationService::new(MapLookup { snapshots })
    }

    fn eligibility(
        resource: &homeboy_control_plane_contract::ControlPlaneRun,
        action: ControlPlaneAction,
    ) -> ControlPlaneActionAvailability {
        resource
            .action_eligibility
            .as_ref()
            .expect("projected action eligibility")
            .actions
            .iter()
            .find(|candidate| candidate.action == action)
            .expect("action")
            .availability
    }

    #[test]
    fn capabilities_advertise_only_wired_operations() {
        let capabilities = OrchestrationService::<LifecycleStoreLookup>::capabilities();
        assert_eq!(
            capabilities.operations,
            vec![
                ControlPlaneOperation::GetCapabilities,
                ControlPlaneOperation::ListMissions,
                ControlPlaneOperation::GetMission,
                ControlPlaneOperation::SubmitRun,
                ControlPlaneOperation::ListRuns,
                ControlPlaneOperation::GetRun,
                ControlPlaneOperation::ListRunTasks,
                ControlPlaneOperation::GetRunTask,
                ControlPlaneOperation::ListTaskAttempts,
                ControlPlaneOperation::GetTaskAttempt,
                ControlPlaneOperation::ListAttemptExecutions,
                ControlPlaneOperation::GetAttemptExecution,
                ControlPlaneOperation::ListRunArtifacts,
                ControlPlaneOperation::GetRunArtifact,
                ControlPlaneOperation::RegisterRunArtifact,
                ControlPlaneOperation::ListRunEvidence,
                ControlPlaneOperation::GetRunEvidence,
                ControlPlaneOperation::RegisterRunEvidence,
                ControlPlaneOperation::ListRunExternalReferences,
                ControlPlaneOperation::GetRunExternalReference,
                ControlPlaneOperation::RegisterRunExternalReference,
                ControlPlaneOperation::GetRunEvents,
                ControlPlaneOperation::GetRunEventRetention,
                ControlPlaneOperation::AppendRunEvent,
                ControlPlaneOperation::GetRunReview,
                ControlPlaneOperation::ExecuteRunAction,
            ]
        );
        assert!(capabilities.compatibility_windows.is_empty());
    }

    #[test]
    fn run_list_rows_omit_action_eligibility_that_single_run_reads_carry() {
        let mut snapshots = BTreeMap::new();
        snapshots.insert("run-summary".to_string(), snapshot("run-summary", None));
        let service = OrchestrationService::new(MapLookup { snapshots });

        let page = service
            .runs(&ControlPlaneRunListRequest::default())
            .expect("run page");
        assert_eq!(page.runs.len(), 1);
        assert!(page.runs[0].action_eligibility.is_none());
        let row = serde_json::to_value(&page.runs[0]).expect("serialize row");
        assert!(row.get("action_eligibility").is_none());

        let run = service
            .run(&RunId::new("run-summary").expect("run id"))
            .expect("single run");
        assert!(!run
            .action_eligibility
            .as_ref()
            .expect("single-run read carries action eligibility")
            .actions
            .is_empty());
    }

    #[test]
    fn task_discovery_is_run_scoped_bounded_and_cursor_bound() {
        let mut run_snapshot = snapshot("run-with-tasks", None);
        run_snapshot.record.tasks = [
            ("z-task", ControlPlaneState::Succeeded),
            ("a-task", ControlPlaneState::Running),
            ("m-task", ControlPlaneState::Blocked),
        ]
        .into_iter()
        .map(|(task_id, state)| {
            let mut task = AgentTaskRunTask::queued(task_id.to_string(), "fixture".to_string());
            task.set_state_for_test(state);
            task
        })
        .collect();
        run_snapshot.record.metadata["provider_executions"] = json!([
            {
                "key": "m-task:1",
                "task_id": "m-task",
                "attempt": 1,
                "state": "failed",
                "started_at": "2026-01-01T00:00:00Z",
                "finished_at": "2026-01-01T00:01:00Z",
                "owner_identity": "run-with-tasks:m-task:1"
            },
            {
                "key": "m-task:2",
                "task_id": "m-task",
                "attempt": 2,
                "state": "running",
                "started_at": "2026-01-01T00:02:00Z",
                "owner_identity": "run-with-tasks:m-task:2",
                "execution_identity": "run-with-tasks:m-task:2:execution"
            }
        ]);
        let service = OrchestrationService::new(MapLookup {
            snapshots: BTreeMap::from([("run-with-tasks".to_string(), run_snapshot)]),
        });
        let run = RunId::new("run-with-tasks").expect("run");
        let first = service
            .tasks(
                &run,
                &ControlPlaneTaskListRequest {
                    limit: 2,
                    ..Default::default()
                },
            )
            .expect("first task page");
        assert_eq!(
            first
                .tasks
                .iter()
                .map(|task| task.task.as_str())
                .collect::<Vec<_>>(),
            vec!["a-task", "m-task"]
        );
        assert!(first.has_more);
        let detail = service
            .task(&run, &TaskId::new("m-task").expect("task"))
            .expect("task detail");
        assert_eq!(detail.state, ControlPlaneState::Blocked);
        let second = service
            .tasks(
                &run,
                &ControlPlaneTaskListRequest {
                    cursor: first.next_cursor.clone(),
                    limit: 2,
                },
            )
            .expect("second task page");
        assert_eq!(second.tasks[0].task.as_str(), "z-task");
        assert!(!second.has_more);
        let attempts = service
            .attempts(
                &run,
                &TaskId::new("m-task").expect("task"),
                &ControlPlaneAttemptListRequest {
                    limit: 1,
                    ..Default::default()
                },
            )
            .expect("attempt page");
        assert_eq!(attempts.attempts[0].attempt_number, 1);
        assert!(attempts.has_more);
        let active = service
            .attempt(&run, &TaskId::new("m-task").expect("task"), 2)
            .expect("active attempt");
        assert_eq!(active.state, ControlPlaneState::Running);
        assert_eq!(
            active.execution.as_ref().map(ExecutionId::as_str),
            Some("run-with-tasks:m-task:2:execution")
        );
        let executions = service
            .executions(&run, &TaskId::new("m-task").expect("task"), 2)
            .expect("execution page");
        assert_eq!(executions.executions.len(), 1);
        let execution = service
            .execution(
                &run,
                &TaskId::new("m-task").expect("task"),
                2,
                &ExecutionId::new("run-with-tasks:m-task:2:execution").expect("execution"),
            )
            .expect("execution detail");
        assert_eq!(execution.attempt.as_str(), "run-with-tasks:m-task:2");
        let error = service
            .tasks(
                &RunId::new("another-run").expect("run"),
                &ControlPlaneTaskListRequest {
                    cursor: first.next_cursor,
                    limit: 2,
                },
            )
            .expect_err("cursor is bound to its run");
        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);

        let mut duplicate = snapshot("run-with-duplicates", None);
        duplicate.record.tasks = vec![
            {
                let mut task =
                    AgentTaskRunTask::queued("same-task".to_string(), "fixture".to_string());
                task.set_state_for_test(ControlPlaneState::Running);
                task
            },
            {
                let mut task =
                    AgentTaskRunTask::queued("same-task".to_string(), "fixture".to_string());
                task.set_state_for_test(ControlPlaneState::Succeeded);
                task
            },
        ];
        let duplicate_run = RunId::new("run-with-duplicates").expect("run");
        let duplicate_service = OrchestrationService::new(MapLookup {
            snapshots: BTreeMap::from([("run-with-duplicates".to_string(), duplicate)]),
        });
        let error = duplicate_service
            .tasks(&duplicate_run, &ControlPlaneTaskListRequest::default())
            .expect_err("duplicate task identities fail closed");
        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);
    }

    #[test]
    fn reference_registration_is_durable_idempotent_and_run_scoped() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            store.write_record(&record(AGENT_TASK_RUN)).expect("record");
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneReferenceRegistration {
                schema: CONTROL_PLANE_REFERENCE_REGISTRATION_SCHEMA.to_string(),
                idempotency_key: "external-runner-job-1".to_string(),
                actor: "broker:controller".to_string(),
                reference: ReferenceId::new("runner-job-1").expect("reference"),
                kind: "runner_job".to_string(),
                uri: "homeboy://runner/jobs/1?token=secret-token#fragment-secret".to_string(),
            };
            let first = register_reference_in_store(
                &store,
                &run,
                ControlPlaneReferenceType::ExternalReference,
                &request,
            )
            .expect("registration");
            let replay = register_reference_in_store(
                &store,
                &run,
                ControlPlaneReferenceType::ExternalReference,
                &request,
            )
            .expect("idempotent replay");
            assert_eq!(first, replay);
            assert!(!first.uri.contains("secret-token"));
            assert!(!first.uri.contains("fragment-secret"));
            let persisted = serde_json::to_string(
                &store.read_record(AGENT_TASK_RUN).expect("persisted record"),
            )
            .expect("serialize persisted record");
            assert!(!persisted.contains("external-runner-job-1"));
            assert!(!persisted.contains("secret-token"));
            assert!(!persisted.contains("fragment-secret"));
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let page = service
                .references(&run, ControlPlaneReferenceType::ExternalReference)
                .expect("reference page");
            assert_eq!(page.references, vec![first.clone()]);
            assert_eq!(
                service
                    .reference(
                        &run,
                        ControlPlaneReferenceType::ExternalReference,
                        &request.reference,
                    )
                    .expect("reference detail"),
                first
            );
            let mut conflicting = request;
            conflicting.uri = "homeboy://runner/jobs/2".to_string();
            let error = service
                .register_reference(
                    &run,
                    ControlPlaneReferenceType::ExternalReference,
                    &conflicting,
                )
                .expect_err("conflicting idempotency key");
            assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);
        });
    }

    #[test]
    fn automatic_references_have_stable_unique_identities_and_safe_uris() {
        let mut record = record(AGENT_TASK_RUN);
        record.artifact_refs = vec![
            AgentTaskArtifactRef {
                task_id: "task-with-unlabelled-artifacts".to_string(),
                kind: "patch".to_string(),
                uri: "https://example.test/first?token=secret#fragment".to_string(),
                role: None,
                label: None,
                semantic_key: None,
                size_bytes: None,
            },
            AgentTaskArtifactRef {
                task_id: "task-with-unlabelled-artifacts".to_string(),
                kind: "patch".to_string(),
                uri: "https://example.test/second".to_string(),
                role: None,
                label: None,
                semantic_key: None,
                size_bytes: None,
            },
            AgentTaskArtifactRef {
                task_id: "task-with-unlabelled-artifacts".to_string(),
                kind: "patch".to_string(),
                uri: "https://example.test/first?token=another-secret".to_string(),
                role: None,
                label: None,
                semantic_key: None,
                size_bytes: None,
            },
        ];

        let references = references_for_record(&record, ControlPlaneReferenceType::Artifact)
            .expect("automatic references");

        assert_eq!(references.len(), 2);
        assert_ne!(references[0].reference, references[1].reference);
        assert!(references
            .iter()
            .all(|reference| !reference.uri.contains("secret")));
        assert!(references
            .iter()
            .all(|reference| !reference.uri.contains('#')));
    }

    #[test]
    fn malformed_durable_reference_registry_fails_closed() {
        let mut record = record(AGENT_TASK_RUN);
        record.metadata["control_plane_references"] = json!({ "unexpected": true });

        let error = references_for_record(&record, ControlPlaneReferenceType::ExternalReference)
            .expect_err("malformed registry");

        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);

        record.metadata["control_plane_references"] = json!([{
            "reference_type": "external_reference",
            "reference": "runner?token=secret",
            "kind": "runner_job",
            "uri": "homeboy://runner/jobs/1",
            "registered_at": "2026-01-01T00:00:00Z",
            "actor": "broker:controller",
            "idempotency_digest": "a".repeat(64),
        }]);
        references_for_record(&record, ControlPlaneReferenceType::ExternalReference)
            .expect_err("unsafe persisted identity");

        record.metadata["control_plane_references"] = Value::Array(
            (0..=super::REGISTERED_REFERENCE_BOUND)
                .map(|index| {
                    json!({
                        "reference_type": "artifact",
                        "reference": format!("artifact-{index}"),
                        "kind": "patch",
                        "uri": format!("homeboy://artifact/{index}"),
                        "registered_at": "2026-01-01T00:00:00Z",
                        "actor": "broker:controller",
                        "idempotency_digest": "a".repeat(64),
                    })
                })
                .collect(),
        );
        let error = references_for_record(&record, ControlPlaneReferenceType::Artifact)
            .expect_err("over-bound registry");
        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);
    }

    #[test]
    fn mission_cursor_round_trips_and_rejects_unknown_encodings() {
        let position = homeboy_core::observation::MissionCursor {
            created_at: "2026-01-01T00:00:00Z".to_string(),
            id: "mission-1".to_string(),
        };
        let cursor = encode_mission_cursor(&position).expect("encode cursor");
        assert_eq!(
            decode_mission_cursor(&cursor).expect("decode cursor"),
            position
        );
        let error = decode_mission_cursor(
            &homeboy_control_plane_contract::MissionCursor::new("not-a-mission-cursor")
                .expect("opaque cursor"),
        )
        .expect_err("invalid cursor");
        assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);
    }

    #[test]
    fn lifecycle_store_run_discovery_uses_bounded_keyset_pages() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            for (run_id, submitted_at) in [
                ("run-oldest", "2026-01-01T00:00:00Z"),
                ("run-middle", "2026-01-02T00:00:00Z"),
                ("run-newest", "2026-01-03T00:00:00Z"),
            ] {
                let mut record = record(run_id);
                record.submitted_at = submitted_at.to_string();
                record.metadata = json!({
                    "fanout": {
                        "id": if run_id == "run-oldest" {
                            "mission-b"
                        } else {
                            "mission-a"
                        }
                    }
                });
                store.write_record(&record).expect("record");
            }
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));

            let first = service
                .runs(&ControlPlaneRunListRequest {
                    limit: 2,
                    ..Default::default()
                })
                .expect("first page");
            assert_eq!(
                first
                    .runs
                    .iter()
                    .map(|run| run.run.as_str())
                    .collect::<Vec<_>>(),
                vec!["run-newest", "run-middle"]
            );
            assert!(first.has_more);

            let second = service
                .runs(&ControlPlaneRunListRequest {
                    mission: None,
                    cursor: first.next_cursor,
                    limit: 2,
                })
                .expect("second page");
            assert_eq!(second.runs[0].run.as_str(), "run-oldest");
            assert!(!second.has_more);
            assert!(second.next_cursor.is_none());

            let mission_a = MissionId::new("mission-a").expect("mission");
            let filtered_first = service
                .runs(&ControlPlaneRunListRequest {
                    mission: Some(mission_a.clone()),
                    limit: 1,
                    ..Default::default()
                })
                .expect("first filtered page");
            assert_eq!(filtered_first.runs[0].run.as_str(), "run-newest");
            assert!(filtered_first.has_more);
            let filtered_second = service
                .runs(&ControlPlaneRunListRequest {
                    mission: Some(mission_a),
                    cursor: filtered_first.next_cursor.clone(),
                    limit: 1,
                })
                .expect("second filtered page");
            assert_eq!(filtered_second.runs[0].run.as_str(), "run-middle");
            assert!(!filtered_second.has_more);
            let mismatch = service
                .runs(&ControlPlaneRunListRequest {
                    mission: Some(MissionId::new("mission-b").expect("mission")),
                    cursor: filtered_first.next_cursor,
                    limit: 1,
                })
                .expect_err("cursor is bound to its mission filter");
            assert_eq!(mismatch.class, ControlPlaneErrorClass::InvalidArgument);
            let unknown = service
                .runs(&ControlPlaneRunListRequest {
                    mission: None,
                    cursor: Some(RunCursor::new("not-a-run-cursor").expect("opaque cursor")),
                    limit: 10,
                })
                .expect_err("invalid cursor");
            assert_eq!(unknown.class, ControlPlaneErrorClass::InvalidArgument);
        });
    }

    #[test]
    fn registered_provider_submits_a_prepared_controller_plan_once() {
        with_isolated_home(|_| {
            let run_id = "prepared-control-plane-run";
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let mut plan = AgentTaskPlan::new("prepared-plan", Vec::new());
            plan.metadata = json!({
                "fanout": {
                    "id": "prepared-fanout-mission",
                    "plane": "isolated_tasks"
                }
            });
            store
                .write_controller_plan(run_id, &plan)
                .expect("prepared plan");
            let request = ControlPlaneSubmissionRequest {
                schema: CONTROL_PLANE_SUBMISSION_REQUEST_SCHEMA.to_string(),
                idempotency_key: run_id.to_string(),
                actor: "control-plane-test".to_string(),
                run: RunId::new(run_id).expect("run"),
                queue_only: true,
            };

            let first = RegisteredProvider.submit(&request).expect("submit");
            let replay = RegisteredProvider.submit(&request).expect("replay");
            assert_eq!(first.acknowledgement, replay.acknowledgement);
            assert_eq!(first.run.as_str(), run_id);
            assert!(first.queued);
            assert_eq!(first.outcome, ControlPlaneActionOutcome::Succeeded);
            assert_eq!(replay.outcome, ControlPlaneActionOutcome::Succeeded);
            assert!(store.record_exists(run_id).expect("record exists"));
            assert_eq!(
                first
                    .resource
                    .mission
                    .as_ref()
                    .map(|mission| mission.as_str()),
                Some("prepared-fanout-mission")
            );
            let mission = RegisteredProvider
                .mission(&MissionId::new("prepared-fanout-mission").expect("mission"))
                .expect("mission detail");
            assert_eq!(mission.run_count, 1);
            let missions = RegisteredProvider
                .missions(&ControlPlaneMissionListRequest {
                    limit: 1,
                    ..Default::default()
                })
                .expect("mission page");
            assert_eq!(missions.missions, vec![mission]);
            assert!(!missions.has_more);
            assert_eq!(
                store
                    .read_record(run_id)
                    .expect("record")
                    .metadata
                    .pointer("/fanout/id")
                    .and_then(Value::as_str),
                Some("prepared-fanout-mission")
            );

            for invalid_run in ["prepared/control-plane-run", &"x".repeat(257)] {
                let invalid = ControlPlaneSubmissionRequest {
                    schema: CONTROL_PLANE_SUBMISSION_REQUEST_SCHEMA.to_string(),
                    idempotency_key: invalid_run.to_string(),
                    actor: "control-plane-test".to_string(),
                    run: RunId::new(invalid_run).expect("opaque run"),
                    queue_only: true,
                };
                let error = RegisteredProvider
                    .submit(&invalid)
                    .expect_err("unsafe staged-plan identity");
                assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);
            }

            let malformed_run = "malformed-fanout-run";
            let mut malformed_plan = AgentTaskPlan::new("malformed-fanout-plan", Vec::new());
            malformed_plan.metadata = json!({ "fanout": { "id": AGENT_TASK_RUN } });
            store
                .write_controller_plan(malformed_run, &malformed_plan)
                .expect("staged malformed plan");
            let malformed_request = ControlPlaneSubmissionRequest {
                schema: CONTROL_PLANE_SUBMISSION_REQUEST_SCHEMA.to_string(),
                idempotency_key: malformed_run.to_string(),
                actor: "control-plane-test".to_string(),
                run: RunId::new(malformed_run).expect("run"),
                queue_only: true,
            };
            RegisteredProvider
                .submit(&malformed_request)
                .expect_err("run-shaped fanout cannot be persisted as a mission");
            assert!(!store.record_exists(malformed_run).expect("record absent"));
        });
    }

    #[test]
    fn review_preserves_authoritative_aggregate_absence() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let mut persisted = record(AGENT_TASK_RUN);
            persisted.metadata["cook_id"] = json!("unverified-cook");
            // The stored outcome is authoritative even without an aggregate (#19398).
            persisted.set_state_for_test(RunExecutionState::CandidateRecoverable);
            store.write_record(&persisted).expect("record");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));

            let review = service
                .review(
                    &RunId::new(AGENT_TASK_RUN).expect("run"),
                    &ControlPlaneRunReviewRequest::default(),
                )
                .expect("review");

            let detail = service
                .run(&RunId::new(AGENT_TASK_RUN).expect("run"))
                .expect("canonical detail");
            assert_eq!(review.resource, detail);
            assert_eq!(
                review.resource.state,
                ControlPlaneState::CandidateRecoverable
            );
            assert_eq!(review.evidence["record"]["state"], "candidate_recoverable");

            assert!(review.evidence["aggregate"].is_null());
            assert_eq!(
                review.evidence["read"]["unavailable_sources"][0]["source"],
                "aggregate"
            );
            assert_eq!(
                review.evidence["read"]["unavailable_sources"][0]["reason_code"],
                "durable_read.authoritative_aggregate_absent"
            );
        });
    }

    #[test]
    fn review_pr_receipts_share_completion_identity_without_mutating_records() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            let cases = [
                (
                    json!({ "status": "review_ready", "pr_number": 42 }),
                    true,
                    Some("42"),
                ),
                (
                    json!({ "status": "draft_published", "pr": { "number": 42 } }),
                    true,
                    Some("42"),
                ),
                (
                    json!({ "status": "review_ready", "pr_url": "https://example.invalid/pr/42" }),
                    true,
                    Some("https://example.invalid/pr/42"),
                ),
                (
                    json!({ "status": "draft_published", "pr": { "url": "https://example.invalid/pr/42" } }),
                    true,
                    Some("https://example.invalid/pr/42"),
                ),
                (
                    json!({ "status": "review_ready", "pull_request_url": "https://example.invalid/pr/42" }),
                    true,
                    Some("https://example.invalid/pr/42"),
                ),
                (
                    json!({ "status": "review_ready", "pr_number": null, "pr_url": "", "pr": { "number": 42 } }),
                    true,
                    Some("42"),
                ),
                (
                    json!({ "status": "draft_published", "pr_url": "", "pull_request_url": "https://example.invalid/pr/42" }),
                    true,
                    Some("https://example.invalid/pr/42"),
                ),
                (json!({ "status": "review_ready" }), false, None),
                (
                    json!({ "status": "draft_published", "pr_url": " \t", "pr_number": 0 }),
                    false,
                    None,
                ),
                (
                    json!({ "status": "review_ready", "pr_number": "42", "pr_url": 42 }),
                    false,
                    None,
                ),
                (
                    json!({ "status": "completed", "pr_number": 42 }),
                    false,
                    Some("42"),
                ),
                (
                    json!({ "status": "failed", "pr_number": 42 }),
                    false,
                    Some("42"),
                ),
                (
                    json!({ "status": "pending", "pr_number": 42 }),
                    false,
                    Some("42"),
                ),
                (Value::Null, false, None),
            ];
            for (index, (receipt, finalized, identity)) in cases.into_iter().enumerate() {
                let run_id = format!("receipt-{index}");
                let mut persisted = record(&run_id);
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    &mut persisted.metadata,
                    "/finalization",
                    receipt.clone(),
                );
                // The publication receipt is the completion authority even
                // when a promotion snapshot still says verification_pending.
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    &mut persisted.metadata,
                    "/promotion/status",
                    json!("verification_pending"),
                );
                store.write_record(&persisted).expect("persist receipt");
                let run = RunId::new(&run_id).expect("run");
                let rows_before = store.read_record_page(None, 100).expect("rows before");
                let events_before = service.events(&run, None).expect("events before");
                let review = service
                    .review(&run, &ControlPlaneRunReviewRequest::default())
                    .expect("review durable receipt");
                assert_eq!(
                    crate::orchestration::canonical_candidate_from_durable_record(&persisted, None)
                        .expect("status projection"),
                    review.evidence["canonical_candidate"],
                );
                let detail = service.run(&run).expect("detail");
                let listed = service
                    .runs(&ControlPlaneRunListRequest {
                        limit: 100,
                        ..Default::default()
                    })
                    .expect("list")
                    .runs
                    .into_iter()
                    .find(|resource| resource.run == run)
                    .expect("listed exact row");
                let completion = crate::agent_task_service::cook_completion(
                    None,
                    true,
                    Some(&receipt),
                    Some(&run_id),
                );
                assert_eq!(
                    completion.is_some_and(|completion| completion.pr_finalized),
                    finalized,
                    "{receipt}"
                );
                assert_eq!(
                    review.evidence["canonical_candidate"]["finalized"], finalized,
                    "{receipt}"
                );
                assert_eq!(
                    review.evidence["execution_states"]["finalization"]["finalized"], finalized,
                    "{receipt}"
                );
                if finalized {
                    assert_eq!(
                        review.evidence["execution_states"]["finalization"]["state"],
                        "completed"
                    );
                } else {
                    assert_ne!(
                        review.evidence["execution_states"]["finalization"]["state"],
                        "completed"
                    );
                }
                assert_eq!(
                    detail
                        .publication
                        .as_ref()
                        .and_then(|publication| publication.id.as_deref()),
                    identity
                );
                assert_eq!(listed.publication, detail.publication);
                assert_eq!(review.resource.publication, detail.publication);
                assert_eq!(
                    review.evidence["execution_states"]["gate"]["state"],
                    "not_run"
                );
                assert_eq!(
                    store.read_record_page(None, 100).expect("rows after"),
                    rows_before
                );
                assert_eq!(
                    service.events(&run, None).expect("events after"),
                    events_before
                );
            }
        });
    }

    #[test]
    fn review_preserved_gate_candidate_keeps_one_rooted_subject_and_selection() {
        with_isolated_home(|_| {
            let context = homeboy_core::test_support::HermeticTestContext::new();
            let store = AgentTaskLifecycleStore::new(context.path_roots());
            let cook_id = "preserved-gate-cook";
            let candidate_id = "preserved-gate-cook-attempt-1";
            let latest_id = "preserved-gate-cook-attempt-2";
            let mut candidate = record(candidate_id);
            candidate.set_state_for_test(RunExecutionState::CandidateRecoverable);
            candidate.metadata["cook_id"] = json!(cook_id);
            crate::agent_task_service::set_cook_delivery_artifact_for_test(
                &mut candidate.metadata,
                "/promotion",
                json!({ "status": "gate_failed" }),
            );
            let mut latest = record(latest_id);
            latest.metadata["cook_id"] = json!(cook_id);
            latest.metadata["cook_attempt"] = json!(2);
            crate::agent_task_service::set_cook_delivery_artifact_for_test(
                &mut latest.metadata,
                "/promotion",
                Value::Null,
            );
            crate::agent_task_service::set_cook_delivery_artifact_for_test(
                &mut latest.metadata,
                "/finalization",
                Value::Null,
            );
            for (attempt, row) in [(1, &candidate), (2, &latest)] {
                store.write_record(row).expect("rooted record");
                store
                    .record_cook_attempt(cook_id, attempt, &row.run_id)
                    .expect("rooted index attempt");
            }
            // Colliding ambient IDs must never supply this service's evidence.
            let ambient = AgentTaskLifecycleStore::from_environment().expect("ambient");
            let mut foreign = record(candidate_id);
            crate::agent_task_service::set_cook_delivery_artifact_for_test(
                &mut foreign.metadata,
                "/finalization",
                json!({ "status": "review_ready", "pr_number": 999 }),
            );
            ambient.write_record(&foreign).expect("foreign sentinel");
            let foreign_before = ambient.read_record(candidate_id).expect("sentinel before");
            let rows_before = store.read_record_page(None, 20).expect("rows before");
            let index_before = serde_json::to_value(store.read_cook_index(cook_id).expect("index"))
                .expect("index value");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            let review = service
                .review(
                    &RunId::new(cook_id).expect("alias"),
                    &ControlPlaneRunReviewRequest::default(),
                )
                .expect("rooted preserved-candidate review");
            assert_eq!(review.run.as_str(), candidate_id);
            assert_eq!(review.resource.run.as_str(), candidate_id);
            assert_eq!(
                review.resource.state,
                ControlPlaneState::CandidateRecoverable
            );
            assert_eq!(review.evidence["record"]["run_id"], candidate_id);
            assert_eq!(review.evidence["artifacts"]["run_id"], candidate_id);
            assert_eq!(review.evidence["retry_context"]["run_id"], candidate_id);
            assert_eq!(
                review.evidence["candidate_selection"]["run_id"],
                candidate_id
            );
            assert_eq!(review.evidence["candidate_selection"]["attempt"], 1);
            assert_eq!(
                review.evidence["candidate_selection"]["latest_attempt_run_id"],
                latest_id
            );
            assert!(review.evidence["candidate_selection"]["skipped_newer_run_ids"].is_null());
            assert_eq!(review.evidence["contributing_attempt"]["run_id"], latest_id);
            assert_eq!(review.evidence["canonical_candidate"]["finalized"], false);
            assert!(review.evidence["aggregate"].is_null());
            assert_eq!(
                store.read_record_page(None, 20).expect("rows after"),
                rows_before
            );
            assert_eq!(
                serde_json::to_value(store.read_cook_index(cook_id).expect("index after"))
                    .expect("index value after"),
                index_before
            );
            assert_eq!(
                ambient.read_record(candidate_id).expect("sentinel after"),
                foreign_before
            );
        });
    }

    #[test]
    fn review_evidence_is_redacted_and_byte_bounded() {
        let evidence = bounded_review_evidence(json!({
            "record": { "api_token": "super-secret" },
            "aggregate": "x".repeat(REVIEW_EVIDENCE_BOUND * 2),
        }));
        let serialized = serde_json::to_vec(&evidence).expect("evidence JSON");

        assert!(!String::from_utf8_lossy(&serialized).contains("super-secret"));
        assert!(serialized.len() <= REVIEW_EVIDENCE_BOUND);
        assert_eq!(evidence["aggregate"]["details_omitted"], true);
    }

    #[test]
    fn review_failure_diagnostics_are_redacted_bounded_and_failure_only() {
        let mut aggregate: crate::agent_task_schedule::AgentTaskAggregate =
            serde_json::from_value(json!({
                "schema": "homeboy/agent-task-aggregate/v1",
                "plan_id": "plan",
                "status": "failed",
                "totals": { "skipped": 0 }
            }))
            .expect("aggregate");
        aggregate.outcomes = vec![
            crate::agent_task::AgentTaskOutcome {
                task_id: "failed".to_string(),
                status: crate::agent_task::AgentTaskOutcomeStatus::Failed,
                outputs: json!({ "diagnostics": [{
                    "class": "provider.error",
                    "message": format!("token=secret {}", "x".repeat(1_000))
                }] }),
                ..Default::default()
            },
            crate::agent_task::AgentTaskOutcome {
                task_id: "success".to_string(),
                status: crate::agent_task::AgentTaskOutcomeStatus::Succeeded,
                diagnostics: vec![serde_json::from_value(json!({
                    "class": "provider.success",
                    "message": "successful wrapper diagnostic"
                }))
                .expect("diagnostic")],
                ..Default::default()
            },
        ];

        let reasons = review_failure_reasons(&aggregate);

        assert_eq!(reasons.len(), 1);
        assert!(
            reasons[0]["message"].as_str().is_some_and(|message| message
                .starts_with("token=[REDACTED]")
                && message.len() <= 259)
        );
    }

    #[test]
    fn review_redacts_automatic_retention_inventory() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let mut run = record(AGENT_TASK_RUN);
            run.metadata["automatic_artifact_retention"] = json!({
                "worktree_count": 2,
                "worktrees": ["/private/unrelated-one", "/private/unrelated-two"],
            });
            run.metadata["automatic_artifact_retention_inaccessible_roots"] = json!({
                "worktrees": ["/private/inaccessible"],
            });
            store.write_record(&run).expect("record");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));

            let review = service
                .review(
                    &RunId::new(AGENT_TASK_RUN).expect("run"),
                    &ControlPlaneRunReviewRequest::default(),
                )
                .expect("review");

            assert!(review.evidence["record"]["metadata"]
                .get("automatic_artifact_retention")
                .is_none());
            assert!(review.evidence["record"]["metadata"]
                .get("automatic_artifact_retention_inaccessible_roots")
                .is_none());
            assert_eq!(review.evidence["cleanup_evidence"][0]["count"], 2);
            assert_eq!(review.evidence["cleanup_evidence"][1]["count"], 1);
            let serialized = serde_json::to_string(&review).expect("review JSON");
            assert!(!serialized.contains("super-secret"));
            assert!(!serialized.contains("/private/unrelated-one"));
            assert!(!serialized.contains("/private/inaccessible"));
        });
    }

    #[test]
    fn terminal_cancel_is_replayed_and_conflicting_key_reuse_is_rejected() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            store.write_record(&record(AGENT_TASK_RUN)).expect("record");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:cancel-request-1".to_string()),
                action: ControlPlaneAction::Cancel,
                idempotency_key: "cancel-request-1".to_string(),
                actor: "test".to_string(),
                expected_updated_at: Some("2026-01-01T00:01:00Z".to_string()),
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                    data: json!({ "reason": "no longer needed" }),
                },
                confirmed: true,
            };
            let first = service
                .execute_action(&run, &request)
                .expect("first action");
            assert_eq!(first.outcome, ControlPlaneActionOutcome::AlreadySatisfied);
            let result: ControlPlaneCancelResult =
                serde_json::from_value(first.result.data.clone())
                    .expect("typed cancellation result");
            assert_eq!(
                result.disposition,
                ControlPlaneCancelDisposition::TerminalWithoutCancellation
            );
            assert!(result.terminal);
            assert_eq!(
                service.execute_action(&run, &request).expect("replay"),
                first
            );
            let durable_events = service.events(&run, None).expect("durable action events");
            let event_kinds = durable_events
                .events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                &event_kinds[..3],
                ["gate.started", "gate.result", "gate.completed"]
            );
            assert_eq!(
                event_kinds
                    .iter()
                    .copied()
                    .filter(|kind| kind.starts_with("action."))
                    .collect::<Vec<_>>(),
                vec!["action.accepted", "action.already_satisfied"]
            );
            let accepted_event = durable_events
                .events
                .iter()
                .find(|event| event.kind == "action.accepted")
                .expect("accepted action event");
            assert_eq!(accepted_event.data["actor"], "test");
            assert_eq!(accepted_event.data["confirmed"], true);
            assert_eq!(
                accepted_event.data["expected_updated_at"],
                "2026-01-01T00:01:00Z"
            );
            assert_eq!(
                accepted_event.data["acknowledgement"],
                first.acknowledgement
            );
            let logs =
                crate::agent_task_lifecycle::logs_in_store(&service.lookup.store, run.as_str())
                    .expect("canonical logs");
            assert_eq!(
                logs.events
                    .iter()
                    .map(|event| event.kind.as_str())
                    .collect::<Vec<_>>(),
                durable_events
                    .events
                    .iter()
                    .map(|event| event.kind.as_str())
                    .collect::<Vec<_>>(),
                "CLI logs and service events share the canonical ledger"
            );
            let mut conflicting = request;
            conflicting.parameters.data = json!({ "reason": "different reason" });
            let error = service
                .execute_action(&run, &conflicting)
                .expect_err("conflicting key");
            assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);
            assert_eq!(
                service
                    .events(&run, None)
                    .expect("conflict does not append events")
                    .events
                    .len(),
                durable_events.events.len()
            );

            let stale = ControlPlaneActionRequest {
                effect_id: EffectId("test:cancel-request-stale".to_string()),
                idempotency_key: "cancel-request-stale".to_string(),
                expected_updated_at: Some("2025-12-31T23:59:59Z".to_string()),
                ..conflicting
            };
            let error = service
                .execute_action(&run, &stale)
                .expect_err("stale explicit fence");
            assert_eq!(error.class, ControlPlaneErrorClass::InvalidArgument);
            assert!(error.message.contains("eligibility fence"));
            assert_eq!(
                service
                    .events(&run, None)
                    .expect("stale fence does not append events")
                    .events
                    .len(),
                durable_events.events.len()
            );

            for index in 0..100 {
                let mut filler = event_append_request();
                filler.idempotency_key = format!("retention-filler-{index}");
                filler.kind = "run.progress".to_string();
                super::append_event_in_store(&service.lookup.store, &run, &filler)
                    .expect("append retention filler");
            }
            assert!(
                crate::agent_task_lifecycle::logs_in_store(&service.lookup.store, run.as_str(),)
                    .expect("logs after retention")
                    .events
                    .iter()
                    .all(|event| !event.kind.starts_with("action.")),
                "compact receipts suppress legacy action synthesis after payload retention"
            );
        });
    }

    #[test]
    fn effect_status_survives_restart_and_preserves_the_immutable_request() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            store.write_record(&record(AGENT_TASK_RUN)).expect("record");
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:status-succeeded".to_string()),
                action: ControlPlaneAction::Cancel,
                idempotency_key: "status-succeeded".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                    data: json!({ "reason": "stop" }),
                },
                confirmed: true,
            };
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            assert_eq!(
                service
                    .effect_status(&run, &request.effect_id)
                    .expect("not started")
                    .state,
                ControlPlaneEffectExecutionState::NotStarted
            );
            let first = service
                .execute_action(&run, &request)
                .expect("first action");
            drop(service);

            let restarted = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            let status = restarted
                .effect_status(&run, &request.effect_id)
                .expect("restarted status");
            assert_eq!(status.state, ControlPlaneEffectExecutionState::Succeeded);
            assert_eq!(status.acknowledgement, Some(first.clone()));
            assert_eq!(
                restarted
                    .execute_action(&run, &request)
                    .expect("duplicate replay"),
                first
            );
        });
    }

    #[test]
    fn accepted_cancel_returns_the_converged_resource_and_replays_without_waiting_again() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            crate::agent_task_lifecycle::submit_plan_in_store(
                &store,
                &AgentTaskPlan::new("cancel-converges", Vec::new()),
                Some(AGENT_TASK_RUN),
            )
            .expect("queued record");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:cancel-converges-1".to_string()),
                action: ControlPlaneAction::Cancel,
                idempotency_key: "cancel-converges-1".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                    data: json!({ "reason": "not selected" }),
                },
                confirmed: true,
            };

            let first = service.execute_action(&run, &request).expect("cancel");
            let result: ControlPlaneCancelResult =
                serde_json::from_value(first.result.data.clone())
                    .expect("typed cancellation result");
            assert_eq!(first.outcome, ControlPlaneActionOutcome::Succeeded);
            assert_eq!(first.resource.state, ControlPlaneState::Cancelled);
            assert_eq!(result.disposition, ControlPlaneCancelDisposition::Cancelled);
            assert!(result.terminal);
            assert_eq!(result.poll_count, 0);
            assert_eq!(
                service.execute_action(&run, &request).expect("replay"),
                first
            );
        });
    }

    #[test]
    fn cancel_action_is_already_satisfied_when_the_run_finishes_after_admission() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            crate::agent_task_lifecycle::submit_plan_in_store(
                &store,
                &AgentTaskPlan::new("cancel-finishes-after-admit", Vec::new()),
                Some(AGENT_TASK_RUN),
            )
            .expect("queued record");
            crate::agent_task_lifecycle::install_before_resolved_cancellation_for_test(|| {
                crate::agent_task_lifecycle::rewrite_record_for_test(AGENT_TASK_RUN, |record| {
                    record.set_state_for_test(RunExecutionState::Succeeded);
                })
                .expect("finish after admission");
            });
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:cancel-finishes-after-admit".to_string()),
                action: ControlPlaneAction::Cancel,
                idempotency_key: "cancel-finishes-after-admit".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                    data: json!({ "reason": "stop" }),
                },
                confirmed: true,
            };

            let acknowledgement = service
                .execute_action(&run, &request)
                .expect("terminal race is already satisfied");
            assert_eq!(
                acknowledgement.outcome,
                ControlPlaneActionOutcome::AlreadySatisfied
            );
            assert_eq!(acknowledgement.resource.state, ControlPlaneState::Succeeded);
        });
    }

    #[test]
    fn cancel_action_preserves_unrelated_errors_when_the_run_is_terminal() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            crate::agent_task_lifecycle::submit_plan_in_store(
                &store,
                &AgentTaskPlan::new("cancel-preserve-error", Vec::new()),
                Some(AGENT_TASK_RUN),
            )
            .expect("queued record");
            crate::agent_task_lifecycle::install_before_resolved_cancellation_for_test(|| {
                crate::agent_task_lifecycle::rewrite_record_for_test(AGENT_TASK_RUN, |record| {
                    record.set_state_for_test(RunExecutionState::Succeeded);
                })
                .expect("finish after admission");
            });
            crate::agent_task_lifecycle::install_resolved_cancel_error_for_test(
                homeboy_core::Error::internal_unexpected("injected persistence failure"),
            );
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:cancel-preserve-error".to_string()),
                action: ControlPlaneAction::Cancel,
                idempotency_key: "cancel-preserve-error".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                    data: json!({ "reason": "stop" }),
                },
                confirmed: true,
            };

            let acknowledgement = service
                .execute_action(&run, &request)
                .expect("failed acknowledgement");
            assert_eq!(acknowledgement.outcome, ControlPlaneActionOutcome::Failed);
            assert!(acknowledgement
                .message
                .as_deref()
                .is_some_and(|message| message.contains("injected persistence failure")));
        });
    }

    #[test]
    fn exact_cancel_does_not_follow_a_rebound_cook_alias() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let cook_id = "cook-cancel-alias-rebind";
            let first_id = crate::agent_task_lifecycle::cook_attempt_run_id(cook_id, 1);
            let second_id = crate::agent_task_lifecycle::cook_attempt_run_id(cook_id, 2);
            crate::agent_task_lifecycle::submit_plan_in_store(
                &store,
                &AgentTaskPlan::new("alias-first", Vec::new()),
                Some(&first_id),
            )
            .expect("first attempt");
            crate::agent_task_lifecycle::submit_plan_in_store(
                &store,
                &AgentTaskPlan::new("alias-second", Vec::new()),
                Some(&second_id),
            )
            .expect("second attempt");
            store
                .record_cook_attempt(cook_id, 1, &first_id)
                .expect("index first");
            store
                .record_cook_attempt(cook_id, 2, &second_id)
                .expect("rebind alias");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:cancel-exact-after-rebind".to_string()),
                action: ControlPlaneAction::Cancel,
                idempotency_key: "cancel-exact-after-rebind".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                    data: json!({ "reason": "stop first attempt" }),
                },
                confirmed: true,
            };

            let cancelled = service
                .execute_action(&RunId::new(&first_id).expect("first"), &request)
                .expect("cancel exact attempt");
            assert_eq!(cancelled.outcome, ControlPlaneActionOutcome::Succeeded);
            assert_eq!(cancelled.run.as_str(), first_id);
            assert_eq!(
                store.read_record(&first_id).expect("first").state(),
                RunExecutionState::Cancelled
            );
            assert_eq!(
                store.read_record(&second_id).expect("second").state(),
                RunExecutionState::Queued
            );
        });
    }

    /// A gate-failed attempt is durably candidate-recoverable, which counts as
    /// terminal, while its Cook loop is still choosing a gate-fix attempt.
    /// Cancelling the Cook itself must close the mission (#15695).
    #[test]
    fn cancel_scope_distinguishes_cook_from_candidate_attempt() {
        for (case, target_attempt, verifying, continuing) in [
            ("alias", false, false, false),
            ("attempt", true, false, false),
            ("live-verification", false, true, false),
            ("live-continuation-alias", false, false, true),
            ("live-continuation-attempt", true, false, true),
        ] {
            with_isolated_home(|_| {
                let store = AgentTaskLifecycleStore::from_environment().expect("store");
                let cook_id = format!("cook-cancel-fence-{case}");
                let attempt_id = crate::agent_task_lifecycle::cook_attempt_run_id(&cook_id, 1);
                crate::agent_task_lifecycle::submit_plan_in_store(
                    &store,
                    &AgentTaskPlan::new("fence-first", Vec::new()),
                    Some(&attempt_id),
                )
                .expect("attempt");
                store
                    .mutate_record(&attempt_id, |record| {
                        record.set_state_for_test(RunExecutionState::CandidateRecoverable);
                        record.metadata["cook_id"] = json!(cook_id);
                        if continuing {
                            record.set_cook_continuation_for_test(Some(
                                crate::agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test(&cook_id),
                            ));
                        }
                        if verifying {
                            crate::agent_task_service::set_cook_delivery_artifact_for_test(
                                &mut record.metadata,
                                "/promotion/status",
                                json!("verification_pending"),
                            );
                        }
                        true
                    })
                    .expect("gate-failed candidate");
                store
                    .record_cook_attempt(&cook_id, 1, &attempt_id)
                    .expect("index");
                let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
                let request = ControlPlaneActionRequest {
                    schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                    effect_id: EffectId(format!("test:cancel-fence-{case}")),
                    action: ControlPlaneAction::Cancel,
                    idempotency_key: format!("cancel-fence-{case}"),
                    actor: "test".to_string(),
                    expected_updated_at: None,
                    parameters: ControlPlaneActionPayload {
                        schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                        data: json!({ "reason": "operator stop" }),
                    },
                    confirmed: true,
                };
                let target = if target_attempt {
                    &attempt_id
                } else {
                    &cook_id
                };

                let recipe_store =
                    crate::agent_task_service::CookRecipeStore::from_current_data_root()
                        .expect("recipe store");
                let _driver = verifying.then(|| {
                    recipe_store
                        .try_acquire_cook_driver(&cook_id)
                        .unwrap()
                        .unwrap()
                });
                // Observe the driver from a different thread, as a cancel CLI does.
                let cancelled = std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            service
                                .execute_action(&RunId::new(target).expect("target"), &request)
                                .expect("cancel")
                        })
                        .join()
                        .unwrap()
                });

                // Cancellation now closes the candidate rather than merely
                // acknowledging its old terminal latch, even with a live driver.
                assert_eq!(cancelled.outcome, ControlPlaneActionOutcome::Succeeded);
                if continuing {
                    assert_eq!(cancelled.result.data["disposition"], "requested");
                    assert_eq!(cancelled.result.data["terminal"], false);
                    let record = store.read_record(&attempt_id).unwrap();
                    assert!(record.cook_continuation_work().unwrap().cancel_requested());
                    assert_eq!(record.state(), RunExecutionState::CandidateRecoverable);
                    return;
                }
                assert_eq!(cancelled.result.data["disposition"], "cancelled");
                assert_eq!(cancelled.result.data["terminal"], true);
                if target_attempt {
                    assert_eq!(cancelled.result.data["cook_id"], cook_id.as_str());
                    assert_eq!(cancelled.result.data["cook_stopped"], false);
                    assert!(cancelled
                        .message
                        .as_deref()
                        .unwrap()
                        .contains("does not automatically retry"));
                    assert!(store
                        .read_cook_index(&cook_id)
                        .unwrap()
                        .cancellation_fence
                        .is_none());
                    assert!(crate::agent_task_service::ensure_cook_attempt_admitted(
                        &store, &cook_id
                    )
                    .is_ok());
                    return;
                }
                // Closing the mission keeps the candidate and names its path.
                assert!(cancelled.message.as_deref().unwrap().contains("preserved"));
                assert_eq!(
                    cancelled.result.data["preserved_candidates"][0]["run_id"],
                    attempt_id.as_str()
                );
                assert_eq!(
                    cancelled.result.data["preserved_candidates"][0]["recover_command"],
                    format!("homeboy agent-task recover {attempt_id} --regate")
                );
                // Retiring the preserved candidate is one exact cancel away.
                assert_eq!(
                    cancelled.result.data["preserved_candidates"][0]["retire_command"],
                    format!("homeboy agent-task cancel {attempt_id}")
                );
                assert_eq!(
                    store.read_record(&attempt_id).unwrap().state(),
                    RunExecutionState::CandidateRecoverable
                );
                let fence = store
                    .read_cook_index(&cook_id)
                    .expect("index")
                    .cancellation_fence
                    .unwrap_or_else(|| panic!("{case}: cancel left the Cook mission unfenced"));
                assert_eq!(fence["reason"], "operator stop", "{case}");
                assert!(
                    crate::agent_task_service::ensure_cook_attempt_admitted(&store, &cook_id)
                        .is_err(),
                    "{case}: a fenced mission must refuse the next attempt"
                );
                if verifying {
                    return;
                }
                // The named retire command marks the preserved candidate
                // cancelled even after the mission fence (#20209).
                let retire = ControlPlaneActionRequest {
                    effect_id: EffectId(format!("test:retire-{case}")),
                    idempotency_key: format!("retire-{case}"),
                    ..request.clone()
                };
                let retired = service
                    .execute_action(&RunId::new(&attempt_id).expect("attempt"), &retire)
                    .expect("retire");
                assert_eq!(
                    retired.outcome,
                    ControlPlaneActionOutcome::Succeeded,
                    "{case}"
                );
                assert_eq!(
                    store.read_record(&attempt_id).unwrap().state(),
                    RunExecutionState::Cancelled
                );
            });
        }
    }

    /// #21016: a Cook cancelled after its provider succeeded but before the
    /// worker imported that result. The cancel waits for the import and then
    /// stops the worker; if the import outlasts the wait, the accepted cancel
    /// is pending rather than failed.
    #[cfg(unix)]
    #[test]
    fn cook_cancel_settles_a_provider_success_that_is_still_being_imported() {
        for import_lands in [true, false] {
            with_isolated_home(|_| {
                // Blocks on its open stdin until it is stopped.
                let mut worker = std::process::Command::new("cat")
                    .stdin(std::process::Stdio::piped())
                    .spawn()
                    .expect("spawn Cook worker");
                let worker_pid = worker.id();
                let worker_identity = homeboy_core::process::process_start_identity(worker_pid)
                    .expect("start identity");
                let store = AgentTaskLifecycleStore::from_environment().expect("store");
                let cook_id = format!("cook-cancel-import-{import_lands}");
                let attempt_id = crate::agent_task_lifecycle::cook_attempt_run_id(&cook_id, 1);
                crate::agent_task_lifecycle::submit_plan_in_store(
                    &store,
                    &AgentTaskPlan::new("cancel-import", Vec::new()),
                    Some(&attempt_id),
                )
                .expect("attempt");
                store
                    .mutate_record(&attempt_id, |record| {
                        record.set_state_for_test(RunExecutionState::Running);
                        record.metadata["cook_id"] = json!(cook_id);
                        record.metadata["provider_executions"] = json!([{ "state": "succeeded" }]);
                        record.set_run_owner_for_test(
                            crate::agent_task_lifecycle::StoredRunOwner::for_test(
                                crate::agent_task_lifecycle::RunOwnerRole::Runner,
                                worker_pid,
                                worker_identity.clone(),
                            ),
                        );
                        true
                    })
                    .expect("provider succeeded, result not imported");
                store
                    .record_cook_attempt(&cook_id, 1, &attempt_id)
                    .expect("index");
                let mut service =
                    OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
                if import_lands {
                    let (store, attempt_id) = (store.clone(), attempt_id.clone());
                    super::BETWEEN_CANCEL_POLLS.with(|slot| {
                        *slot.borrow_mut() = Some(Box::new(move || {
                            store
                                .mutate_record(&attempt_id, |record| {
                                    record.set_state_for_test(
                                        RunExecutionState::CandidateRecoverable,
                                    );
                                    true
                                })
                                .expect("import provider result");
                        }));
                    });
                } else {
                    service.cancel_wait = std::time::Duration::ZERO;
                }
                let request = ControlPlaneActionRequest {
                    schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                    effect_id: EffectId(format!("test:cancel-import-{import_lands}")),
                    action: ControlPlaneAction::Cancel,
                    idempotency_key: format!("cancel-import-{import_lands}"),
                    actor: "test".to_string(),
                    expected_updated_at: None,
                    parameters: ControlPlaneActionPayload {
                        schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                        data: json!({ "reason": "operator stop" }),
                    },
                    confirmed: true,
                };

                let cancelled = service
                    .execute_action(&RunId::new(&cook_id).expect("cook"), &request)
                    .expect("cancel");
                // Termination reaps direct children itself, so ECHILD means exited.
                let exited = match worker.try_wait() {
                    Ok(status) => status.is_some(),
                    Err(error) => error.raw_os_error() == Some(libc::ECHILD),
                };
                let _ = worker.kill();
                let _ = worker.wait();

                let result = &cancelled.result.data;
                let pending = &result["cascaded_attempts"][0]["pending"];
                let state = store.read_record(&attempt_id).expect("attempt").state();
                assert_eq!(result["cook_stopped"], true);
                assert_eq!(result["terminal"], import_lands, "{cancelled:?}");
                if import_lands {
                    assert_eq!(
                        cancelled.outcome,
                        ControlPlaneActionOutcome::AlreadySatisfied
                    );
                    assert_eq!(pending, &json!([]));
                    assert_eq!(state, RunExecutionState::CandidateRecoverable);
                    assert!(exited, "the Cook worker survived the cancellation");
                } else {
                    assert_eq!(
                        cancelled.outcome,
                        ControlPlaneActionOutcome::AcceptedPending
                    );
                    assert_eq!(result["disposition"], "requested");
                    let import = "provider success is awaiting terminal aggregate import";
                    assert!(pending[0].as_str().unwrap().contains(import), "{pending}");
                    assert!(cancelled.message.as_deref().unwrap().contains(import));
                    assert_eq!(state, RunExecutionState::Running);
                    assert!(!exited, "the worker still owns the import");
                }
            });
        }
    }

    /// #19810/#19829: cancelling a Cook whose terminal continuation worker
    /// ignores SIGTERM kills that worker (and the execution-step process its
    /// settled attempt still names) instead of leaving them running.
    #[cfg(unix)]
    #[test]
    fn cancel_terminates_a_foreign_continuation_worker_and_execution_step() {
        for target_attempt in [false, true] {
            with_isolated_home(|_| {
                let spawn_stubborn = || {
                    std::process::Command::new("sh")
                        .args(["-c", "trap '' TERM; while :; do sleep 1; done"])
                        .spawn()
                        .expect("spawn stubborn worker")
                };
                let mut worker = spawn_stubborn();
                let mut step = spawn_stubborn();
                std::thread::sleep(std::time::Duration::from_millis(100));
                let identity = |pid| {
                    homeboy_core::process::process_start_identity(pid)
                        .unwrap()
                        .expect("start identity")
                };
                let store = AgentTaskLifecycleStore::from_environment().expect("store");
                let cook_id = format!("cook-cancel-worker-{target_attempt}");
                let attempt_id = crate::agent_task_lifecycle::cook_attempt_run_id(&cook_id, 1);
                crate::agent_task_lifecycle::submit_plan_in_store(
                    &store,
                    &AgentTaskPlan::new("cancel-worker", Vec::new()),
                    Some(&attempt_id),
                )
                .expect("attempt");
                let (worker_pid, step_pid) = (worker.id(), step.id());
                let (worker_identity, step_identity) = (identity(worker_pid), identity(step_pid));
                store
                    .mutate_record(&attempt_id, |record| {
                        record.set_state_for_test(RunExecutionState::CandidateRecoverable);
                        record.metadata["cook_id"] = json!(cook_id);
                        record.set_cook_continuation_for_test(Some(
                            crate::agent_task_lifecycle::CookContinuation::claimed_by_for_test(
                                &cook_id,
                                worker_pid,
                                Some(worker_identity.clone()),
                            ),
                        ));
                        record
                            .execution_custody_mut(
                                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                            )
                            .step = Some(crate::agent_task_lifecycle::ExecutionStepProcess {
                            intent_id: "orphaned-step".into(),
                            job_id: None,
                            pid: step_pid,
                            process_start_identity: Some(step_identity.clone()),
                        });
                        true
                    })
                    .expect("claimed candidate");
                store
                    .record_cook_attempt(&cook_id, 1, &attempt_id)
                    .expect("index");
                let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
                let request = ControlPlaneActionRequest {
                    schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                    effect_id: EffectId(format!("test:cancel-worker-{target_attempt}")),
                    action: ControlPlaneAction::Cancel,
                    idempotency_key: format!("cancel-worker-{target_attempt}"),
                    actor: "test".to_string(),
                    expected_updated_at: None,
                    parameters: ControlPlaneActionPayload {
                        schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                        data: json!({ "reason": "operator stop" }),
                    },
                    confirmed: true,
                };
                let target = if target_attempt {
                    &attempt_id
                } else {
                    &cook_id
                };

                let cancelled = service
                    .execute_action(&RunId::new(target).expect("target"), &request)
                    .expect("cancel");

                assert_eq!(cancelled.outcome, ControlPlaneActionOutcome::Succeeded);
                assert_eq!(cancelled.result.data["terminal"], true, "{target_attempt}");
                assert_eq!(cancelled.result.data["disposition"], "cancelled");
                // Termination reaps direct children itself, so ECHILD means exited.
                let exited = |child: &mut std::process::Child| match child.try_wait() {
                    Ok(status) => status.is_some(),
                    Err(error) if error.raw_os_error() == Some(libc::ECHILD) => true,
                    Err(error) => panic!("reap child: {error}"),
                };
                assert!(exited(&mut worker), "continuation worker survived cancel");
                let record = store.read_record(&attempt_id).unwrap();
                assert!(!record.cook_continuation_work().unwrap().live_claim());
                if target_attempt {
                    assert_eq!(record.state(), RunExecutionState::Cancelled);
                } else {
                    assert!(
                        exited(&mut step),
                        "execution-step process survived Cook cancel"
                    );
                }
                let _ = step.kill();
                let _ = step.wait();
            });
        }
    }

    #[test]
    fn interrupted_cancel_recovers_terminal_evidence_without_repeating_effects() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            crate::agent_task_lifecycle::submit_plan_in_store(
                &store,
                &AgentTaskPlan::new("interrupted-cancel", Vec::new()),
                Some(AGENT_TASK_RUN),
            )
            .expect("queued record");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:interrupted-cancel-1".to_string()),
                action: ControlPlaneAction::Cancel,
                idempotency_key: "interrupted-cancel-1".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                    data: json!({ "reason": "stop" }),
                },
                confirmed: true,
            };
            let _operation_key = interrupt_action_after_effect(&service, &run, &request, || {
                crate::agent_task_lifecycle::cancel_run_in_store(
                    &store,
                    run.as_str(),
                    Some("stop"),
                )
                .expect("cancel effect");
            });

            let recovered = service
                .execute_action_with_delegates(
                    &run,
                    &request,
                    |_, _, _| panic!("retry delegate must not run"),
                    |_, _| panic!("resume delegate must not run"),
                )
                .expect("recover interrupted cancel");
            assert_eq!(recovered.outcome, ControlPlaneActionOutcome::Succeeded);
            assert_eq!(recovered.resource.state, ControlPlaneState::Cancelled);
            assert_eq!(
                service
                    .effect_status(&run, &request.effect_id)
                    .expect("effect status")
                    .state,
                ControlPlaneEffectExecutionState::Succeeded
            );
            assert_eq!(
                service
                    .events(&run, None)
                    .expect("action receipts")
                    .events
                    .iter()
                    .map(|event| event.kind.as_str())
                    .collect::<Vec<_>>(),
                vec!["action.accepted", "run.cancelled", "action.succeeded"]
            );
            assert_eq!(
                service.execute_action(&run, &request).expect("replay"),
                recovered
            );
        });
    }

    #[test]
    fn interrupted_retry_recovers_its_deterministic_successor_without_redispatch() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            crate::agent_task_lifecycle::submit_plan_in_store(
                &store,
                &AgentTaskPlan::new("interrupted-retry", Vec::new()),
                Some(AGENT_TASK_RUN),
            )
            .expect("source record");
            store
                .mutate_record(AGENT_TASK_RUN, |record| {
                    record.set_state_for_test(RunExecutionState::Failed);
                    true
                })
                .expect("retry-eligible record");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let retry_run_id = "interrupted-retry-successor";
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:interrupted-retry-1".to_string()),
                action: ControlPlaneAction::Retry,
                idempotency_key: "interrupted-retry-1".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_RETRY_PARAMETERS_SCHEMA.to_string(),
                    data: json!({
                        "new_run_id": retry_run_id,
                        "force": false,
                    }),
                },
                confirmed: true,
            };
            let _operation_key = interrupt_action_after_effect(&service, &run, &request, || {
                let mut successor = record(retry_run_id);
                successor.set_retry_lineage_for_test(Some(
                    crate::agent_task_lifecycle::RetryLineage {
                        retry_of: Some(AGENT_TASK_RUN.into()),
                        ..Default::default()
                    },
                ));
                store.write_record(&successor).expect("durable successor");
            });

            let recovered = service
                .execute_action_with_delegates(
                    &run,
                    &request,
                    |_, _, _| panic!("retry delegate must not run"),
                    |_, _| panic!("resume delegate must not run"),
                )
                .expect("recover interrupted retry");
            assert_eq!(
                recovered.outcome,
                ControlPlaneActionOutcome::AlreadySatisfied
            );
            assert_eq!(recovered.result.schema, CONTROL_PLANE_RETRY_RESULT_SCHEMA);
            assert_eq!(recovered.result.data["record"]["run_id"], retry_run_id);
            assert_eq!(recovered.result.data["recovered"], true);
            assert_eq!(
                service
                    .effect_status(&run, &request.effect_id)
                    .expect("effect status")
                    .state,
                ControlPlaneEffectExecutionState::Succeeded
            );
            assert_eq!(
                service.execute_action(&run, &request).expect("replay"),
                recovered
            );
        });
    }

    #[test]
    fn reconcile_stale_observation_uses_one_durable_effect_owner_and_replays() {
        with_isolated_home(|home| {
            let store = AgentTaskLifecycleStore::from_data_root(home.path().join("stale-action"));
            crate::agent_task_lifecycle::submit_plan_in_store(
                &store,
                &AgentTaskPlan::new("stale-observation", Vec::new()),
                Some(AGENT_TASK_RUN),
            )
            .expect("seed lifecycle record");
            store
                .mutate_record(AGENT_TASK_RUN, |record| {
                    record.submitted_at = "2000-01-01T00:00:00Z".to_string();
                    record.updated_at = None;
                    true
                })
                .expect("stale lifecycle owner");
            let observation = store
                .open_observation_initialized()
                .expect("observation store");
            observation
                .finish_run(
                    AGENT_TASK_RUN,
                    homeboy_core::observation::RunStatus::Stale,
                    None,
                )
                .expect("seed stale scalar projection");
            drop(observation);

            let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            let run = RunId::new(AGENT_TASK_RUN).expect("run id");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:stale-observation-reconcile".to_string()),
                action: ControlPlaneAction::Reconcile,
                idempotency_key: "stale-observation-reconcile".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload::empty(),
                confirmed: true,
            };
            let first = service
                .execute_action(&run, &request)
                .expect("complete canonical effect");
            assert_eq!(first.outcome, ControlPlaneActionOutcome::Succeeded);
            assert_eq!(
                store
                    .read_record(AGENT_TASK_RUN)
                    .expect("reconciled lifecycle")
                    .state(),
                RunExecutionState::Cancelled
            );
            assert!(store
                .read_record(AGENT_TASK_RUN)
                .expect("record")
                .metadata
                .get("cook_operation_claims")
                .is_none());
            assert_eq!(
                service
                    .execute_action(&run, &request)
                    .expect("idempotent replay"),
                first
            );
        });
    }

    #[test]
    fn action_audit_supports_the_maximum_action_idempotency_key() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            store.write_record(&record(AGENT_TASK_RUN)).expect("record");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:maximum-idempotency-key".to_string()),
                action: ControlPlaneAction::Reconcile,
                idempotency_key: "k".repeat(128),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload::empty(),
                confirmed: true,
            };

            let acknowledgement = service.execute_action(&run, &request).expect("action");
            assert_eq!(
                service.execute_action(&run, &request).expect("replay"),
                acknowledgement
            );
            let events = service.events(&run, None).expect("events");
            let action_kinds: Vec<_> = events
                .events
                .iter()
                .filter(|event| event.kind.starts_with("action."))
                .map(|event| event.kind.as_str())
                .collect();
            assert_eq!(
                action_kinds,
                ["action.accepted", "action.already_satisfied"]
            );
            let observation = service
                .lookup
                .store
                .open_observation_initialized()
                .expect("store");
            for index in 0..101 {
                let progress = ControlPlaneEventAppendRequest {
                    schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
                    idempotency_key: format!("retention-{index}"),
                    actor: "test".to_string(),
                    kind: "run.progress".to_string(),
                    source: ControlPlaneEventSource {
                        component: "test".to_string(),
                        instance: None,
                    },
                    occurred_at: None,
                    task: None,
                    attempt: None,
                    execution: None,
                    data: json!({}),
                    artifacts: Vec::new(),
                    evidence: Vec::new(),
                };
                observation
                    .append_control_plane_event(
                        &run,
                        &progress,
                        &format!("{index:064x}"),
                        &"f".repeat(64),
                    )
                    .expect("evict action payloads");
            }
            let record = service
                .lookup
                .store
                .read_record(run.as_str())
                .expect("record");
            service
                .lookup
                .store
                .write_record(&record)
                .expect("write after retention");
            assert!(service
                .events(&run, None)
                .expect("retained events")
                .events
                .iter()
                .all(|event| !event.kind.starts_with("action.")));
        });
    }

    #[test]
    fn recovery_renews_action_lease_while_verification_is_held() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().unwrap();
            let mut candidate = record(AGENT_TASK_RUN);
            candidate.set_state_for_test(RunExecutionState::Running);
            candidate.metadata = json!({});
            candidate.artifact_refs.clear();
            candidate.provider_handles.clear();
            store.write_record(&candidate).unwrap();
            let aggregate = serde_json::from_value(json!({
                "schema": "homeboy/agent-task-aggregate/v1",
                "plan_id": "plan",
                "status": "succeeded",
                "totals": { "skipped": 0, "succeeded": 0, "failed": 0 },
                "outcomes": [],
            }))
            .unwrap();
            store.write_aggregate(AGENT_TASK_RUN, &aggregate).unwrap();
            let mut service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
            let ttl = std::time::Duration::from_millis(60);
            service.action_lease = ttl;
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:long-recovery-verification".into()),
                action: ControlPlaneAction::Recover,
                idempotency_key: "long-recovery-verification".into(),
                actor: "test".into(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload::recover(),
                confirmed: true,
            };
            let result = service
                .execute_action_with_delegates(
                    &RunId::new(AGENT_TASK_RUN).unwrap(),
                    &request,
                    |_, _, _| panic!("retry must not run"),
                    |_, _| {
                        let db = store.open_observation_initialized()?;
                        let initial = db
                            .control_plane_effect_status(&request.effect_id)?
                            .unwrap()
                            .lease_expires_at
                            .unwrap();
                        let initial_time = chrono::DateTime::parse_from_rfc3339(&initial).unwrap();
                        let timeout =
                            std::time::Instant::now() + std::time::Duration::from_secs(10);
                        // Hold the verifier until renewal has crossed the initial TTL,
                        // without assuming that a sleep schedules the heartbeat thread.
                        loop {
                            let status =
                                db.control_plane_effect_status(&request.effect_id)?.unwrap();
                            let deadline = chrono::DateTime::parse_from_rfc3339(
                                status.lease_expires_at.as_deref().unwrap(),
                            )
                            .unwrap();
                            if deadline > initial_time + chrono::Duration::from_std(ttl).unwrap() {
                                break;
                            }
                            assert!(
                                std::time::Instant::now() < timeout,
                                "action lease was not renewed"
                            );
                            std::thread::yield_now();
                        }
                        db.expire_control_plane_effect_leases(&initial)?;
                        assert!(
                            !db.control_plane_effect_status(&request.effect_id)?
                                .unwrap()
                                .recovery_required
                        );
                        Ok(crate::agent_task_service::AgentTaskRunResult {
                            value: aggregate,
                            exit_code: 0,
                        })
                    },
                )
                .unwrap();
            assert_eq!(result.outcome, ControlPlaneActionOutcome::Succeeded);
            let terminal = store
                .open_observation_initialized()
                .unwrap()
                .control_plane_effect_status(&request.effect_id)
                .unwrap()
                .unwrap()
                .terminal
                .unwrap();
            assert_eq!(terminal.acknowledgement, result);
        });
    }

    #[test]
    fn resume_action_replays_the_stored_result_without_reexecuting() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let mut terminal = record(AGENT_TASK_RUN);
            terminal.set_state_for_test(RunExecutionState::Running);
            terminal.metadata = json!({});
            terminal.artifact_refs.clear();
            terminal.provider_handles.clear();
            store.write_record(&terminal).expect("record");
            let aggregate = serde_json::from_value(json!({
                "schema": "homeboy/agent-task-aggregate/v1",
                "plan_id": "plan",
                "status": "succeeded",
                "totals": { "skipped": 0, "succeeded": 0, "failed": 0 },
                "outcomes": [],
            }))
            .expect("aggregate");
            store
                .write_aggregate(AGENT_TASK_RUN, &aggregate)
                .expect("aggregate evidence");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:resume-request-1".to_string()),
                action: ControlPlaneAction::Recover,
                idempotency_key: "resume-request-1".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload::recover(),
                confirmed: true,
            };
            let executions = std::rc::Rc::new(std::cell::Cell::new(0));
            let execute = || {
                let executions = std::rc::Rc::clone(&executions);
                let aggregate = aggregate.clone();
                let expected_intent = request.clone();
                service.execute_action_with_delegates(
                    &run,
                    &request,
                    |_, _, _| panic!("retry delegate must not run"),
                    move |_, intent| {
                        assert_eq!(intent, &expected_intent);
                        executions.set(executions.get() + 1);
                        Ok(crate::agent_task_service::AgentTaskRunResult {
                            value: aggregate,
                            exit_code: 0,
                        })
                    },
                )
            };

            let first = execute().expect("resume");
            let replay = execute().expect("replay");

            assert_eq!(
                first.outcome,
                ControlPlaneActionOutcome::Succeeded,
                "{first:?}"
            );
            assert_eq!(
                first.result.schema,
                homeboy_control_plane_contract::CONTROL_PLANE_RECOVER_RESULT_SCHEMA
            );
            assert_eq!(replay, first);
            assert_eq!(executions.get(), 1);
        });
    }

    /// #15668: resume on a terminal runner-backed candidate_recoverable cook
    /// attempt cannot verify or promote anything. It names the cook
    /// continuation as the recovery instead of exiting 1 without a cause.
    #[test]
    fn resume_on_candidate_recoverable_names_the_recover_entry_point() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let mut stranded = record(AGENT_TASK_RUN);
            stranded.set_state_for_test(RunExecutionState::CandidateRecoverable);
            stranded.artifact_refs.clear();
            stranded.provider_handles.clear();
            stranded.metadata = json!({
                "cook_id": "cook-15668",
            });
            store.write_record(&stranded).expect("record");
            store
                .write_controller_plan(AGENT_TASK_RUN, &AgentTaskPlan::new("plan", Vec::new()))
                .expect("controller plan");
            let aggregate = serde_json::from_value(json!({
                "schema": "homeboy/agent-task-aggregate/v1",
                "plan_id": "plan",
                "status": "candidate_recoverable",
                "totals": { "skipped": 0, "succeeded": 0, "failed": 0 },
                "outcomes": [],
            }))
            .expect("aggregate");
            store
                .write_aggregate(AGENT_TASK_RUN, &aggregate)
                .expect("aggregate evidence");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:resume-candidate-recoverable".to_string()),
                action: ControlPlaneAction::Recover,
                idempotency_key: "resume-candidate-recoverable".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload::recover(),
                confirmed: true,
            };

            let acknowledgement = service
                .execute_action_with_delegates(
                    &run,
                    &request,
                    |_, _, _| panic!("retry delegate must not run"),
                    |_, _| panic!("resume delegate must not run"),
                )
                .expect("candidate_recoverable resume names its cause");

            assert_eq!(
                acknowledgement.outcome,
                ControlPlaneActionOutcome::Failed,
                "{acknowledgement:?}"
            );
            let message = acknowledgement.message.expect("named failure cause");
            assert!(message.contains("candidate_recoverable"), "{message}");
            assert!(message.contains("agent-task recover"), "{message}");
            assert!(message.contains("cook-15668"), "{message}");
        });
    }

    #[test]
    fn terminal_runner_resume_admits_when_advisory_eligibility_is_stale() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            store.write_record(&record(AGENT_TASK_RUN)).expect("record");
            let aggregate = serde_json::from_value(json!({
                "schema": "homeboy/agent-task-aggregate/v1",
                "plan_id": "plan",
                "status": "succeeded",
                "totals": { "skipped": 0, "succeeded": 0, "failed": 0 },
                "outcomes": [],
            }))
            .expect("aggregate");
            store
                .write_aggregate(AGENT_TASK_RUN, &aggregate)
                .expect("aggregate evidence");
            let observation = store.open_observation_initialized().expect("observation");
            let mut projection = observation
                .control_plane_resource_projection_exact("agent_task_run", AGENT_TASK_RUN)
                .expect("read projection")
                .expect("exists");
            // Record writes store no eligibility; plant a stale copy to prove
            // admission derives eligibility from the live record instead.
            let mut report: ControlPlaneActionEligibilityReport =
                crate::agent_task_lifecycle::lifecycle_action_eligibility(
                    &record(AGENT_TASK_RUN),
                    None,
                );
            for entry in &mut report.actions {
                if entry.action == ControlPlaneAction::Recover {
                    entry.availability = ControlPlaneActionAvailability::Unavailable;
                    entry.reason = "stale advisory resume ineligibility".to_string();
                }
            }
            projection.eligibility = serde_json::to_value(&report).expect("eligibility json");
            observation
                .upsert_control_plane_resource_projection(&projection)
                .expect("plant stale advisory eligibility");
            let service = OrchestrationService::new(LifecycleStoreLookup::new(store));
            let run = RunId::new(AGENT_TASK_RUN).expect("run");
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("test:terminal-runner-resume".to_string()),
                action: ControlPlaneAction::Recover,
                idempotency_key: "terminal-runner-resume".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload::recover(),
                confirmed: false,
            };

            let first = service
                .execute_action(&run, &request)
                .expect("terminal runner resume must admit");
            assert!(
                first.message.as_deref().is_none_or(|message| {
                    !message.contains("stale advisory") && !message.contains("not eligible")
                }),
                "{first:?}"
            );
            assert_eq!(
                service.execute_action(&run, &request).expect("replay"),
                first
            );
        });
    }

    #[test]
    fn run_projects_canonical_detail_and_redacts_durable_payload() {
        let resource = service()
            .run(&RunId::new(AGENT_TASK_RUN).expect("run id"))
            .expect("run");
        assert_eq!(resource.schema, CONTROL_PLANE_RUN_SCHEMA);
        assert_eq!(resource.run.as_str(), AGENT_TASK_RUN);
        assert_eq!(
            resource.mission.as_ref().map(|id| id.as_str()),
            Some(AGENT_TASK_COOK)
        );
        assert_eq!(resource.state, ControlPlaneState::Succeeded);
        assert_eq!(resource.phase.as_deref(), Some("terminal"));
        // Historical controller failures cannot block a successful verdict.
        assert!(resource.blocker.is_none());
        assert_eq!(
            resource.owner.as_ref().map(|owner| owner.kind.as_str()),
            Some("runner")
        );
        assert_eq!(
            resource
                .runtime
                .as_ref()
                .map(|runtime| runtime.build_identity.as_str()),
            Some("homeboy 0.1.0+test")
        );
        assert_eq!(
            resource
                .provider
                .as_ref()
                .map(|provider| provider.id.as_str()),
            Some("claude")
        );
        assert_eq!(
            resource.heartbeat_at.as_deref(),
            Some("2026-01-01T00:01:00Z")
        );
        assert_eq!(
            resource
                .candidate
                .as_ref()
                .map(|candidate| candidate.state.as_str()),
            Some("applied")
        );
        assert_eq!(resource.gates.len(), 1);
        assert_eq!(
            resource
                .publication
                .as_ref()
                .map(|publication| publication.state.as_str()),
            Some("published")
        );
        assert_eq!(
            resource
                .action_eligibility
                .as_ref()
                .expect("action eligibility")
                .schema,
            CONTROL_PLANE_ACTION_ELIGIBILITY_SCHEMA
        );
        assert_eq!(
            resource
                .location
                .as_ref()
                .and_then(|location| location.runner_id.as_deref()),
            Some("homeboy-lab")
        );
        assert_eq!(resource.artifacts.len(), 1);
        let value = serde_json::to_value(&resource).expect("serialize");
        assert!(value.get("metadata").is_none());
        assert!(value.get("cwd").is_none());
        assert!(value.get("plan_path").is_none());
        assert!(value.get("prompt").is_none());
    }

    /// Placement is projected only from a verified decision and an outcome
    /// correlated to it; it is never inferred from the runner id.
    #[test]
    fn placement_projects_only_verified_decisions_and_correlated_outcomes() {
        use homeboy_lab_contract::{
            EffectiveExecutionPlacement as Effective, ExecutionPlacementDecision,
            ExecutionPlacementIdentity, Placement,
        };
        let controller_local = |policy: &str, version: &str, scope: &str, task: &str, requested| {
            ExecutionPlacementDecision::controller_local(
                policy,
                version,
                ExecutionPlacementIdentity {
                    repository: scope.to_string(),
                    workspace: scope.to_string(),
                    task: task.to_string(),
                    candidate: None,
                    base: None,
                },
                requested,
            )
        };
        fn to_value<T: serde::Serialize>(value: &T) -> Value {
            serde_json::to_value(value).unwrap()
        }
        let lab = runner_placement_decision(Placement::Lab, false);
        let lab_or_local = runner_placement_decision(Placement::LabOrLocal, true);
        let lab_outcome = lab
            .outcome(Effective::Lab, Some("runner-1".to_string()))
            .unwrap();
        let mut mismatched_outcome = lab_outcome.clone();
        mismatched_outcome.decision_id = "other-decision".to_string();
        let mut forged = lab.clone();
        forged.decision_id = "forged-decision".to_string();
        let mut invalid_local = lab.clone();
        invalid_local.selected = Effective::Local;
        invalid_local.runner = None;
        let fallback = lab_or_local.outcome(Effective::Local, None).unwrap();
        let ready_admission = json!({
            "binding": {"placement": {"requested": "auto", "runner_ref": "homeboy-lab"}}
        });
        let cases: Vec<(&str, Option<Value>, Option<Value>, Option<Value>, Value)> = vec![
            (
                "controller decision",
                Some(to_value(&controller_local(
                    "route",
                    "1",
                    "repo",
                    "task",
                    Placement::Local,
                ))),
                None,
                None,
                json!({"requested": "local", "decided": "local", "reason": "operator --placement local", "ran": null}),
            ),
            (
                "ready Lab admission before materialization",
                Some(to_value(&controller_local(
                    homeboy_lab_contract::CONTROLLER_LOCAL_SUBMISSION_POLICY_ID,
                    "v1",
                    "controller-local",
                    "detached-cook",
                    Placement::Auto,
                ))),
                None,
                Some(ready_admission),
                json!({"requested": "auto", "decided": "lab:homeboy-lab", "reason": "durable Lab admission binding", "ran": null}),
            ),
            (
                "lab-or-local request",
                Some(to_value(&lab_or_local)),
                None,
                None,
                json!({"requested": "lab_or_local", "decided": "lab:runner-1", "ran": null}),
            ),
            (
                "correlated runner outcome",
                Some(to_value(&lab)),
                Some(to_value(&lab_outcome)),
                None,
                json!({"requested": "lab", "decided": "lab:runner-1", "ran": "lab:runner-1"}),
            ),
            (
                "verified controller fallback",
                Some(to_value(&lab_or_local)),
                Some(to_value(&fallback)),
                None,
                json!({"requested": "lab_or_local", "decided": "local", "reason": "routing fell back to local from Lab runner runner-1", "ran": "local"}),
            ),
            (
                "outcome with a mismatched decision id",
                Some(to_value(&lab)),
                Some(to_value(&mismatched_outcome)),
                None,
                json!({"decided": "lab:runner-1", "ran": null}),
            ),
            ("runner id alone", None, None, None, Value::Null),
            (
                "forged decision identity",
                Some(to_value(&forged)),
                None,
                None,
                Value::Null,
            ),
            (
                "invalid local decision",
                Some(to_value(&invalid_local)),
                None,
                None,
                Value::Null,
            ),
        ];
        for (case, decision, outcome, admission, expected) in cases {
            let mut record = record(AGENT_TASK_RUN);
            let mut value = to_value(&record);
            if let Some(decision) = decision {
                value["execution_placement_decision"] = decision;
            }
            if let Some(outcome) = outcome {
                value["execution_placement_outcome"] = outcome;
            }
            record = serde_json::from_value(value).expect("record with placement evidence");
            if let Some(admission) = admission {
                record.set_unmaterialized_admission_for_test(
                    crate::agent_task_lifecycle::UnmaterializedAdmissionState::Queued,
                    "",
                    admission["binding"].clone(),
                );
            }
            let projected = project_record(&record, None, None).unwrap();
            let placement = serde_json::to_value(&projected.placement).unwrap();
            let Some(expected) = expected.as_object() else {
                assert!(placement.is_null(), "{case}: {placement}");
                continue;
            };
            for (key, value) in expected {
                assert_eq!(&placement[key], value, "{case}: {key} in {placement}");
            }
            for retired in ["kind", "selected", "effective", "runner_id"] {
                assert!(placement.get(retired).is_none(), "{case}: {placement}");
            }
        }
    }

    #[test]
    fn fanout_identity_owns_the_canonical_child_run_mission() {
        let record = record(AGENT_TASK_RUN);
        let mut legacy_plan = AgentTaskPlan::new("fanout-plan", Vec::new());
        legacy_plan.metadata = json!({
            "fanout": {
                "id": "fanout-portfolio-1",
                "plane": "isolated_tasks"
            }
        });
        let legacy =
            project_record(&record, Some(&legacy_plan), None).expect("unpersisted projection");
        assert_eq!(
            legacy.mission.as_ref().map(|mission| mission.as_str()),
            Some(AGENT_TASK_COOK)
        );

        let mut durable_record = record;
        durable_record.metadata["fanout"] = legacy_plan.metadata["fanout"].clone();
        let durable = project_record(&durable_record, None, None).expect("durable projection");
        assert_eq!(
            durable.mission.as_ref().map(|mission| mission.as_str()),
            Some("fanout-portfolio-1")
        );
    }

    #[test]
    fn gate_failed_promotion_projects_a_recoverable_candidate_not_success() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
        );
        record.lifecycle.execution.state =
            homeboy_core::run_lifecycle_record::RunExecutionState::CandidateRecoverable;
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/promotion/status",
            json!("gate_failed"),
        );
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/promotion/deterministic_gates",
            json!([
                { "id": "test", "status": "failed" }
            ]),
        );
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/finalization",
            serde_json::Value::Null,
        );

        let resource = project_record(&record, None, None).expect("project gate failure");

        assert_eq!(resource.state, ControlPlaneState::CandidateRecoverable);
        assert_eq!(
            resource
                .candidate
                .as_ref()
                .map(|candidate| candidate.state.as_str()),
            Some("gate_failed")
        );
        assert_eq!(resource.gates[0].state, "failed");
        assert!(resource.publication.is_none());
        let blocker = resource.blocker.expect("delivery blocker");
        assert_eq!(blocker.code.as_deref(), Some("gate_failed"));
        assert_eq!(blocker.message, "deterministic gate `test` failed");
    }

    #[test]
    fn disconnected_lab_gate_projects_blocked_with_connect_action() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::CandidateRecoverable);
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/promotion/status",
            json!("gate_environment_unavailable"),
        );
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/promotion/deterministic_gates",
            json!([{
                "id": "test", "status": "unavailable", "command": ["true"], "exit_code": 0,
                "lab_receipt": {"diagnostic": {"code": "runner.lab_transport_failure",
                    "message": "not_connected", "details": {"next_action": "homeboy runner connect homeboy-lab"}}}
            }]),
        );
        let resource = project_record(&record, None, None).unwrap();
        assert_eq!(resource.state, ControlPlaneState::Blocked);
        let blocker = resource.blocker.unwrap();
        assert_eq!(
            blocker.code.as_deref(),
            Some("runner.lab_transport_failure")
        );
        assert!(blocker
            .reason
            .unwrap()
            .starts_with("homeboy runner connect homeboy-lab"));
    }

    #[test]
    fn gate_failure_excerpt_projects_into_gate_failed_status_blocker() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
        );
        record.lifecycle.execution.state =
            homeboy_core::run_lifecycle_record::RunExecutionState::CandidateRecoverable;
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/promotion/status",
            json!("gate_failed"),
        );
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/promotion/deterministic_gates",
            json!([{
                "id": "test",
                "status": "failed",
                "command": ["sh", "-c", "cargo test -p demo"],
                "exit_code": 101,
                "cwd": {"requested": "/work", "effective": "/work"},
                "stdout": "test parser::rejects_empty ... FAILED\ntest result: FAILED. 1 passed; 1 failed",
            }]),
        );
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/finalization",
            serde_json::Value::Null,
        );

        let resource = project_record(&record, None, None).expect("project gate failure");
        let blocker = resource.blocker.expect("delivery blocker");
        assert_eq!(blocker.code.as_deref(), Some("gate_failed"));
        let output = blocker.output.expect("gate failure output");
        assert!(output.contains("exit code: 101"), "{output}");
        assert!(output.contains("command: sh -c cargo test -p demo"));
        assert!(output.contains("cwd: /work"));
        assert!(output.contains("test parser::rejects_empty ... FAILED"));
    }

    #[test]
    fn moving_base_recovery_without_finalization_projects_a_base_conflict() {
        // #15017: the blocker is the base conflict and its recorded
        // continuation, read without mutating the record.
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(
            homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
        );
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut record.metadata,
            "/finalization",
            serde_json::Value::Null,
        );
        crate::agent_task_service::record_cook_delivery_blocker_for_test(
            &mut record.metadata,
            crate::agent_task_service::CookDeliveryBlockerCode::BaseConflict,
            "origin/main moved and src/lib.rs no longer applies cleanly",
            Some("homeboy agent-task recover cook-1"),
        );
        let before = record.clone();

        let resource = project_record(&record, None, None).expect("project moving-base blocker");

        assert_eq!(record, before);
        assert_eq!(resource.state, ControlPlaneState::CandidateRecoverable);
        assert!(resource.publication.is_none());
        let blocker = resource.blocker.expect("delivery blocker");
        assert_eq!(blocker.code.as_deref(), Some("base_conflict"));
        assert_eq!(
            blocker.message,
            "origin/main moved and src/lib.rs no longer applies cleanly"
        );
        assert_eq!(
            blocker.reason.as_deref(),
            Some("homeboy agent-task recover cook-1")
        );
    }

    #[test]
    fn injected_plan_is_used_once_for_retry_eligibility() {
        let mut failed = record(AGENT_TASK_RUN);
        failed.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
        let without_plan = project_record(&failed, None, None).expect("project");
        assert_eq!(
            eligibility(&without_plan, ControlPlaneAction::Retry),
            ControlPlaneActionAvailability::Indeterminate
        );
        let with_plan =
            project_record(&failed, Some(&AgentTaskPlan::new("plan", Vec::new())), None)
                .expect("project");
        assert_eq!(
            eligibility(&with_plan, ControlPlaneAction::Retry),
            ControlPlaneActionAvailability::Unavailable
        );
    }

    #[test]
    fn queued_unmaterialized_admission_projects_reason_retry_and_manual_rearm_presentation() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::Queued);
        record.set_unmaterialized_admission_for_test(
            crate::agent_task_lifecycle::UnmaterializedAdmissionState::Queued,
            "Lab admission predicate controller_version != job_command_binary_version failed token=secret-value",
            json!({}),
        );
        record.execution_step_for_test().scheduling =
            Some(crate::agent_task_lifecycle::ExecutionScheduling {
                epoch: 1,
                current_intent_id: Some("step".into()),
                recovery_failures: 3,
                next_attempt_at: Some("2099-01-01T00:00:00Z".into()),
                ..Default::default()
            });

        let resource = project_record(&record, None, None).expect("project admission");
        let blocker = resource.blocker.expect("admission blocker");
        assert_eq!(blocker.code.as_deref(), Some("queued"));
        assert_eq!(blocker.state.as_deref(), Some("queued"));
        assert_eq!(
            blocker.reason.as_deref(),
            Some("Lab admission predicate controller_version != job_command_binary_version failed token=[REDACTED]")
        );
        assert_eq!(
            blocker.message,
            "Lab admission predicate controller_version != job_command_binary_version failed token=[REDACTED]"
        );
        let retry = blocker.retry.expect("bounded retry");
        assert_eq!(retry.policy, "bounded_exponential");
        assert_eq!(retry.attempts, 3);
        assert_eq!(retry.max_attempts, 20);
        assert_eq!(
            retry.next_attempt_at.as_deref(),
            Some("2099-01-01T00:00:00Z")
        );
        assert_eq!(
            retry.disposition,
            ControlPlaneAdmissionRetryDisposition::AutomaticReconciliationScheduled
        );
        let resume = resource
            .action_eligibility
            .expect("action eligibility")
            .actions
            .into_iter()
            .find(|action| action.action == ControlPlaneAction::Recover)
            .expect("resume action");
        assert_eq!(
            resume.availability,
            ControlPlaneActionAvailability::Available
        );
        // A live admission is rearmed by continuing the run, not a Cook step.
        assert_eq!(resume.reason, "resume");
    }

    #[test]
    fn live_execution_step_only_projects_submission_blocker_while_queued() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::Queued);
        let metadata = record.metadata.as_object_mut().unwrap();
        metadata.remove("cook_controller_failure");
        crate::agent_task_lifecycle::record_execution_step_fixture(&mut record, "cook");
        record.set_unmaterialized_admission_for_test(
            crate::agent_task_lifecycle::UnmaterializedAdmissionState::BlockedRunnerUnavailable,
            "daemon_freshness_unavailable",
            json!({}),
        );

        let queued = project_record(&record, None, None).expect("project queued step");
        assert_eq!(queued.phase.as_deref(), Some("admission"));
        let blocker = queued.blocker.expect("admission blocker");
        assert_eq!(blocker.code.as_deref(), Some("blocked_runner_unavailable"));
        assert_eq!(
            blocker.reason.as_deref(),
            Some("daemon_freshness_unavailable")
        );

        record.set_state_for_test(RunExecutionState::Running);
        assert!(record.has_live_execution_step_owner());
        let running = project_record(&record, None, None).expect("project running step");
        assert_eq!(running.phase.as_deref(), Some("promotion_gates"));
        assert!(running.blocker.is_none(), "{:?}", running.blocker);
    }

    #[test]
    fn exhausted_unmaterialized_admission_projects_its_bounded_terminal_disposition() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::Failed);
        record.set_unmaterialized_admission_for_test(
            crate::agent_task_lifecycle::UnmaterializedAdmissionState::Queued,
            "bounded Lab admission retry budget exhausted",
            json!({}),
        );
        record.execution_step_for_test().scheduling =
            Some(crate::agent_task_lifecycle::ExecutionScheduling {
                epoch: 1,
                current_intent_id: Some("step".into()),
                recovery_failures: 20,
                ..Default::default()
            });

        let resource = project_record(&record, None, None).expect("project exhausted admission");
        let blocker = resource.blocker.expect("admission blocker");
        assert_eq!(blocker.code.as_deref(), Some("queued"));
        assert_eq!(
            blocker.reason.as_deref(),
            Some("bounded Lab admission retry budget exhausted")
        );
        assert_eq!(
            blocker.retry.expect("bounded retry").disposition,
            ControlPlaneAdmissionRetryDisposition::Exhausted
        );
    }

    /// A handed-off or stale observation run is settled; the control-plane run
    /// resource used to project both as `Unknown`, an open state, so they never
    /// left the open set.
    #[test]
    fn settled_observation_statuses_are_terminal_control_plane_states() {
        for status in ["handed_off", "stale", "pass", "fail", "error", "skipped"] {
            assert!(
                super::generic_observation_state(status).is_terminal(),
                "{status} is terminal for the observation run"
            );
        }
        assert!(!super::generic_observation_state("running").is_terminal());
        assert_eq!(
            super::generic_observation_state("not-a-status"),
            homeboy_control_plane_contract::ControlPlaneState::Unknown
        );
    }

    #[test]
    fn unknown_run_and_mission_alias_are_typed_not_found() {
        for id in ["no-such-run", AGENT_TASK_COOK] {
            let error = service()
                .run(&RunId::new(id).expect("run id"))
                .expect_err("missing");
            assert_eq!(error.class, ControlPlaneErrorClass::NotFound, "{id}");
            assert!(!error.retryable);
        }
    }

    /// `agent-task status` and `GET /v1/control-plane/runs/:id` answer one id
    /// with one resource. The CLI path used to skip the generic observation
    /// branch, so a mission-bound non-agent-task run was "not found" from the
    /// CLI while the daemon served it.
    #[test]
    fn cli_and_daemon_run_reads_resolve_a_mission_bound_observation_run_identically() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            let run = store
                .open_observation_initialized()
                .expect("observation store")
                .start_run_in_mission(
                    homeboy_core::observation::NewRunRecordBuilder::new("bench").build(),
                    "mission-cli-daemon-parity",
                )
                .expect("mission-bound bench run");

            let cli = super::run_from_current_environment(&run.id)
                .expect("the CLI resolves what the daemon serves");
            let daemon = RegisteredProvider
                .run(&RunId::new(&run.id).expect("run id"))
                .expect("daemon read");

            assert_eq!(
                serde_json::to_value(&cli).expect("cli json"),
                serde_json::to_value(&daemon).expect("daemon json")
            );
        });
    }

    #[test]
    fn missing_run_boundaries_preserve_context_without_rows_or_effects() {
        with_isolated_home(|_| {
            let store = AgentTaskLifecycleStore::from_environment().expect("store");
            store
                .write_record(&record(AGENT_TASK_RUN))
                .expect("sentinel record");
            let rows_before = store.read_record_page(None, 10).expect("rows before");
            let observations = homeboy_core::observation::ObservationStore::open_initialized()
                .expect("observation store");
            let missing = "missing-error-boundary-run";
            let request = ControlPlaneActionRequest {
                schema: CONTROL_PLANE_ACTION_REQUEST_SCHEMA.to_string(),
                effect_id: EffectId("missing-boundary-effect".to_string()),
                action: ControlPlaneAction::Cancel,
                idempotency_key: "missing-boundary-cancel".to_string(),
                actor: "test".to_string(),
                expected_updated_at: None,
                parameters: ControlPlaneActionPayload {
                    schema: CONTROL_PLANE_CANCEL_PARAMETERS_SCHEMA.to_string(),
                    data: json!({}),
                },
                confirmed: true,
            };
            assert!(observations
                .control_plane_effect_status(&request.effect_id)
                .unwrap()
                .is_none());
            let errors = [
                (
                    super::run_from_current_environment(missing).unwrap_err(),
                    "run_id",
                    Some(missing),
                ),
                (
                    super::review_from_current_environment(
                        missing,
                        &ControlPlaneRunReviewRequest::default(),
                    )
                    .unwrap_err(),
                    "run_id",
                    Some(missing),
                ),
                (
                    super::execute_action_from_current_environment(missing, &request).unwrap_err(),
                    "action",
                    None,
                ),
            ];
            for (error, field, id) in errors {
                assert_eq!(
                    error.code,
                    homeboy_core::ErrorCode::ValidationInvalidArgument
                );
                assert_eq!(error.details["field"], field);
                assert_eq!(error.details["id"].as_str(), id);
                assert!(error.message.contains(missing), "{}", error.message);
            }
            assert_eq!(store.read_record_page(None, 10).unwrap(), rows_before);
            assert!(observations
                .control_plane_effect_status(&request.effect_id)
                .unwrap()
                .is_none());
        });
    }

    /// The typed Cook delivery read model owns moving-base blockers. Once the
    /// candidate is published, a moving-base recovery left over from an
    /// earlier attempt is history, so the run reports no blocker.
    #[test]
    fn published_candidate_ignores_a_stale_moving_base_recovery() {
        let mut published = record(AGENT_TASK_RUN);
        published.set_state_for_test(RunExecutionState::Succeeded);
        published
            .metadata
            .as_object_mut()
            .expect("metadata")
            .remove("cook_controller_failure");
        crate::agent_task_service::record_cook_delivery_blocker_for_test(
            &mut published.metadata,
            crate::agent_task_service::CookDeliveryBlockerCode::BaseConflict,
            "HEAD is behind or diverged from resolved base `main`",
            Some(&format!("homeboy agent-task recover {AGENT_TASK_RUN}")),
        );
        crate::agent_task_service::set_cook_delivery_artifact_for_test(
            &mut published.metadata,
            "/finalization",
            json!({
                "status": "review_ready",
                "base": "main",
                "head": "cook/fix",
                "pr_number": 42,
                "pr_url": "https://github.com/Extra-Chill/homeboy/pull/42",
            }),
        );

        let resource = project_record(&published, None, None).expect("project published run");
        assert!(resource.publication.is_some());
        assert_eq!(resource.blocker, None);
    }

    #[test]
    fn project_record_names_a_runner_resource_guard_stop() {
        let mut failed = record(AGENT_TASK_RUN);
        failed.set_state_for_test(RunExecutionState::Failed);
        failed
            .metadata
            .as_object_mut()
            .expect("metadata")
            .remove("cook_controller_failure");
        let rss_bytes: u64 = 13_173_456_896;
        let rss_limit_bytes: u64 = 17_179_869_184;
        failed.metadata["runner_failure_diagnostics"] = json!({
            "exit_code": 1,
            "metrics": {
                "guard_violation": {
                    "reason": "process_count_limit_exceeded",
                    "message": "runner job resource guard stopped process tree after rss_bytes=13173456896, process_count=141; limits rss_bytes=17179869184, process_count=128",
                    "rss_bytes": rss_bytes,
                    "rss_limit_bytes": rss_limit_bytes,
                    "process_count": 141,
                    "process_count_limit": 128,
                    "process_count_limit_source": "default",
                    "top_processes": [{"name": "rustc", "count": 32}]
                }
            }
        });

        let resource = project_record(&failed, None, None).expect("project guard stop");
        let blocker = resource.blocker.expect("typed blocker");
        assert_eq!(
            blocker.code.as_deref(),
            Some("resource_guard.process_count_limit_exceeded")
        );
        assert!(blocker.message.contains("141"), "{}", blocker.message);
        assert!(blocker.message.contains("128"), "{}", blocker.message);
        assert!(
            blocker.message.ends_with("(top: rustc×32)"),
            "{}",
            blocker.message
        );
        let reason = blocker.reason.expect("guard remedy");
        assert!(
            reason.starts_with("process limit 128 is the runner default (16/core); run `homeboy runner set <runner> --json"),
            "{reason}"
        );
        let resume = resource
            .action_eligibility
            .expect("eligibility")
            .actions
            .into_iter()
            .find(|action| action.action == ControlPlaneAction::Recover)
            .expect("resume action");
        assert_eq!(
            resume.availability,
            ControlPlaneActionAvailability::Unavailable
        );
    }

    /// The case we hit: status reported `candidate_recoverable` with
    /// `next_action: recover` while `action_eligibility.actions` was empty.
    /// The recovery step and the report now project one `CookRunState`, so a
    /// step other than `none` never coexists with an empty report.
    #[test]
    fn candidate_recoverable_status_never_names_recover_with_empty_actions() {
        for label in ["plain", "fenced", "continuing"] {
            let mut record = record(AGENT_TASK_RUN);
            record.set_state_for_test(RunExecutionState::CandidateRecoverable);
            record.metadata["cook_id"] = json!("candidate-cook");
            if label == "continuing" {
                record.set_cook_continuation_for_test(Some(
                    crate::agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test(
                        "candidate-cook",
                    ),
                ));
            }
            let fence = (label == "fenced").then(|| json!({"reason": "cancelled"}));
            let state = crate::agent_task_lifecycle::CookRunState::of(&record)
                .with_cook_index_fence(fence.is_some());
            let legal = crate::agent_task_lifecycle::legal_actions(&state);
            let projected = project_record(&record, None, fence.as_ref()).expect("projection");
            let actions = projected.action_eligibility.expect("report").actions;
            let recovery = projected.recovery.expect("Cook recovery projection");
            if fence.is_some() {
                // A cancelled mission keeps the candidate it already produced
                // reachable through recover, and admits no retry.
                assert_eq!(projected.state, ControlPlaneState::CandidateRecoverable);
                assert!(state.allows(ControlPlaneAction::Recover));
                assert!(actions.iter().any(|a| a.action == ControlPlaneAction::Retry
                    && a.availability == ControlPlaneActionAvailability::Unavailable));
            }
            assert_eq!(
                actions
                    .iter()
                    .filter(|a| a.action != ControlPlaneAction::Recover)
                    .count()
                    == 0,
                legal.is_empty(),
                "{label}"
            );
            if actions.is_empty() || !state.allows(ControlPlaneAction::Recover) {
                assert_eq!(recovery.step, "none", "{label}: {recovery:?}");
                assert!(
                    !recovery.command.contains("agent-task recover "),
                    "{label}: {recovery:?}"
                );
            }
            if recovery.step != "none" {
                assert!(!actions.is_empty(), "{label}: {recovery:?}");
            }
        }
    }

    #[test]
    fn execution_step_owner_does_not_override_the_cook_classifier() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_state_for_test(RunExecutionState::CandidateRecoverable);
        crate::agent_task_lifecycle::record_execution_step_fixture(&mut record, "cook");

        let resource = project_record(&record, None, None).expect("project active supervisor");
        // The execution-step owner does not replace the stored Cook outcome (#19398).
        assert_eq!(resource.state, run_state(&record));
        assert_eq!(resource.state, ControlPlaneState::CandidateRecoverable);
        assert_eq!(resource.phase.as_deref(), Some("promotion_gates"));
        assert_eq!(resource.finished_at, record.updated_at);
    }

    #[test]
    fn admission_pending_execution_step_projects_admission_not_promotion_gates() {
        let mut queued = record(AGENT_TASK_RUN);
        queued.set_state_for_test(RunExecutionState::Queued);
        crate::agent_task_lifecycle::record_execution_step_fixture(&mut queued, "cook");
        let resource = project_record(&queued, None, None).expect("project queued step");
        assert_ne!(resource.state, ControlPlaneState::Succeeded);
        assert_eq!(resource.phase.as_deref(), Some("admission"));

        let mut parked = record(AGENT_TASK_RUN);
        parked.set_state_for_test(RunExecutionState::Running);
        crate::agent_task_lifecycle::record_execution_step_fixture(&mut parked, "cook");
        parked
            .execution_step_for_test()
            .scheduling
            .as_mut()
            .expect("fixture scheduling")
            .admission_wait = Some(
            homeboy_core::pending_admission::PendingAdmission::held(Some("pressure"))
                .record(json!({})),
        );
        let resource = project_record(&parked, None, None).expect("project parked step");
        assert_ne!(resource.state, ControlPlaneState::Succeeded);
        assert_eq!(resource.phase.as_deref(), Some("admission"));
    }

    #[test]
    fn completed_run_with_a_reused_owner_pid_stays_terminal() {
        let mut record = record(AGENT_TASK_RUN);
        record.set_runner_pid_for_test(std::process::id());

        let resource = project_record(&record, None, None).expect("project completed run");
        assert_eq!(resource.state, ControlPlaneState::Succeeded);
        assert_eq!(resource.finished_at, record.updated_at);
    }

    #[test]
    fn dead_candidate_adoption_owner_is_projected_interrupted_without_writing() {
        let mut record = record(AGENT_TASK_RUN);
        record.candidate_adoption = Some(
            serde_json::from_value(json!({
                "candidate_sha": "candidate-sha",
                "ai_model": "openai/gpt-5.6-terra",
                "state": "verification_running",
                "phase": "verification",
                "active_gate": "cargo test",
                "started_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z",
                "heartbeat_at": "2026-01-01T00:00:00Z"
            }))
            .expect("candidate adoption"),
        );
        record.set_run_owner_for_test(crate::agent_task_lifecycle::StoredRunOwner::for_test(
            crate::agent_task_lifecycle::RunOwnerRole::CandidateAdoption,
            u32::MAX,
            None,
        ));

        let resource = project_record(&record, None, None).expect("project stale adoption");
        assert_eq!(resource.candidate.expect("candidate").state, "interrupted");
        assert_eq!(
            record.candidate_adoption.expect("durable adoption").state,
            "verification_running"
        );
        let actions = resource
            .action_eligibility
            .expect("action eligibility")
            .actions;
        let reconcile = actions
            .iter()
            .find(|action| action.action == ControlPlaneAction::Reconcile)
            .expect("reconcile action");
        assert_eq!(
            reconcile.availability,
            ControlPlaneActionAvailability::Available
        );
        let resume = actions
            .iter()
            .find(|action| action.action == ControlPlaneAction::Recover)
            .expect("resume action");
        assert_eq!(
            resume.availability,
            ControlPlaneActionAvailability::Available
        );
    }

    #[test]
    fn release_deploy_mission_projects_distinct_runs_artifact_and_target_graph() {
        with_isolated_home(|_| {
            let store = homeboy_core::observation::ObservationStore::open_initialized()
                .expect("observation store");
            let mission = "release-mission-13697";
            let digest = "a".repeat(64);
            let artifact = json!({
                "id": format!("sha256-{digest}"),
                "kind": "release-package",
                "uri": format!("sha256:{digest}"),
            });
            for (run_id, kind, tasks) in [
                ("release-run-13697", "release", json!([])),
                (
                    "deploy-run-13697",
                    "deploy",
                    json!([
                        { "id": "target-a", "state": "succeeded" },
                        { "id": "target-b", "state": "failed" },
                    ]),
                ),
            ] {
                let metadata = json!({
                    "control_plane": {
                        "kind": kind,
                        "phase": "completed",
                        "tasks": tasks,
                        "artifacts": [artifact.clone()],
                    }
                });
                store
                    .start_run_with_id_in_mission(
                        homeboy_core::observation::NewRunRecordBuilder::new(kind)
                            .metadata(metadata.clone())
                            .build(),
                        run_id.to_string(),
                        mission,
                    )
                    .expect("start canonical run");
                store
                    .finish_run(
                        run_id,
                        if kind == "release" {
                            homeboy_core::observation::RunStatus::Pass
                        } else {
                            homeboy_core::observation::RunStatus::Fail
                        },
                        Some(metadata),
                    )
                    .expect("finish canonical run");
            }

            let provider = RegisteredProvider;
            let page = provider
                .runs(&ControlPlaneRunListRequest {
                    mission: Some(MissionId::new(mission).expect("mission")),
                    limit: 10,
                    ..Default::default()
                })
                .expect("mission runs");
            assert_eq!(page.runs.len(), 2);
            assert_ne!(page.runs[0].run, page.runs[1].run);
            assert!(page.runs.iter().all(|run| {
                run.artifacts
                    .iter()
                    .any(|artifact| artifact.uri == format!("sha256:{digest}"))
            }));

            let deploy = RunId::new("deploy-run-13697").expect("deploy run");
            let tasks = provider
                .tasks(&deploy, &ControlPlaneTaskListRequest::default())
                .expect("deploy target tasks");
            assert_eq!(tasks.tasks.len(), 2);
            assert_eq!(tasks.tasks[0].task.as_str(), "target-a");
            assert_eq!(tasks.tasks[0].state, ControlPlaneState::Succeeded);
            assert_eq!(tasks.tasks[1].state, ControlPlaneState::Failed);
            let attempt = provider
                .attempt(&deploy, &tasks.tasks[0].task, 1)
                .expect("target attempt");
            let execution = provider
                .execution(
                    &deploy,
                    &tasks.tasks[0].task,
                    1,
                    attempt.execution.as_ref().expect("execution id"),
                )
                .expect("target execution");
            assert_eq!(execution.state, ControlPlaneState::Succeeded);
        });
    }
}
