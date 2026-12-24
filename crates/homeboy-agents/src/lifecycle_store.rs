use homeboy_lifecycle_contract::RunExecutionState;
use std::fs;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::Duration;

#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;

use serde_json::{json, Value};

use super::terminal_transition::{TerminalRecordCommit, TRANSITION_RETRY_ATTEMPTS};
use super::{
    sanitize_run_id, AgentTaskAdvance, AgentTaskCookIndex, AgentTaskCookIndexAttempt,
    AgentTaskCookLatestSubstantiveCandidate, AgentTaskRunRecord, AgentTaskTransition,
    AgentTaskTransitionConflict, AgentTaskTransitionError, ExecutionStepProcess,
};
use crate::agent_task_scheduler::{AgentTaskAggregate, AgentTaskPlan};
use homeboy_core::engine::local_files::write_json_file_owner_only as write_private_json;
use homeboy_core::observation::{
    AgentTaskOrchestrationCandidates, ControlPlaneResourceProjection, ObservationStore,
    RunCursor as ObservationRunCursor, RunListFilter, RunMetadataRevision, RunRecord, RunStatus,
};
use homeboy_core::{build_identity, paths, Error, ErrorCode, Result};

thread_local! {
    static LIFECYCLE_LOCK_PATHS: std::cell::RefCell<Vec<PathBuf>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

struct LifecycleLockGuard {
    // Closing the file releases the kernel lock, including on unwind.
    _file: fs::File,
}

impl Drop for LifecycleLockGuard {
    fn drop(&mut self) {
        LIFECYCLE_LOCK_PATHS.with(|paths| {
            paths.borrow_mut().pop();
        });
    }
}

/// Write access to a run record's sealed fields: its Lab handoff, execution
/// custody, detached handoff, cancellation, run owners, Cook continuation,
/// placement decision with its evidence, admission wait, Lab preacceptance
/// and runner phase (#19768). Only this store mints one, and
/// only for the closures of typed transitions
/// ([`AgentTaskLifecycleStore::transition_when`],
/// [`AgentTaskLifecycleStore::advance_record`],
/// [`AgentTaskLifecycleStore::advance_cook_continuation`],
/// [`AgentTaskLifecycleStore::advance_runner_phase`]) and the records
/// prepared for one ([`AgentTaskLifecycleStore::prepare_transition`]), so a
/// `mutate_record` caller cannot change those fields.
pub(crate) struct SealedWrite(());

#[cfg(any(test, feature = "test-support"))]
impl SealedWrite {
    /// Seeds fixtures directly; production code gets one only from a typed
    /// transition.
    pub(crate) fn for_test() -> Self {
        Self(())
    }
}

/// Durable agent-task lifecycle storage bound to immutable filesystem roots.
///
/// Record writes keep workspace owner renewal, terminal workspace authority,
/// and observation projection bound to the same roots.
#[derive(Clone, Debug)]
pub struct AgentTaskLifecycleStore {
    roots: paths::PathRoots,
}

/// Whether an annotation writes or also renews its live workspace lease.
#[derive(Clone, Copy)]
pub enum RecordMutation {
    Skip,
    Write,
    RenewWorkspace,
}

impl From<bool> for RecordMutation {
    fn from(write: bool) -> Self {
        if write {
            Self::Write
        } else {
            Self::Skip
        }
    }
}

impl AgentTaskLifecycleStore {
    pub fn new(roots: paths::PathRoots) -> Self {
        Self { roots }
    }

    /// The roots this store was built from.
    ///
    /// Exposed so operations that reach sibling stores below the same
    /// installation can derive their roots from this one rather than resolving
    /// the environment again (#7505).
    pub fn roots(&self) -> &paths::PathRoots {
        &self.roots
    }

    /// Construct an explicitly self-contained store from a data root.
    ///
    /// The companion roots live below the supplied root so this constructor
    /// never consults ambient configuration.
    pub fn from_data_root(data_root: PathBuf) -> Self {
        Self::new(paths::PathRoots::new(
            data_root.join("config"),
            data_root.clone(),
            data_root.join("artifacts"),
        ))
    }

    pub fn from_environment() -> Result<Self> {
        Ok(Self::new(paths::PathRoots::from_environment()?))
    }

    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.roots
            .data()
            .join("agent-task-runs")
            .join(sanitize_run_id(run_id))
    }

    pub fn controller_plan_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("plan.json")
    }

    /// Lock serializing a run's Lab handoff acceptance against expiry. Every
    /// runner dispatch path takes it, so its presence marks a run that may have
    /// crossed the runner boundary.
    pub fn lab_handoff_lock_path(&self, run_id: &str) -> PathBuf {
        self.run_dir(run_id).join("lab-handoff.lock")
    }

    /// The Cook's blob directory (recipe, input, notification markers).
    ///
    /// The Cook index itself is not a file: it lives only in the canonical
    /// `control_plane_resources` projection owned by the Cook alias.
    pub fn cook_dir(&self, cook_id: &str) -> PathBuf {
        self.roots
            .data()
            .join("agent-task-cooks")
            .join(sanitize_run_id(cook_id))
    }

    /// The observation database below these roots.
    ///
    /// Delegates to `paths` so this can never name a different file than the
    /// path `ObservationStore::*_in_roots` opens for the same roots.
    pub fn observation_db_path(&self) -> PathBuf {
        paths::observation_db_in_root(self.roots.data())
    }

    /// One read-only handle on this store's daemon job ledger, for a pass
    /// that checks several job owners. `None` when the ledger cannot be read.
    pub(crate) fn job_ledger(&self) -> Option<homeboy_core::api_jobs::JobLedgerReader> {
        homeboy_core::api_jobs::JobLedgerReader::open(&self.observation_db_path()).ok()
    }

    pub(crate) fn data_root(&self) -> PathBuf {
        self.roots.data().to_path_buf()
    }

    pub(crate) fn artifact_root(&self) -> PathBuf {
        self.roots.artifacts().to_path_buf()
    }

    pub(crate) fn controller_scratch_root(&self) -> PathBuf {
        self.data_root().join("controller-scratch")
    }

    pub(crate) fn matches_current_environment(&self) -> Result<bool> {
        Ok(self.roots == paths::PathRoots::from_environment()?)
    }

    pub(crate) fn workspace_claim_store(
        &self,
    ) -> homeboy_core::workspace_claim::WorkspaceClaimStore {
        homeboy_core::workspace_claim::WorkspaceClaimStore::in_data_root(&self.data_root())
    }

    /// Terminal workspace authority bound to this store's own roots.
    ///
    /// Authority receipts and their release markers are a permission gate over
    /// a retained runner workspace, so they must be read and written in the
    /// same installation the record lives in (#7505).
    pub(crate) fn workspace_terminal_authority_store(
        &self,
    ) -> super::workspace_authority::WorkspaceTerminalAuthorityStore {
        super::workspace_authority::WorkspaceTerminalAuthorityStore::from_roots(&self.roots)
    }

    /// Submit an exact run identity using this store's durable lifecycle roots.
    /// The admission callback supplies runtime evidence without coupling tests to
    /// the ambient controller runtime.
    pub fn submit_plan_with_runtime_admission(
        &self,
        plan: &AgentTaskPlan,
        run_id: &str,
        admit_runtime: impl FnOnce(&str) -> Result<Value>,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::submit_plan_with_runtime_admission_in_store(
            self,
            plan,
            Some(run_id),
            None,
            None,
            admit_runtime,
        )
    }

    pub(crate) fn submit_plan_with_current_runtime(
        &self,
        plan: &AgentTaskPlan,
        run_id: &str,
    ) -> Result<AgentTaskRunRecord> {
        self.submit_plan_for_control_plane(plan, run_id, None)
    }

    /// Submit a plan with the control-plane request that binds the run.
    pub(crate) fn submit_plan_for_control_plane(
        &self,
        plan: &AgentTaskPlan,
        run_id: &str,
        control_plane: Option<super::ControlPlaneSubmission>,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::submit_plan_with_runtime_admission_in_store(
            self,
            plan,
            Some(run_id),
            super::lifecycle_ops::execution_runner_id(),
            control_plane,
            |_| Ok(homeboy_core::controller_runtime::current()),
        )
    }

    pub fn open_observation_initialized(&self) -> Result<ObservationStore> {
        count_observation_open();
        ObservationStore::open_initialized_for_lifecycle_in_roots(&self.roots)
    }

    /// Read the observation store through this store's own roots.
    ///
    /// This previously injected only the database path and left artifact
    /// resolution ambient, so a reader opened from injected roots reported
    /// artifacts against a different root than the database it read them from
    /// (#7505).
    /// On an older v32 store the first lifecycle open repairs legacy run
    /// payloads before returning the read-only handle.
    pub fn open_observation_readonly(&self) -> Result<ObservationStore> {
        count_observation_open();
        ObservationStore::open_lifecycle_reader_in_roots(&self.roots)
    }

    pub(crate) fn open_observation_without_repair(&self) -> Result<ObservationStore> {
        count_observation_open();
        ObservationStore::open_readonly_in_roots(&self.roots)
    }

    /// Open this store's observation database with the same startup artifact
    /// maintenance the ambient `ObservationStore::open_initialized()` performs.
    ///
    /// This is deliberately not [`Self::open_observation_initialized`]. The two
    /// are not interchangeable: the lifecycle opener defers report-only artifact
    /// maintenance so a lifecycle transition can proceed while another process
    /// owns SQLite's writer lock, while this one first reconciles unfinished
    /// artifact publications. Rooting a caller
    /// that used the ambient `open_initialized()` therefore has to come here, or
    /// the reroot would silently change what that caller sees — the hazard
    /// #12618 recorded against `substantive_candidate_in_aggregate` (#7505).
    ///
    /// Like every opener on this store, BOTH roots come from `self`: the
    /// database below `data` and the artifact tree it indexes below `artifacts`,
    /// which `PathRoots` carries separately.
    ///
    /// Public because rooting is a cross-crate migration: `homeboy-lab-runner`
    /// promotes runner-exec artifacts and has the same constraint, so it needs
    /// the same opener. Reach for this only when replacing an ambient
    /// `ObservationStore::open_initialized()`; a caller that never ran startup
    /// artifact maintenance wants [`Self::open_observation_initialized`].
    pub fn open_observation_maintained(&self) -> Result<ObservationStore> {
        count_observation_open();
        ObservationStore::open_initialized_in_roots(&self.roots)
    }

    /// The writer holding this store's lifecycle lock now, if any. Never
    /// waits, so a bounded reader can mark its projection stale and name the
    /// holder instead of blocking behind it (#20091).
    pub fn store_lock_holder(&self) -> Option<homeboy_core::config::BoundedLockHolder> {
        homeboy_core::config::bounded_lock_holder(
            &self.data_root().join("agent-task-runs/lifecycle.lock"),
        )
    }

    fn lock_is_held(&self) -> bool {
        let lock_path = self.data_root().join("agent-task-runs/lifecycle.lock");
        LIFECYCLE_LOCK_PATHS.with(|paths| paths.borrow().contains(&lock_path))
    }

    /// Serialize lifecycle and Cook mutations, including nested store operations.
    ///
    /// Lock ordering: config → lifecycle store → subordinate stores/SQLite.
    /// Resolve config before entering this section; never acquire config locks
    /// (including config read locks) while holding the lifecycle lock. Nested
    /// annotations, advances and transitions leave terminal projection to the
    /// outer transaction after it unlocks.
    pub fn with_store_lock<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        let lock_path = self.roots.data().join("agent-task-runs/lifecycle.lock");
        LIFECYCLE_LOCK_PATHS.with(|paths| {
            if paths.borrow().contains(&lock_path) {
                return operation();
            }
            fs::create_dir_all(lock_path.parent().expect("lifecycle lock parent"))
                .map_err(|error| Error::internal_io(error.to_string(), None))?;
            let file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .map_err(|error| Error::internal_io(error.to_string(), None))?;
            homeboy_core::config::lock_exclusive_bounded(&file, &lock_path, "lifecycle mutation")?;
            paths.borrow_mut().push(lock_path);
            let _guard = LifecycleLockGuard { _file: file };
            operation()
        })
    }

    pub fn write_controller_plan(&self, run_id: &str, plan: &AgentTaskPlan) -> Result<PathBuf> {
        write_plan_in_store(self, run_id, plan)
    }

    /// Bind a preflighted controller plan only while this consumer atomically
    /// claims the exact queued record. A losing consumer must not overwrite the
    /// winner's route or its now-running record.
    pub(crate) fn bind_controller_plan_and_claim_queued_run(
        &self,
        run_id: &str,
        plan: &AgentTaskPlan,
    ) -> Result<Option<AgentTaskRunRecord>> {
        self.bind_controller_plan_and_claim_queued_run_when(run_id, plan, |record| {
            record.execution_scheduling().is_none()
        })
    }

    pub(crate) fn bind_controller_plan_and_claim_queued_run_when(
        &self,
        run_id: &str,
        plan: &AgentTaskPlan,
        authorize: impl FnOnce(&AgentTaskRunRecord) -> bool,
    ) -> Result<Option<AgentTaskRunRecord>> {
        self.with_store_lock(|| {
            let mut record = self.read_record(run_id)?;
            if record.state() != super::RunExecutionState::Queued || !authorize(&record) {
                return Ok(None);
            }
            validate_execution_budget(plan)?;
            validate_managed_services(plan)?;
            write_private_json(&self.controller_plan_path(run_id), plan)?;

            record.updated_at = Some(super::now_timestamp());
            super::start_run(&mut record);
            self.advance_record(&mut record, AgentTaskAdvance::Start, |record, write| {
                record.record_runner_metadata(write, false);
                if let Some(intent_id) = record.current_execution_intent_id() {
                    let step = execution_step_process(intent_id)?;
                    record.execution_custody_mut(write).step = Some(step);
                }
                Ok(())
            })
            .map(|()| Some(record))
        })
    }

    pub(crate) fn claim_execution_admission(
        &self,
        intent: &crate::agent_task_service::ExecutionStepIntent,
    ) -> Result<bool> {
        self.with_store_lock(|| {
            let mut record = self.read_record(&intent.subject_id)?;
            if !intent.authorizes(&record) {
                return Ok(false);
            }
            super::set_run_state(&mut record, super::RunExecutionState::Running);
            self.advance_record(&mut record, AgentTaskAdvance::Start, |record, write| {
                record.record_runner_metadata(write, false);
                record.execution_custody_mut(write).step =
                    Some(execution_step_process(&intent.intent_id)?);
                Ok(())
            })?;
            Ok(true)
        })
    }

    pub fn record_pre_execution_failure(
        &self,
        run_id: &str,
        plan: &AgentTaskPlan,
        phase: &str,
        error: &Error,
    ) -> Result<AgentTaskRunRecord> {
        super::record_pre_execution_failure_in_store(self, run_id, plan, phase, error)
    }

    pub fn record_workspace_snapshot_fence_invalidation(
        &self,
        run_id: &str,
        plan: &AgentTaskPlan,
        error: &Error,
    ) -> Result<AgentTaskRunRecord> {
        super::record_workspace_snapshot_fence_invalidation_in_store(self, run_id, plan, error)
    }

    pub fn record_lab_offload_planned(
        &self,
        input: super::LabOffloadProxyPlan<'_>,
    ) -> Result<AgentTaskRunRecord> {
        super::lab_offload::record_lab_offload_planned_in_store(self, input)
    }

    pub fn record_detached_lab_run(
        &self,
        input: super::DetachedLabRunRecord<'_>,
    ) -> Result<AgentTaskRunRecord> {
        super::lab_offload::record_detached_lab_run_in_store(self, input)
    }

    pub(crate) fn mark_running(&self, run_id: &str) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::mark_running_in_store(self, run_id)
    }

    pub(crate) fn reserve_provider_execution(
        &self,
        run_id: &str,
        task: &crate::agent_task::AgentTaskRequest,
        attempt: u32,
    ) -> Result<super::ProviderExecutionReservation> {
        super::lifecycle_ops::reserve_provider_execution_in_store(self, run_id, task, attempt)
    }

    pub(crate) fn record_provider_launch_context(
        &self,
        run_id: &str,
        task_id: &str,
        attempt: u32,
        context: &crate::agent_task_provider::AgentTaskProviderLaunchContext,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_provider_launch_context_in_store(
            self, run_id, task_id, attempt, context,
        )
    }

    pub(crate) fn record_provider_execution_terminal(
        &self,
        run_id: &str,
        task_id: &str,
        attempt: u32,
        state: &str,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_provider_execution_terminal_in_store(
            self, run_id, task_id, attempt, state,
        )
    }

    pub(crate) fn record_provider_execution_terminal_with_model(
        &self,
        run_id: &str,
        task_id: &str,
        attempt: u32,
        state: &str,
        model: Option<&str>,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_provider_execution_terminal_with_model_in_store(
            self, run_id, task_id, attempt, state, model,
        )
    }

    pub(crate) fn record_provider_execution_cleanup_elapsed(
        &self,
        run_id: &str,
        task_id: &str,
        attempt: u32,
        elapsed_ms: u64,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_provider_execution_cleanup_elapsed_in_store(
            self, run_id, task_id, attempt, elapsed_ms,
        )
    }

    pub fn claim_cook_operation(
        &self,
        run_id: &str,
        operation_key: &str,
        lease: Duration,
    ) -> Result<super::ClaimOutcome> {
        super::cook_effects::claim_cook_operation_in_store(self, run_id, operation_key, lease)
    }

    pub fn complete_cook_operation(
        &self,
        run_id: &str,
        operation_key: &str,
        result: Value,
    ) -> Result<()> {
        super::cook_effects::complete_cook_operation_in_store(self, run_id, operation_key, result)
    }

    /// The run's aggregate as the JSON source promotion and review consume,
    /// serialized from the single aggregate store: the SQLite run row.
    pub(crate) fn aggregate_source(&self, run_id: &str) -> Result<String> {
        let aggregate = self.read_aggregate(run_id)?;
        serde_json::to_string_pretty(&aggregate).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some(format!("serialize agent-task aggregate {run_id}")),
            )
        })
    }

    pub fn operation_claim(
        &self,
        run_id: &str,
        operation_key: &str,
    ) -> Result<Option<super::OperationClaim>> {
        super::cook_effects::operation_claim_in_store(self, run_id, operation_key)
    }

    pub fn checkpoint_candidate_adoption_remediation(
        &self,
        run_id: &str,
        remediation_run_id: &str,
    ) -> Result<()> {
        super::lifecycle_candidate_adoption::checkpoint_candidate_adoption_remediation_in_store(
            self,
            run_id,
            remediation_run_id,
        )
    }

    pub fn cancel_reserved_detached_cook_handoff_attempt_if_cancelled(
        &self,
        cook_id: &str,
    ) -> Result<bool> {
        super::lifecycle_ops::cancel_reserved_detached_cook_handoff_attempt_if_cancelled_in_store(
            self, cook_id,
        )
    }

    pub fn require_detached_cook_handoff_fence_open(&self, cook_id: &str) -> Result<()> {
        super::lifecycle_ops::require_detached_cook_handoff_fence_open_in_store(self, cook_id)
    }

    pub fn start_candidate_adoption_with_policy(
        &self,
        run_id: &str,
        candidate_sha: &str,
        ai_model: &str,
        active_gate: &str,
        rerun_completed_gates: bool,
        replace_interrupted: bool,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_candidate_adoption::start_candidate_adoption_with_policy_in_store(
            self,
            run_id,
            candidate_sha,
            ai_model,
            active_gate,
            rerun_completed_gates,
            replace_interrupted,
        )
    }

    pub fn start_candidate_adoption_gate(
        &self,
        run_id: &str,
        command: &str,
        process_group: u32,
        timeout_seconds: u64,
    ) -> Result<()> {
        super::lifecycle_candidate_adoption::start_candidate_adoption_gate_in_store(
            self,
            run_id,
            command,
            process_group,
            timeout_seconds,
        )
    }

    pub(crate) fn heartbeat_candidate_adoption_gate(
        &self,
        run_id: &str,
        visibility: crate::agent_task_gate::AgentTaskGateVisibility,
        reveal_policy: crate::agent_task_gate::AgentTaskGateRevealPolicy,
        status: &crate::agent_task_gate::AgentTaskGateLiveStatus,
    ) -> Result<()> {
        super::lifecycle_candidate_adoption::heartbeat_candidate_adoption_gate_in_store(
            self,
            run_id,
            visibility,
            reveal_policy,
            status,
        )
    }

    pub fn candidate_adoption_cancel_requested(&self, run_id: &str) -> Result<bool> {
        super::lifecycle_candidate_adoption::candidate_adoption_cancel_requested_in_store(
            self, run_id,
        )
    }

    pub fn checkpoint_candidate_adoption(
        &self,
        run_id: &str,
        phase: &str,
        active_gate: &str,
    ) -> Result<()> {
        super::lifecycle_candidate_adoption::checkpoint_candidate_adoption_in_store(
            self,
            run_id,
            phase,
            active_gate,
        )
    }

    pub fn finish_candidate_adoption(
        &self,
        run_id: &str,
        error: Option<String>,
        supersede_pre_execution_failure: bool,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_candidate_adoption::finish_candidate_adoption_in_store(
            self,
            run_id,
            error,
            supersede_pre_execution_failure,
        )
    }

    pub fn record_candidate_adoption_result(&self, run_id: &str, result: Value) -> Result<()> {
        super::lifecycle_candidate_adoption::record_candidate_adoption_result_in_store(
            self, run_id, result,
        )
    }

    pub fn record_promotion(&self, run_id: &str, promotion: Value) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_promotion_in_store(self, run_id, promotion)
    }

    pub(crate) fn record_cook_finalization(
        &self,
        run_id: &str,
        finalization: Value,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_cook_finalization_in_store(self, run_id, finalization)
    }

    pub(crate) fn record_cook_delivery_blocker(
        &self,
        run_id: &str,
        blocker: crate::agent_task_service::CookDeliveryBlocker,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_cook_delivery_blocker_in_store(self, run_id, blocker)
    }

    pub fn read_controller_plan(&self, run_id: &str) -> Result<AgentTaskPlan> {
        let path = self.controller_plan_path(run_id);
        let plan = read_json(&path).map_err(|error| {
            Error::internal_io(
                format!(
                    "authoritative controller-owned plan for agent-task run `{run_id}` is unavailable at {}; lifecycle record plan_path is runner execution transport and cannot be used for controller readback: {}; re-cook this work with the current binary",
                    path.display(),
                    error.message
                ),
                Some(path.display().to_string()),
            )
        })?;
        validate_execution_budget(&plan)?;
        validate_managed_services(&plan)?;
        Ok(plan)
    }

    /// Replace the aggregate committed with an existing run row. Test
    /// fixtures only: production commits an aggregate through the typed
    /// aggregate projection transition, together with the record it projects.
    #[cfg(any(test, feature = "test-support"))]
    pub fn write_aggregate(&self, run_id: &str, aggregate: &AgentTaskAggregate) -> Result<()> {
        let record = self.read_record(run_id)?;
        self.write_record_with_aggregate(&record, Some(aggregate.clone()))
            .map(|_| ())
    }

    /// The single aggregate read: the aggregate committed with the run's
    /// SQLite row. This uses the lifecycle reader without initializing an
    /// empty store or re-entering lifecycle projection.
    pub fn read_aggregate(&self, run_id: &str) -> Result<AgentTaskAggregate> {
        let observations = self.open_observation_readonly()?;
        let run = observations.get_run(run_id)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "run_id",
                format!("agent-task run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            )
        })?;
        aggregate_from_run(&resolve_aggregate_payloads(&observations, run)?)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "run_id",
                format!("agent-task run '{run_id}' has no aggregate artifact yet"),
                Some(run_id.to_string()),
                None,
            )
        })
    }

    pub(crate) fn write_cook_index_attempt_locked(
        &self,
        cook_id: &str,
        attempt: u32,
        run_id: &str,
        recorded_at: String,
        candidate: Option<AgentTaskCookLatestSubstantiveCandidate>,
    ) -> Result<AgentTaskCookIndex> {
        let cook_id = sanitize_run_id(cook_id);
        let run_id = sanitize_run_id(run_id);
        self.validate_cook_index_attempt(&cook_id, attempt, &run_id)?;
        let mut index = if let Some(index) = projected_cook_index_in_store(self, &cook_id)? {
            index
        } else {
            AgentTaskCookIndex {
                schema: super::records::schemas::COOK_INDEX.to_string(),
                cook_id: cook_id.clone(),
                latest_run_id: run_id.clone(),
                latest_substantive_candidate: None,
                cancellation_fence: None,
                attempts: Vec::new(),
            }
        };
        index.cook_id = cook_id.clone();
        index.attempts.retain(|entry| entry.run_id != run_id);
        index.attempts.push(AgentTaskCookIndexAttempt {
            attempt,
            run_id,
            recorded_at,
        });
        index.latest_run_id = index
            .attempts
            .iter()
            .max_by_key(|entry| entry.attempt)
            .expect("Cook index has the recorded attempt")
            .run_id
            .clone();
        if let Some(candidate) = candidate {
            let replace = index
                .latest_substantive_candidate
                .as_ref()
                .is_none_or(|current| {
                    candidate.attempt > current.attempt
                        || (candidate.attempt == current.attempt
                            && candidate.run_id >= current.run_id)
                });
            if replace {
                index.latest_substantive_candidate = Some(candidate);
            }
        }
        persist_cook_index_in_store(self, &index)?;
        Ok(index)
    }

    pub(crate) fn validate_cook_index_attempt(
        &self,
        cook_id: &str,
        attempt: u32,
        run_id: &str,
    ) -> Result<()> {
        let cook_id = sanitize_run_id(cook_id);
        let run_id = sanitize_run_id(run_id);
        // SQLite owns the Cook index; there is no filesystem copy.
        let Some(index) = projected_cook_index_in_store(self, &cook_id)? else {
            return Ok(());
        };
        if index.cook_id != cook_id {
            return Err(Error::validation_invalid_argument(
                "cook_id",
                "durable Cook index belongs to a different Cook",
                Some(cook_id),
                None,
            ));
        }
        if index
            .attempts
            .iter()
            .any(|entry| entry.run_id == run_id && entry.attempt != attempt)
        {
            return Err(Error::validation_invalid_argument(
                "run_id",
                "durable Cook index maps this run to a different attempt",
                Some(run_id),
                None,
            ));
        }
        Ok(())
    }

    pub fn read_cook_index(&self, cook_id: &str) -> Result<AgentTaskCookIndex> {
        let cook_id = sanitize_run_id(cook_id);
        if let Some(index) = projected_cook_index_in_store(self, &cook_id)? {
            return Ok(index);
        }
        Err(Error::validation_invalid_argument(
            "cook_id",
            "canonical Cook alias projection not found; this store records no Cook with that ID; list in-flight Cooks with `homeboy agent-task list --active`",
            Some(cook_id),
            None,
        ))
    }

    pub(crate) fn select_cook_candidate(
        &self,
        cook_id: &str,
    ) -> Result<super::AgentTaskCookCandidateSelection> {
        super::lifecycle_ops::select_cook_candidate_in_store(self, cook_id)
    }

    pub(crate) fn update_cook_index(
        &self,
        cook_id: &str,
        mutate: impl FnOnce(&mut AgentTaskCookIndex) -> bool,
    ) -> Result<Option<AgentTaskCookIndex>> {
        let Some(mut index) = projected_cook_index_in_store(self, &sanitize_run_id(cook_id))?
        else {
            return Ok(None);
        };
        if mutate(&mut index) {
            // The mutated index is persisted whole. Re-deriving it from its
            // attempt fields would discard every other mutation the caller
            // made, including the cancellation fence that closes a mission.
            persist_cook_index_in_store(self, &index)?;
        }
        Ok(Some(index))
    }

    pub fn cook_index_exists(&self, cook_id: &str) -> bool {
        projected_cook_index_in_store(self, &sanitize_run_id(cook_id))
            .ok()
            .flatten()
            .is_some()
    }

    /// Persist the latest bounded, secret-safe terminal notification outcome
    /// in this store's own Cook directory rather than the ambient one.
    pub fn write_cook_notification_outcome(&self, cook_id: &str, outcome: &Value) -> Result<()> {
        let path = self
            .cook_dir(&sanitize_run_id(cook_id))
            .join("notification-outcome.json");
        write_private_json(&path, outcome)
    }

    /// The persisted terminal notification outcome in this store's own Cook
    /// directory, if one was recorded.
    pub fn read_cook_notification_outcome(&self, cook_id: &str) -> Result<Option<Value>> {
        let path = self
            .cook_dir(&sanitize_run_id(cook_id))
            .join("notification-outcome.json");
        if !path.exists() {
            return Ok(None);
        }
        read_json(&path).map(Some)
    }

    /// Claim the one terminal notification this store's Cook may deliver.
    ///
    /// The `O_EXCL` marker is created in this store's own Cook directory, so
    /// two stores hold two independent claims rather than contending for the
    /// ambient one.
    pub fn claim_cook_notification(&self, cook_id: &str, marker: &Value) -> Result<bool> {
        claim_cook_notification_event_in_store(self, cook_id, "notification", marker)
    }

    pub fn claim_cook_started_notification(&self, cook_id: &str) -> Result<bool> {
        if cook_id.trim().is_empty() {
            return Ok(false);
        }
        claim_cook_notification_event_in_store(
            self,
            cook_id,
            "notification-started",
            &serde_json::json!({"at": chrono::Utc::now().to_rfc3339(), "by": "cook-controller"}),
        )
    }

    /// Consume the started claim, recording what the dispatch achieved
    /// (`delivered` or `queued`) rather than assuming delivery.
    pub fn confirm_cook_started_notification(&self, cook_id: &str, state: &str) -> Result<()> {
        confirm_cook_notification_event_in_store(
            self,
            cook_id,
            "notification-started",
            &serde_json::json!({"at": chrono::Utc::now().to_rfc3339(), "by": "cook-controller", "state": state}),
        )
    }

    pub fn release_cook_started_notification_claim(&self, cook_id: &str) -> Result<()> {
        release_cook_notification_event_claim_in_store(self, cook_id, "notification-started")
    }

    /// Exactly-once marker for announcing that one attempt's automatic terminal
    /// continuation failed. Kept separate from the Cook terminal marker so a
    /// later operator `agent-task recover` can still announce the final outcome.
    pub fn claim_cook_continuation_failed_notification(
        &self,
        cook_id: &str,
        run_id: &str,
    ) -> Result<bool> {
        if cook_id.trim().is_empty() || run_id.trim().is_empty() {
            return Ok(false);
        }
        claim_cook_notification_event_in_store(
            self,
            cook_id,
            &continuation_failed_notification_event(run_id),
            &serde_json::json!({"at": chrono::Utc::now().to_rfc3339(), "by": "terminal-continuation"}),
        )
    }

    pub fn confirm_cook_continuation_failed_notification(
        &self,
        cook_id: &str,
        run_id: &str,
        state: &str,
    ) -> Result<()> {
        confirm_cook_notification_event_in_store(
            self,
            cook_id,
            &continuation_failed_notification_event(run_id),
            &serde_json::json!({"at": chrono::Utc::now().to_rfc3339(), "by": "terminal-continuation", "state": state}),
        )
    }

    pub fn release_cook_continuation_failed_notification_claim(
        &self,
        cook_id: &str,
        run_id: &str,
    ) -> Result<()> {
        release_cook_notification_event_claim_in_store(
            self,
            cook_id,
            &continuation_failed_notification_event(run_id),
        )
    }

    /// Commit a confirmed terminal delivery in this store's own Cook directory.
    pub fn confirm_cook_notification(&self, cook_id: &str, marker: &Value) -> Result<()> {
        confirm_cook_notification_event_in_store(self, cook_id, "notification", marker)
    }

    /// Release this store's own provisional terminal-notification claim.
    ///
    /// The claim, the confirmation, and this release are one exactly-once
    /// protocol, so all three have to name the same installation.
    pub fn release_cook_notification_claim(&self, cook_id: &str) -> Result<()> {
        release_cook_notification_event_claim_in_store(self, cook_id, "notification")
    }

    pub fn read_record(&self, run_id: &str) -> Result<AgentTaskRunRecord> {
        count_record_read(run_id);
        let store = self.open_observation_initialized()?;
        let run = store.get_run(run_id)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "run_id",
                format!("agent-task run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            )
        })?;
        if store
            .control_plane_resource_projection("agent_task_run", run_id)?
            .is_none()
        {
            return Err(Error::validation_invalid_argument(
                "run_id",
                "agent-task run is missing its resource projection",
                Some(run_id.to_string()),
                None,
            ));
        }
        Ok(snapshot_from_run(&resolve_run_payloads(&store, run)?)?.with_read_base())
    }

    /// List every durable agent-task record from this store's own observation
    /// database.
    ///
    /// Queue scanning is a read of the observation DB, not of the record files,
    /// so a scan that resolved it ambiently would inspect one queue while the
    /// claim it produced mutated another (#7505).
    pub fn read_records(&self) -> Result<Vec<AgentTaskRunRecord>> {
        let store = self.open_observation_readonly()?;
        let runs = store.list_runs(bounded_agent_task_filter(1000))?;
        Ok(records_with_health(&store, runs)?.0)
    }

    /// Read every retry successor of `source_run_id` whose run id starts with
    /// `run_id_prefix` from this store's own observation database.
    pub(crate) fn read_retry_successors(
        &self,
        source_run_id: &str,
        run_id_prefix: &str,
    ) -> Result<Vec<AgentTaskRunRecord>> {
        let observation = self.open_observation_initialized()?;
        let page = observation.list_runs_by_retry_of_page(
            "agent-task",
            source_run_id,
            run_id_prefix,
            RETRY_SUCCESSOR_SCAN_LIMIT,
        )?;
        if page.truncated {
            return Err(Error::internal_unexpected(format!(
                "retry lineage for {source_run_id} exceeded {RETRY_SUCCESSOR_SCAN_LIMIT} successors; \
                 refusing to answer from a truncated lineage"
            )));
        }
        page.runs
            .into_iter()
            .map(|run| stored_snapshot(&observation, run))
            .collect()
    }

    pub(crate) fn record_run_aggregate(
        &self,
        run_id: &str,
        plan: &AgentTaskPlan,
        aggregate: &AgentTaskAggregate,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_run_aggregate_in_store(self, run_id, plan, aggregate)
    }

    /// Check this store for one exact durable run identity without Cook alias
    /// resolution.
    pub fn record_exists(&self, run_id: &str) -> Result<bool> {
        Ok(self
            .open_observation_initialized()?
            .get_run(run_id)?
            .is_some())
    }

    /// Check this store for one exact durable run identity without creating its
    /// observation database, running migrations, or triggering startup repair.
    /// Whether this store holds a durable agent-task record for `run_id`.
    ///
    /// The observation database is shared with every other run kind, so a bare
    /// row lookup is not an agent-task existence check: a rig or bench run id,
    /// or an `agent-task` observation row that never carried a lifecycle
    /// snapshot, would otherwise claim lifecycle ownership. A record exists
    /// exactly when [`parse_record_from_run`] has something to decode.
    pub fn record_exists_readonly(&self, run_id: &str) -> Result<bool> {
        Self::record_exists_in_observations(&self.open_observation_without_repair()?, run_id, false)
    }

    /// Check lifecycle row existence on a shared reader, optionally following
    /// the Cook alias. Do not select an attempt or hydrate any payloads.
    pub(crate) fn record_exists_in_observations(
        observations: &ObservationStore,
        id: &str,
        follow_cook_alias: bool,
    ) -> Result<bool> {
        observations.run_has_metadata(
            id,
            "agent-task",
            "$.agent_task_run",
            follow_cook_alias.then_some("agent_task_run"),
        )
    }

    /// This store's bounded page of raw durable agent-task observation rows.
    ///
    pub fn read_records_with_health_bounded(
        &self,
        limit: usize,
    ) -> Result<(Vec<AgentTaskRunRecord>, super::AgentTaskRecordHealthSummary)> {
        let store = self.open_observation_readonly()?;
        let runs = store.list_runs(bounded_agent_task_filter(limit))?;
        let (mut records, health) = records_with_health(&store, runs)?;
        super::lifecycle_ops::sort_records_newest_first(&mut records);
        Ok((records, health))
    }

    /// Read every durable registry record in this store without a display bound.
    pub fn read_all_records_with_health(
        &self,
    ) -> Result<(Vec<AgentTaskRunRecord>, super::AgentTaskRecordHealthSummary)> {
        let store = self.open_observation_readonly()?;
        let runs = store.list_runs_all(RunListFilter {
            kind: Some("agent-task".to_string()),
            ..Default::default()
        })?;
        records_with_health(&store, runs)
    }

    /// Non-terminal agent-task records. Queued and running states persist as
    /// a `running` run, so the indexed status query replaces decoding the
    /// whole historical registry to find the few live records.
    pub fn read_active_records(
        &self,
    ) -> Result<(Vec<AgentTaskRunRecord>, super::AgentTaskRecordHealthSummary)> {
        let store = self.open_observation_readonly()?;
        let active: Vec<RunRecord> = store
            .list_active_runs()?
            .into_iter()
            .filter(|run| run.kind == "agent-task")
            .collect();
        let (mut records, health) = records_with_health(&store, active)?;
        records.retain(|record| !record.state().is_terminal());
        Ok((records, health))
    }

    /// Records a Cook may still be live in: queued and running records,
    /// records whose continuation is pending or claimed, and records with an
    /// active promotion. A superset of every record
    /// [`super::cook_live_phase`] can answer for; settled history is never
    /// decoded (#20407).
    pub fn read_live_cook_candidates(&self) -> Result<Vec<AgentTaskRunRecord>> {
        self.read_orchestration_candidates(&AgentTaskOrchestrationCandidates {
            running: true,
            continuation_states: &["pending", "claimed"],
            active_promotion: true,
        })
    }

    /// Records whose Cook continuation work is pending, without decoding
    /// records whose continuation was consumed or never owed (#20407).
    pub fn read_pending_continuation_records(&self) -> Result<Vec<AgentTaskRunRecord>> {
        self.read_orchestration_candidates(&AgentTaskOrchestrationCandidates {
            continuation_states: &["pending"],
            ..Default::default()
        })
    }

    fn read_orchestration_candidates(
        &self,
        select: &AgentTaskOrchestrationCandidates<'_>,
    ) -> Result<Vec<AgentTaskRunRecord>> {
        let store = self.open_observation_readonly()?;
        let runs = store.list_agent_task_orchestration_candidates(select, 1000)?;
        Ok(records_with_health(&store, runs)?.0)
    }

    /// Read one immutable-keyset page of typed agent-task records without
    /// loading the full historical registry.
    pub(crate) fn read_record_page(
        &self,
        after: Option<ObservationRunCursor>,
        limit: usize,
    ) -> Result<(Vec<AgentTaskRunRecord>, bool, Option<ObservationRunCursor>)> {
        let (records, _, truncated, next) = self.read_record_keyset_page(after, limit)?;
        Ok((
            records.into_iter().map(|record| record.record).collect(),
            truncated,
            next,
        ))
    }

    /// Read one immutable-keyset page, omitting unreadable rows.
    /// The continuation is based on the
    /// physical observation page, so unreadable rows never stall a walk.
    pub(crate) fn read_record_keyset_page(
        &self,
        after: Option<ObservationRunCursor>,
        limit: usize,
    ) -> Result<(
        Vec<AgentTaskRecordPageRecord>,
        usize,
        bool,
        Option<ObservationRunCursor>,
    )> {
        self.read_filtered_record_keyset_page(after, limit, false)
    }

    pub(crate) fn read_filtered_record_keyset_page(
        &self,
        after: Option<ObservationRunCursor>,
        limit: usize,
        active: bool,
    ) -> Result<(
        Vec<AgentTaskRecordPageRecord>,
        usize,
        bool,
        Option<ObservationRunCursor>,
    )> {
        let store = self.open_observation_readonly()?;
        let page = store.list_runs_page(RunListFilter {
            kind: Some("agent-task".to_string()),
            status: active.then(|| "running".to_string()),
            limit: Some(i64::try_from(limit.clamp(1, 101)).expect("bounded page limit")),
            after,
            ..Default::default()
        })?;
        let physical_count = page.runs.len();
        let records = page_records(&store, page.runs)?;
        Ok((records, physical_count, page.truncated, page.next_cursor))
    }

    pub(crate) fn read_mission_record_page(
        &self,
        mission_id: &str,
        after: Option<ObservationRunCursor>,
        limit: usize,
    ) -> Result<(Vec<AgentTaskRunRecord>, bool, Option<ObservationRunCursor>)> {
        let observation = self.open_observation_readonly()?;
        let page = observation.list_mission_runs_page(mission_id, after.as_ref(), limit)?;
        let records = page
            .runs
            .into_iter()
            .map(|run| stored_snapshot(&observation, run))
            .collect::<Result<Vec<_>>>()?;
        Ok((records, page.truncated, page.next_cursor))
    }

    pub(crate) fn read_mission(
        &self,
        mission_id: &str,
    ) -> Result<Option<homeboy_core::observation::MissionRecord>> {
        self.open_observation_readonly()?.get_mission(mission_id)
    }

    pub(crate) fn read_mission_page(
        &self,
        after: Option<&homeboy_core::observation::MissionCursor>,
        limit: usize,
    ) -> Result<homeboy_core::observation::MissionPage> {
        self.open_observation_readonly()?
            .list_missions_page(after, limit)
    }

    /// Register a Cook attempt using this store's record, lock, index, and
    /// terminal-projection roots.
    pub fn record_cook_attempt(
        &self,
        cook_id: &str,
        attempt: u32,
        run_id: &str,
    ) -> Result<AgentTaskCookIndex> {
        super::lifecycle_ops::record_cook_attempt_in_store(self, cook_id, attempt, run_id)
    }

    /// Persist Cook phase and an optional provider activity sample using this
    /// store's durable lifecycle roots.
    pub fn record_cook_progress_with_activity(
        &self,
        run_id: &str,
        phase: &str,
        attempt: u32,
        detail: Option<&str>,
        activity: Option<Value>,
    ) -> Result<AgentTaskRunRecord> {
        super::lifecycle_ops::record_cook_progress_with_activity_in_store(
            self, run_id, phase, attempt, detail, activity,
        )
    }

    pub(crate) fn record_metadata_value(
        &self,
        run_id: &str,
        key: &str,
        value: Value,
    ) -> Result<()> {
        let run_id = sanitize_run_id(run_id);
        self.mutate_record(&run_id, |record| {
            record
                .ensure_metadata_object()
                .insert(key.to_string(), value.clone());
            record.updated_at = Some(super::now_timestamp());
            true
        })
        .map(|_| ())
    }

    /// Offer `decision` to the run's placement owner,
    /// [`AgentTaskRunRecord::adopt_execution_placement`], and persist it when
    /// adopted. Returns whether the record changed.
    pub fn adopt_execution_placement(
        &self,
        run_id: &str,
        decision: &homeboy_lab_contract::ExecutionPlacementDecision,
        source: super::ExecutionPlacementSource,
    ) -> Result<bool> {
        Ok(self
            .advance_when(
                run_id,
                AgentTaskAdvance::ExecutionPlacement,
                |record, write| {
                    let adopted = record.adopt_execution_placement(write, decision.clone(), source);
                    if adopted {
                        record.updated_at = Some(super::now_timestamp());
                    }
                    adopted
                },
            )?
            .is_some())
    }

    /// Prepare a typed advance from the current record. Returning false writes nothing.
    pub(crate) fn advance_when(
        &self,
        run_id: &str,
        kind: AgentTaskAdvance,
        mut prepare: impl FnMut(&mut AgentTaskRunRecord, &SealedWrite) -> bool,
    ) -> Result<Option<AgentTaskRunRecord>> {
        self.transition_when(run_id, |stored, write| {
            let mut prepared = Box::new(stored.clone());
            prepare(&mut prepared, write).then_some(AgentTaskTransition::Advance { kind, prepared })
        })
    }

    /// Bind workspace facts through a revision-fenced lifecycle advance.
    pub(crate) fn advance_cook_workspace(
        &self,
        run_id: &str,
        mut update: impl FnMut(&mut super::CookWorkspaceBinding),
    ) -> Result<Option<AgentTaskRunRecord>> {
        self.advance_when(run_id, AgentTaskAdvance::CookWorkspace, |record, write| {
            update(record.cook_workspace_binding_mut(write));
            true
        })
    }

    /// Record baseline evidence through a revision-fenced lifecycle advance.
    pub(crate) fn advance_cook_baseline(
        &self,
        run_id: &str,
        update: impl Fn(&mut super::CookBaseline),
    ) -> Result<Option<AgentTaskRunRecord>> {
        self.advance_when(run_id, AgentTaskAdvance::CookBaseline, |record, write| {
            let mut baseline = record.cook_baseline().cloned().unwrap_or_default();
            update(&mut baseline);
            record.set_cook_baseline(write, Some(baseline));
            record.updated_at = Some(super::now_timestamp());
            true
        })
    }

    /// Name the Cook that owns a run through a revision-fenced lifecycle
    /// advance, keeping any attempt already registered.
    pub(crate) fn advance_cook_owner(&self, run_id: &str, cook_id: &str) -> Result<()> {
        self.advance_when(
            &sanitize_run_id(run_id),
            AgentTaskAdvance::CookMembership,
            |record, write| {
                if record.cook_id() == Some(cook_id) {
                    return false;
                }
                let attempt = record.cook_attempt();
                record.set_cook_membership(
                    write,
                    Some(super::CookMembership {
                        cook_id: cook_id.to_string(),
                        attempt,
                    }),
                );
                record.updated_at = Some(super::now_timestamp());
                true
            },
        )
        .map(|_| ())
    }

    /// Bind a claimed run to the control-plane request that executes it.
    pub(crate) fn advance_control_plane_submission(
        &self,
        run_id: &str,
        request: &super::ControlPlaneSubmission,
    ) -> Result<Option<AgentTaskRunRecord>> {
        self.advance_when(run_id, AgentTaskAdvance::BindSubmission, |record, write| {
            let mut submission = record.submission().cloned().unwrap_or_default();
            submission.control_plane = Some(request.clone());
            record.set_submission(write, Some(submission));
            record.updated_at = Some(super::now_timestamp());
            true
        })
    }

    /// Record retry lineage through a revision-fenced lifecycle advance.
    pub(crate) fn advance_retry_lineage(
        &self,
        run_id: &str,
        update: impl Fn(&mut super::RetryLineage),
    ) -> Result<Option<AgentTaskRunRecord>> {
        self.advance_when(run_id, AgentTaskAdvance::RetryLineage, |record, write| {
            let mut lineage = record.retry_lineage().cloned().unwrap_or_default();
            update(&mut lineage);
            record.set_retry_lineage(write, Some(lineage));
            record.updated_at = Some(super::now_timestamp());
            true
        })
    }

    /// Set the original caller checkout on a live admission, never replacing it.
    pub fn bind_caller_workspace(
        &self,
        run_id: &str,
        workspace: &super::CallerWorkspace,
    ) -> Result<AgentTaskRunRecord> {
        let updated =
            self.advance_when(run_id, AgentTaskAdvance::CookWorkspace, |record, write| {
                if record.state().is_terminal() || record.caller_workspace().is_some() {
                    return false;
                }
                let binding = record.cook_workspace_binding_mut(write);
                binding.caller_workspace = Some(workspace.clone());
                binding.caller_checkout_pending = false;
                true
            })?;
        let record = match updated {
            Some(record) => record,
            None => self.read_record_bounded(run_id)?,
        };
        if !record.state().is_terminal() && record.caller_workspace() != Some(workspace) {
            return Err(Error::validation_invalid_argument(
                "caller_workspace",
                "Cook admission checkout differs from its original caller ownership",
                Some(run_id.to_owned()),
                None,
            ));
        }
        Ok(record)
    }

    /// Record or clear the Lab admission one queued attempt waits in.
    pub fn record_admission_wait(
        &self,
        run_id: &str,
        wait: Option<super::AdmissionWait>,
    ) -> Result<()> {
        self.advance_when(
            run_id,
            AgentTaskAdvance::ExecutionPlacement,
            |record, write| {
                if record.admission_wait() == wait.as_ref() {
                    return false;
                }
                record.set_admission_wait(write, wait.clone());
                true
            },
        )
        .map(|_| ())
    }

    /// Prepare sealed state on a caller-held record that a typed transition
    /// then commits. Untyped annotations never take a caller's record, so what
    /// this prepares can reach the store no other way.
    pub(crate) fn prepare_transition<T>(
        &self,
        record: &mut AgentTaskRunRecord,
        prepare: impl FnOnce(&mut AgentTaskRunRecord, &SealedWrite) -> T,
    ) -> T {
        prepare(record, &SealedWrite(()))
    }

    /// Project the runner phase, with any annotation beside it, onto the
    /// current run as [`AgentTaskAdvance::RunnerPhase`]. `project` answers as
    /// for [`Self::mutate_record`]: no write, a write, or a write that also
    /// renews a live workspace lease.
    pub(crate) fn advance_runner_phase<M: Into<RecordMutation>>(
        &self,
        run_id: &str,
        project: impl FnOnce(&mut AgentTaskRunRecord, &SealedWrite) -> M,
    ) -> Result<Option<AgentTaskRunRecord>> {
        let nested = self.lock_is_held();
        let committed = self.with_store_lock(|| {
            let stored = self.read_record(run_id)?;
            let mut prepared = Box::new(stored.clone());
            match project(&mut prepared, &SealedWrite(())).into() {
                RecordMutation::Skip => return Ok(None),
                RecordMutation::Write => {}
                RecordMutation::RenewWorkspace => {
                    super::workspace_claims::renew_record_workspace_owner_in_store(
                        &homeboy_core::workspace_claim::WorkspaceClaimStore::in_data_root(
                            &self.data_root(),
                        ),
                        &mut prepared,
                    )?;
                }
            }
            let revision = stored.revision;
            self.apply_transition_locked(
                stored,
                revision,
                AgentTaskTransition::Advance {
                    kind: AgentTaskAdvance::RunnerPhase,
                    prepared,
                },
            )?
            .map(|committed| Some(committed.with_read_base()))
            .map_err(|conflict| AgentTaskTransitionError::Conflict(conflict).into())
        })?;
        if !nested && committed.is_some() {
            self.project_terminal_record_after_unlock(run_id)?;
        }
        Ok(committed)
    }

    /// Persist the Cook's Lab preacceptance receipt for one attempt.
    pub(crate) fn record_lab_preacceptance(
        &self,
        run_id: &str,
        receipt: super::LabPreacceptanceReceipt,
    ) -> Result<()> {
        self.advance_when(
            run_id,
            AgentTaskAdvance::ExecutionPlacement,
            |record, write| {
                if record.lab_preacceptance() == Some(&receipt) {
                    return false;
                }
                record.set_lab_preacceptance(write, Some(receipt.clone()));
                record.updated_at = Some(super::now_timestamp());
                true
            },
        )
        .map(|_| ())
    }

    /// Record the operator's acceptance of an incomplete candidate, unless the
    /// run already holds a different one or a partial delivery.
    pub(crate) fn record_operator_acceptance(
        &self,
        run_id: &str,
        receipt: &super::OperatorAcceptance,
    ) -> Result<()> {
        let mut conflict = None;
        self.advance_when(run_id, AgentTaskAdvance::CookDelivery, |record, write| {
            conflict = record
                .cook_delivery()
                .partial_delivery
                .as_ref()
                .map(|_| "the run already records a partial delivery");
            conflict.is_none()
                && record_once(
                    record,
                    |record| &mut record.candidate_acceptance_mut(write).operator_acceptance,
                    receipt,
                    &mut conflict,
                )
        })?;
        refuse_receipt_conflict("operator_acceptance", run_id, conflict)
    }

    /// Record the operator's partial publication, unless the run already holds
    /// a different one or an operator acceptance.
    pub(crate) fn record_partial_delivery(
        &self,
        run_id: &str,
        receipt: &crate::agent_task_service::PartialDelivery,
    ) -> Result<()> {
        let mut conflict = None;
        self.advance_when(run_id, AgentTaskAdvance::CookDelivery, |record, write| {
            conflict = record
                .candidate_acceptance()
                .operator_acceptance
                .as_ref()
                .map(|_| "the run already records an operator acceptance");
            conflict.is_none()
                && record_once(
                    record,
                    |record| &mut record.cook_delivery_mut(write).partial_delivery,
                    receipt,
                    &mut conflict,
                )
        })?;
        refuse_receipt_conflict("partial_delivery", run_id, conflict)
    }

    /// Record the review form supplied for the run, unless it already holds a
    /// different one. This keeps concurrent recoveries from publishing against
    /// a form another caller authored.
    pub(crate) fn record_recovery_review_form(
        &self,
        run_id: &str,
        form: &crate::agent_task_service::RecoveryReviewForm,
    ) -> Result<()> {
        let mut conflict = None;
        self.advance_when(run_id, AgentTaskAdvance::CookDelivery, |record, write| {
            conflict = None;
            record_once(
                record,
                |record| &mut record.cook_delivery_mut(write).recovery_review_form,
                form,
                &mut conflict,
            )
        })?;
        refuse_receipt_conflict("recovery_review_form", run_id, conflict)
    }

    /// Record the GitHub identity the run's publication acts as.
    pub(crate) fn record_publication_identity(&self, run_id: &str, identity: &str) -> Result<()> {
        self.advance_when(run_id, AgentTaskAdvance::CookDelivery, |record, write| {
            if record.cook_delivery().publication_identity.as_deref() == Some(identity) {
                return false;
            }
            record.cook_delivery_mut(write).publication_identity = Some(identity.to_string());
            record.updated_at = Some(super::now_timestamp());
            true
        })
        .map(|_| ())
    }

    pub fn read_record_bounded(&self, run_id: &str) -> Result<AgentTaskRunRecord> {
        let store = self.open_observation_readonly()?;
        let run = store.get_run(run_id)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "run_id",
                format!("agent-task run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            )
        })?;
        snapshot_from_run(&resolve_run_payloads(&store, run)?)
    }

    /// Read the record named by a durable Cook alias or an exact attempt ID.
    /// The compact delivery projection is inline; do not hydrate report artifacts.
    pub(crate) fn read_cook_status_record(&self, id: &str) -> Result<AgentTaskRunRecord> {
        let id = sanitize_run_id(id);
        let store = self.open_observation_readonly()?;
        let run = store
            .get_run_by_alias(&id, "agent_task_run")?
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "run_id",
                    format!("agent-task run record not found: {id}"),
                    Some(id.clone()),
                    None,
                )
            })?;
        stored_snapshot(&store, run)
    }

    /// Decode a row of this store that a caller already holds.
    pub(crate) fn decode_run(&self, run: &RunRecord) -> Result<AgentTaskRunRecord> {
        snapshot_from_run(run)
            .or_else(|_| stored_snapshot(&self.open_observation_readonly()?, run.clone()))
    }

    /// Read only a run's execution state.
    pub fn read_run_state(&self, run_id: &str) -> Result<RunExecutionState> {
        run_state_from_observations(&self.open_observation_readonly()?, run_id)
            .map(|(state, _)| state)
    }

    /// Read one record and its mirrored aggregate from the same read-only
    /// SQLite observation. A run without an aggregate returns `None`.
    pub fn read_record_with_aggregate_bounded(
        &self,
        run_id: &str,
    ) -> Result<(AgentTaskRunRecord, Option<AgentTaskAggregate>)> {
        let store = self.open_observation_readonly()?;
        let run = store.get_run(run_id)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "run_id",
                format!("agent-task run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            )
        })?;
        record_and_aggregate_from_run(&resolve_run_payloads(&store, run)?)
    }

    /// Replace a record unconditionally, ignoring its revision. Test fixtures
    /// only: production writes use [`Self::mutate_record`] or typed transitions.
    #[cfg(any(test, feature = "test-support"))]
    pub fn write_record(&self, record: &AgentTaskRunRecord) -> Result<()> {
        self.write_record_with_aggregate(
            record,
            read_mirrored_aggregate_in_store(self, &record.run_id)?,
        )
        .map(|_| ())
    }

    /// Rewrite a record from a fixture, sealed fields included, which
    /// [`Self::mutate_record`] would restore.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rewrite_record_for_test<T>(
        &self,
        run_id: &str,
        rewrite: impl FnOnce(&mut AgentTaskRunRecord) -> T,
    ) -> Result<AgentTaskRunRecord> {
        let mut record = self.read_record(&sanitize_run_id(run_id))?;
        rewrite(&mut record);
        self.write_record(&record)?;
        record.revision = self.read_record(&record.run_id)?.revision;
        Ok(record)
    }

    /// Commit a typed non-terminal change at `record.revision`, validating it
    /// against the stored record. Non-overlapping concurrent writes can rebase.
    pub(crate) fn advance_record(
        &self,
        record: &mut AgentTaskRunRecord,
        kind: AgentTaskAdvance,
        seal: impl FnOnce(&mut AgentTaskRunRecord, &SealedWrite) -> Result<()>,
    ) -> Result<()> {
        seal(record, &SealedWrite(()))?;
        let mut prepared = record.clone();
        let nested = self.lock_is_held();
        // Admission and supervisor inheritance inside a larger transaction
        // bind custody without changing the workspace lease.
        if !nested
            || !matches!(
                kind,
                AgentTaskAdvance::Start | AgentTaskAdvance::InheritExecutionSupervisor
            )
        {
            super::workspace_claims::renew_record_workspace_owner_in_store(
                &homeboy_core::workspace_claim::WorkspaceClaimStore::in_data_root(
                    &self.data_root(),
                ),
                &mut prepared,
            )?;
        }
        let committed = self.with_store_lock(|| self.commit_advance_locked(&prepared, kind))?;
        if !nested {
            self.project_terminal_record_after_unlock(&committed.run_id)?;
        }
        *record = committed.with_read_base();
        Ok(())
    }

    /// Import a record and aggregate whose authority is another store (a Lab
    /// runner's result), replacing whatever this store holds for the run.
    ///
    /// The imported revision belongs to the remote store, so it is replaced by
    /// the local one read under the lifecycle lock; the write is fenced at that
    /// revision and recorded as an `import` transition.
    pub(crate) fn import_record_with_aggregate(
        &self,
        record: &mut AgentTaskRunRecord,
        aggregate: &AgentTaskAggregate,
    ) -> Result<()> {
        let committed = self.with_store_lock(|| {
            let stored = self.read_record(&record.run_id).ok();
            record.revision = stored.as_ref().map_or(0, |stored| stored.revision);
            // Remote execution identity is not custody on this controller.
            record.keep_sealed_state_from(&SealedWrite(()), stored.as_ref());
            record.keep_cook_delivery_from(&SealedWrite(()), stored.as_ref());
            record.keep_candidate_acceptance_from(&SealedWrite(()), stored.as_ref());
            record.replace_terminal_evidence_of(&SealedWrite(()), stored.as_ref());
            record.replace_provider_execution_of(&SealedWrite(()), stored.as_ref());
            record.replace_materialization_of(&SealedWrite(()), stored.as_ref());
            let committed = write_record_fenced(
                self,
                record,
                Some(aggregate.clone()),
                true,
                true,
                RecordWriteGuard {
                    expected_revision: record.revision,
                    from: stored.map_or(record.state(), |stored| stored.state()),
                    transition: Some("import"),
                    typed_transition: false,
                },
            )?;
            Ok(committed)
        })?;
        self.project_terminal_record_after_unlock(&committed.run_id)?;
        record.revision = committed.revision;
        Ok(())
    }

    fn commit_advance_locked(
        &self,
        prepared: &AgentTaskRunRecord,
        kind: AgentTaskAdvance,
    ) -> Result<AgentTaskRunRecord> {
        if kind == AgentTaskAdvance::Submit {
            // A submission may create the row, so there is no stored record
            // to validate against; the fence alone proves it replaces exactly
            // the record the submission merged from (revision 0: none).
            return write_record_fenced(
                self,
                prepared,
                read_mirrored_aggregate_in_store(self, &prepared.run_id)?,
                true,
                true,
                RecordWriteGuard::annotation(prepared),
            );
        }
        let mut candidate = prepared.clone();
        let mut attempts = 0;
        loop {
            let transition = AgentTaskTransition::Advance {
                kind,
                prepared: Box::new(candidate.clone()),
            };
            let conflict = match self.apply_transition_locked(
                self.read_record(&candidate.run_id)?,
                candidate.revision,
                transition,
            )? {
                Ok(committed) => return Ok(committed),
                Err(conflict) => conflict,
            };
            attempts += 1;
            if attempts >= TRANSITION_RETRY_ATTEMPTS {
                return Err(AgentTaskTransitionError::Conflict(conflict).into());
            }
            // Reapply only this caller's delta, always from its original read
            // base. Each commit re-validates the typed edge against the fresh
            // record; terminal/ownership changes and overlapping edits refuse.
            let stored = self.read_record(&prepared.run_id)?;
            candidate = super::record_rebase::rebase_onto(prepared, &stored)
                .ok_or_else(|| Error::from(AgentTaskTransitionError::Conflict(conflict)))?;
        }
    }

    /// Rearm a retryable zero-provider record as queued. The caller's copy
    /// carries whichever controller runtime its submission admitted; `seal`
    /// makes the submission's sealed-field changes, as for
    /// [`Self::advance_record`].
    pub(crate) fn rearm_pre_execution_record(
        &self,
        record: &AgentTaskRunRecord,
        seal: impl FnOnce(&mut AgentTaskRunRecord, &SealedWrite) -> Result<()>,
    ) -> Result<AgentTaskRunRecord> {
        self.with_store_lock(|| {
            let existing = self.read_record(&record.run_id)?;
            if !existing.state().is_terminal()
                || !crate::agent_task_service::has_unambiguous_zero_execution(&existing)
                || !crate::agent_task_service::cook_pre_execution::retryable_pre_execution_failure(
                    &existing,
                )
                || existing.provider_executions_consumed() != 0
            {
                return Err(Error::validation_invalid_argument(
                    "pre_execution_recovery",
                    "rearming requires a retryable terminal pre-execution record with zero provider executions",
                    Some(record.run_id.clone()),
                    None,
                ));
            }
            if record.state() != RunExecutionState::Queued
                || record.run_id != existing.run_id
                || record.plan_id != existing.plan_id
            {
                return Err(Error::validation_invalid_argument(
                    "pre_execution_recovery",
                    "rearming must preserve the durable run and plan identity while rearming it as queued",
                    Some(record.run_id.clone()),
                    None,
                ));
            }

            let mut rebound = record.clone();
            seal(&mut rebound, &SealedWrite(()))?;
            // The submission and its execution intents replace the terminal record's.
            let intents = rebound.execution_step().clone();
            let submission = rebound.submission().cloned();
            rebound.keep_sealed_state_from(&SealedWrite(()), Some(&existing));
            if !intents.is_empty() || !rebound.execution_step().is_empty() {
                *rebound.execution_step_mut(&SealedWrite(())) = intents;
            }
            rebound.set_submission(&SealedWrite(()), submission);
            // Explicit recovery starts a new execution; the ledger keeps the old receipt.
            rebound.set_cancellation(&SealedWrite(()), None);
            rebound
                .terminal_evidence_mut(&SealedWrite(()))
                .pre_execution_recovery = Some(super::PreExecutionRecovery {
                schema: "homeboy/pre-execution-recovery/v1".to_string(),
                reason: "retryable_pre_execution_failure".to_string(),
                recovered_at: super::now_timestamp(),
            });
            // The rearmed run is no longer the pre-execution failure it was.
            rebound.retire_pre_execution_outcome(&SealedWrite(()));
            // Rearming replaces the terminal record with the caller's queued
            // copy, so it commits only at the revision that copy was read at.
            // The synthetic pre-execution failure aggregate is dropped with it:
            // it is no longer an execution result of the now-queued run (#13552).
            write_record_fenced(
                self,
                &rebound,
                None,
                false,
                true,
                RecordWriteGuard {
                    expected_revision: rebound.revision,
                    from: existing.state(),
                    transition: Some("rearm"),
                    typed_transition: false,
                },
            )
        })
    }

    /// The only writer of [`AgentTaskRunRecord::cook_continuation`].
    ///
    /// `decide` runs on the record read under the lifecycle lock and its
    /// stored continuation (empty when it has none). It changes the
    /// continuation and may annotate metadata beside it; returning `false`
    /// writes nothing. The commit is a typed
    /// [`AgentTaskAdvance::CookContinuation`]. The scheduler binding can be
    /// updated in the same transaction as the continuation decision.
    pub(crate) fn advance_cook_continuation(
        &self,
        run_id: &str,
        mut decide: impl FnMut(
            &mut AgentTaskRunRecord,
            &mut super::CookContinuation,
            &SealedWrite,
        ) -> bool,
    ) -> Result<Option<AgentTaskRunRecord>> {
        self.advance_when(
            run_id,
            AgentTaskAdvance::CookContinuation,
            |record, write| {
                let mut continuation = record.cook_continuation().cloned().unwrap_or_default();
                if !decide(record, &mut continuation, write) {
                    return false;
                }
                record.set_cook_continuation(write, Some(continuation));
                record.updated_at = Some(super::now_timestamp());
                true
            },
        )
    }

    /// Apply an annotation to the current run under the lifecycle lock.
    /// Return `false` for no write or `RecordMutation::RenewWorkspace` to renew
    /// a live workspace lease with the write. A nested transaction owns its
    /// own terminal projection.
    pub fn mutate_record<M: Into<RecordMutation>>(
        &self,
        run_id: &str,
        mutate: impl FnOnce(&mut AgentTaskRunRecord) -> M,
    ) -> Result<Option<AgentTaskRunRecord>> {
        let nested = self.lock_is_held();
        let record = self.with_store_lock(|| {
            let mut record = self.read_record(run_id)?;
            let guard = RecordWriteGuard::annotation(&record);
            let workspace = record.cook_workspace_binding().cloned();
            let baseline = record.cook_baseline().cloned();
            let submission = record.submission().cloned();
            let membership = record.cook_membership().cloned();
            let retry_lineage = record.retry_lineage().cloned();
            let cancellation = record.cancellation().cloned();
            let runner_phase = record.runner_phase().clone();
            let delivery = record.cook_delivery().clone();
            let acceptance = record.candidate_acceptance().clone();
            let evidence = record.terminal_evidence().clone();
            let provider_execution = record.provider_execution().clone();
            let materialization = record.materialization().clone();
            let mutation = mutate(&mut record).into();
            let changed = if matches!(mutation, RecordMutation::Skip) {
                None
            } else if record.cancellation() != cancellation.as_ref() {
                Some("only a typed transition can change cancellation")
            } else if *record.runner_phase() != runner_phase {
                Some("only a typed transition can change the runner phase")
            } else if *record.cook_delivery() != delivery {
                Some("only a typed transition can change the Cook delivery")
            } else if *record.candidate_acceptance() != acceptance {
                Some("only a typed transition can change the candidate acceptance")
            } else if *record.terminal_evidence() != evidence {
                Some("only a typed transition can change the terminal evidence")
            } else if *record.provider_execution() != provider_execution {
                Some("only a typed transition can change the provider execution")
            } else if *record.materialization() != materialization {
                Some("only a typed transition can change the materialization")
            } else {
                None
            };
            if let Some(reason) = changed {
                return Err(super::terminal_transition::illegal_state_transition(
                    run_id,
                    guard.from,
                    record.state(),
                    "annotate",
                    reason,
                ));
            }
            match mutation {
                RecordMutation::Skip => return Ok(None),
                RecordMutation::Write => {}
                RecordMutation::RenewWorkspace => {
                    super::workspace_claims::renew_record_workspace_owner_in_store(
                        &homeboy_core::workspace_claim::WorkspaceClaimStore::in_data_root(
                            &self.data_root(),
                        ),
                        &mut record,
                    )?;
                }
            }
            record.set_cook_workspace_binding(&SealedWrite(()), workspace);
            record.set_cook_baseline(&SealedWrite(()), baseline);
            record.set_submission(&SealedWrite(()), submission);
            record.set_cook_membership(&SealedWrite(()), membership);
            record.set_retry_lineage(&SealedWrite(()), retry_lineage);
            write_record_fenced(
                self,
                &record,
                read_mirrored_aggregate_in_store(self, run_id)?,
                true,
                true,
                guard,
            )
            .map(|record| Some(record.with_read_base()))
        })?;
        if !nested && record.is_some() {
            self.project_terminal_record_after_unlock(run_id)?;
        }
        Ok(record)
    }

    /// Commit a typed terminal transition only while the stored run revision
    /// still equals `expected_revision` (#15718).
    ///
    /// The check runs in the same SQL statement as the row replacement, the
    /// committed revision is the stored one plus one, and a `run.transitioned`
    /// event is appended in that transaction. A stale `expected_revision`
    /// returns [`AgentTaskTransitionError::Conflict`] and writes nothing.
    ///
    /// The edge from the stored state to the committed one must be legal in
    /// [`RunExecutionState::can_transition_to`]; an illegal edge is refused
    /// with `agent_task_illegal_transition` and writes nothing.
    pub fn transition(
        &self,
        run_id: &str,
        expected_revision: u64,
        transition: AgentTaskTransition,
    ) -> std::result::Result<AgentTaskRunRecord, AgentTaskTransitionError> {
        let run_id = sanitize_run_id(run_id);
        let nested = self.lock_is_held();
        let committed = self.with_store_lock(|| {
            self.apply_transition_locked(self.read_record(&run_id)?, expected_revision, transition)
        })?;
        let committed = committed.map_err(AgentTaskTransitionError::Conflict)?;
        if !nested {
            self.project_terminal_record_after_unlock(&committed.run_id)?;
        }
        Ok(committed)
    }

    /// Decide a terminal transition from the current record and commit it at
    /// that record's revision, all under the lifecycle lock.
    ///
    /// `decide` gets the [`SealedWrite`] a typed transition needs to prepare a
    /// sealed-field change. Returning `None` is a successful no-op. A conflict re-reads and
    /// re-decides, which is safe because the decision is re-evaluated against
    /// the fresh record; after [`TRANSITION_RETRY_ATTEMPTS`] the conflict is
    /// surfaced.
    pub(crate) fn transition_when(
        &self,
        run_id: &str,
        mut decide: impl FnMut(&AgentTaskRunRecord, &SealedWrite) -> Option<AgentTaskTransition>,
    ) -> Result<Option<AgentTaskRunRecord>> {
        let run_id = sanitize_run_id(run_id);
        let nested = self.lock_is_held();
        let committed = self.with_store_lock(|| {
            let mut attempts = 0;
            loop {
                let current = self.read_record(&run_id)?;
                let Some(transition) = decide(&current, &SealedWrite(())) else {
                    return Ok(None);
                };
                let revision = current.revision;
                match self.apply_transition_locked(current, revision, transition)? {
                    Ok(committed) => return Ok(Some(committed)),
                    Err(conflict) => {
                        attempts += 1;
                        if attempts >= TRANSITION_RETRY_ATTEMPTS {
                            return Err(AgentTaskTransitionError::Conflict(conflict).into());
                        }
                    }
                }
            }
        })?;
        if let Some(record) = committed.as_ref().filter(|_| !nested) {
            self.project_terminal_record_after_unlock(&record.run_id)?;
        }
        Ok(committed)
    }

    /// Commit a terminal record prepared from a caller-held snapshot, at that
    /// snapshot's revision (#15718).
    ///
    /// A terminal decision another writer committed after the snapshot was
    /// read is never replaced: nothing is written and the stored record is
    /// returned as [`TerminalRecordCommit::Superseded`]. An intervening live
    /// write is rebased over, keeping the last-writer semantics the plain
    /// `write_record` this replaces had for non-terminal fields.
    pub(crate) fn commit_terminal_record(
        &self,
        prepared: &AgentTaskRunRecord,
    ) -> Result<TerminalRecordCommit> {
        self.commit_terminal_record_inner(prepared, None)
    }

    pub(crate) fn commit_cancelled_record(
        &self,
        prepared: &AgentTaskRunRecord,
        cancellation: super::RunCancellation,
    ) -> Result<TerminalRecordCommit> {
        self.commit_terminal_record_inner(prepared, Some(cancellation))
    }

    fn commit_terminal_record_inner(
        &self,
        prepared: &AgentTaskRunRecord,
        cancellation: Option<super::RunCancellation>,
    ) -> Result<TerminalRecordCommit> {
        let committed = self.with_store_lock(|| {
            let mut expected = prepared.revision;
            let mut attempts = 0;
            loop {
                let transition = match &cancellation {
                    Some(cancellation) => AgentTaskTransition::SettleCancellation {
                        prepared: Box::new(prepared.clone()),
                        cancellation: Box::new(cancellation.clone()),
                        aggregate: None,
                        record_transition: true,
                    },
                    None => AgentTaskTransition::CommitRecord {
                        prepared: Box::new(prepared.clone()),
                    },
                };
                match self.apply_transition_locked(
                    self.read_record(&prepared.run_id)?,
                    expected,
                    transition,
                )? {
                    Ok(committed) => return Ok(TerminalRecordCommit::Committed(committed)),
                    Err(conflict) if conflict.actual_state.is_some_and(|s| s.is_terminal()) => {
                        return Ok(TerminalRecordCommit::Superseded(
                            self.read_record(&prepared.run_id)?,
                        ));
                    }
                    Err(conflict) => {
                        attempts += 1;
                        if attempts >= TRANSITION_RETRY_ATTEMPTS {
                            return Err(AgentTaskTransitionError::Conflict(conflict).into());
                        }
                        expected = conflict.actual_revision;
                    }
                }
            }
        })?;
        if let TerminalRecordCommit::Committed(record) = &committed {
            self.project_terminal_record_after_unlock(&record.run_id)?;
        }
        Ok(committed)
    }

    /// Commit a terminal aggregate projection prepared from a caller-held
    /// snapshot, at that snapshot's revision.
    ///
    /// On conflict the projection is rebased onto the stored revision only
    /// while that cannot replace a terminal decision the caller did not see:
    /// the stored run is still live, it is in the terminal state the caller
    /// decided from (a re-projection of later evidence), or it is already in
    /// the state this projection commits (an idempotent retry). A rebase keeps
    /// today's last-writer semantics for the non-terminal fields written in
    /// between. Any other conflict is surfaced and nothing is written.
    pub(crate) fn project_terminal_aggregate(
        &self,
        prepared: &AgentTaskRunRecord,
        decided_from: RunExecutionState,
        aggregate: &AgentTaskAggregate,
    ) -> Result<AgentTaskRunRecord> {
        let committed = self.with_store_lock(|| {
            let mut expected = prepared.revision;
            let mut attempts = 0;
            loop {
                let transition = AgentTaskTransition::ProjectAggregate {
                    prepared: Box::new(prepared.clone()),
                    aggregate: Box::new(aggregate.clone()),
                };
                match self.apply_transition_locked(
                    self.read_record(&prepared.run_id)?,
                    expected,
                    transition,
                )? {
                    Ok(committed) => return Ok(committed),
                    Err(conflict) => {
                        attempts += 1;
                        let rebase = match conflict.actual_state {
                            Some(state) if state.is_terminal() => {
                                state == decided_from || state == prepared.state()
                            }
                            _ => true,
                        };
                        if !rebase || attempts >= TRANSITION_RETRY_ATTEMPTS {
                            return Err(AgentTaskTransitionError::Conflict(conflict).into());
                        }
                        expected = conflict.actual_revision;
                    }
                }
            }
        })?;
        self.project_terminal_record_after_unlock(&committed.run_id)?;
        Ok(committed)
    }

    fn apply_transition_locked(
        &self,
        stored: AgentTaskRunRecord,
        expected_revision: u64,
        transition: AgentTaskTransition,
    ) -> Result<std::result::Result<AgentTaskRunRecord, AgentTaskTransitionConflict>> {
        let name = transition.name();
        let event = transition.records_event().then_some(name);
        let run_id = stored.run_id.clone();
        let conflict = |actual_revision, actual_state| AgentTaskTransitionConflict {
            run_id: run_id.clone(),
            expected_revision,
            actual_revision,
            actual_state,
            transition: name,
        };
        if stored.revision != expected_revision {
            return Ok(Err(conflict(stored.revision, Some(stored.state()))));
        }
        let from = stored.state();
        let stored_aggregate = read_mirrored_aggregate_in_store(self, &run_id)?;
        let (next, aggregate) = transition.apply(stored, stored_aggregate, &SealedWrite(()))?;
        let guard = RecordWriteGuard {
            expected_revision,
            from,
            transition: event,
            typed_transition: true,
        };
        match write_record_guarded(
            self,
            &next,
            aggregate,
            true,
            true,
            RecordWriteFence::Revision(&guard),
        )? {
            GuardedRecordWrite::Conflict {
                actual_revision,
                actual_state,
            } => Ok(Err(conflict(actual_revision, actual_state))),
            GuardedRecordWrite::Committed(committed) => Ok(Ok(committed)),
        }
    }

    /// Complete terminal projection after the record lock has been released:
    /// receipt first, then the workspace owner lease.
    /// A detached Lab handoff returns before the runner executes the agent, so
    /// no controller timer encloses the remote run. Its window — runner
    /// acceptance to the terminal result — is recorded once here (#19716).
    fn record_remote_run_span(&self, record: &AgentTaskRunRecord) {
        let Some(accepted_at) = record
            .lab_handoff()
            .filter(|_| record.state().is_terminal())
            .filter(|_| super::CookRunState::accepted_lab_handoff(record))
            .and_then(|handoff| handoff.accepted_at.as_deref())
        else {
            return;
        };
        let failed = record.state() != RunExecutionState::Succeeded;
        let result = self.open_observation_initialized().and_then(|store| {
            store.finish_run_phase(&record.run_id, "stage.lab.remote_run", accepted_at, failed)
        });
        if let Err(error) = result {
            homeboy_core::log_status!("observe", "phase timing persistence failed: {}", error);
        }
    }

    pub(crate) fn project_terminal_record_after_unlock(&self, run_id: &str) -> Result<()> {
        // Terminal projection reads back the row this same commit just wrote,
        // self-healing its own resource projection if missing.
        let record = self.read_record(run_id)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if record.state().is_terminal() {
            super::run_processes::release(&record.run_id);
        }
        self.record_remote_run_span(&record);
        self.workspace_terminal_authority_store()
            .persist_terminal_from_record(&record)
            .and_then(|_| {
                super::workspace_claims::release_terminal_record_workspace_owner_in_store(
                    &homeboy_core::workspace_claim::WorkspaceClaimStore::in_data_root(
                        &self.data_root(),
                    ),
                    &record,
                )
            })
    }

    #[cfg(any(test, feature = "test-support"))]
    fn write_record_with_aggregate(
        &self,
        record: &AgentTaskRunRecord,
        aggregate: Option<AgentTaskAggregate>,
    ) -> Result<AgentTaskRunRecord> {
        let mut record = record.clone();
        super::workspace_claims::renew_record_workspace_owner_in_store(
            &homeboy_core::workspace_claim::WorkspaceClaimStore::in_data_root(&self.data_root()),
            &mut record,
        )?;
        let committed = self.with_store_lock(|| {
            write_record_with_aggregate_without_workspace_authority(self, &record, aggregate)
        })?;
        self.project_terminal_record_after_unlock(&committed.run_id)?;
        Ok(committed)
    }
}

/// A decoded lifecycle record with the exact observation keyset that produced
/// it. Filtered discovery must retain this boundary rather than reconstructing
/// it from record fields, which are not the observation ordering contract.
pub(crate) struct AgentTaskRecordPageRecord {
    pub record: AgentTaskRunRecord,
    pub cursor: ObservationRunCursor,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Observation-store opens on this thread, so a test can prove how many
    /// durable store reads a surface performs (#19789).
    static OBSERVATION_OPENS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Rows this thread decoded through [`records_with_health`], so a test can
    /// prove a sweep reads only its candidates (#20407).
    static RECORDS_DECODED: Cell<usize> = const { Cell::new(0) };
}

/// Rows `operation` decoded through [`records_with_health`] on this thread.
#[cfg(test)]
pub(crate) fn records_decoded_during_for_test(operation: impl FnOnce()) -> usize {
    let before = RECORDS_DECODED.with(Cell::get);
    operation();
    RECORDS_DECODED.with(Cell::get) - before
}

fn count_observation_open() {
    #[cfg(any(test, feature = "test-support"))]
    OBSERVATION_OPENS.with(|opens| opens.set(opens.get() + 1));
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// [`AgentTaskLifecycleStore::read_record`] calls on this thread, per run,
    /// so a test can prove a read path loads each record once (#20473).
    static RECORD_READS: std::cell::RefCell<std::collections::HashMap<String, usize>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn count_record_read(run_id: &str) {
    #[cfg(any(test, feature = "test-support"))]
    RECORD_READS.with(|reads| *reads.borrow_mut().entry(run_id.to_string()).or_default() += 1);
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = run_id;
}

/// [`AgentTaskLifecycleStore::read_record`] calls of `run_id` this thread has
/// performed.
#[cfg(any(test, feature = "test-support"))]
pub fn record_reads_for_test(run_id: &str) -> usize {
    RECORD_READS.with(|reads| reads.borrow().get(run_id).copied().unwrap_or_default())
}

/// Observation-store opens this thread has performed through any
/// [`AgentTaskLifecycleStore`].
#[cfg(any(test, feature = "test-support"))]
pub fn observation_opens_for_test() -> usize {
    OBSERVATION_OPENS.with(Cell::get)
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// One-shot write failure owned by the test thread that armed it. A global
    /// atomic let unrelated parallel tests consume each other's fault (#11897).
    static FAIL_NEXT_RECORD_WRITE: Cell<bool> = const { Cell::new(false) };
}

/// A crashed notifier cannot release its provisional claim. A bounded lease
/// keeps that crash window from permanently suppressing a detached resume.
const COOK_NOTIFICATION_CLAIM_LEASE: Duration = Duration::from_secs(5 * 60);

pub(super) fn write_plan_in_store(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    plan: &AgentTaskPlan,
) -> Result<PathBuf> {
    store.with_store_lock(|| {
        validate_execution_budget(plan)?;
        validate_managed_services(plan)?;
        let path = store.controller_plan_path(run_id);
        write_private_json(&path, plan)?;
        Ok(path)
    })
}

pub(super) fn read_plan_path(path: &str) -> Result<AgentTaskPlan> {
    let plan = read_json(&PathBuf::from(path))?;
    validate_execution_budget(&plan)?;
    validate_managed_services(&plan)?;
    Ok(plan)
}

fn validate_execution_budget(plan: &AgentTaskPlan) -> Result<()> {
    match plan.options.execution_budget.version {
        crate::agent_task_scheduler::AgentTaskExecutionBudget::VERSION => Ok(()),
        version => Err(Error::validation_invalid_argument(
            "execution_budget.version",
            format!(
                "unsupported agent-task execution budget version {version}; this Homeboy build supports version {}",
                crate::agent_task_scheduler::AgentTaskExecutionBudget::VERSION
            ),
            Some(version.to_string()),
            None,
        )),
    }
}

fn validate_managed_services(plan: &AgentTaskPlan) -> Result<()> {
    plan.validate_managed_services().map_err(|message| {
        Error::validation_invalid_argument("services.cleanup_deadline_ms", message, None, None)
    })
}

#[cfg(test)]
pub(super) fn write_aggregate(run_id: &str, aggregate: &AgentTaskAggregate) -> Result<()> {
    AgentTaskLifecycleStore::from_environment()?.write_aggregate(run_id, aggregate)
}

pub(super) fn read_aggregate(run_id: &str) -> Result<AgentTaskAggregate> {
    AgentTaskLifecycleStore::from_environment()?.read_aggregate(run_id)
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn fail_next_record_write_for_test() {
    FAIL_NEXT_RECORD_WRITE.set(true);
}

#[cfg(any(test, feature = "test-support"))]
fn write_record_with_aggregate_without_workspace_authority(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    aggregate: Option<AgentTaskAggregate>,
) -> Result<AgentTaskRunRecord> {
    match write_record_guarded(
        lifecycle_store,
        record,
        aggregate,
        true,
        true,
        RecordWriteFence::Unfenced,
    )? {
        GuardedRecordWrite::Committed(committed) => Ok(committed),
        GuardedRecordWrite::Conflict { .. } => Err(Error::internal_unexpected(format!(
            "unfenced agent-task record write reported a revision conflict: {}",
            record.run_id
        ))),
    }
}

const RECEIPT_CONFLICT: &str = "the run already records a different value";

/// Fill an empty delivery receipt. Returns whether the record changed; a
/// different recorded value is a conflict.
fn record_once<T: Clone + PartialEq>(
    record: &mut AgentTaskRunRecord,
    slot: impl FnOnce(&mut AgentTaskRunRecord) -> &mut Option<T>,
    receipt: &T,
    conflict: &mut Option<&'static str>,
) -> bool {
    let slot = slot(record);
    if let Some(recorded) = slot {
        *conflict = (recorded != receipt).then_some(RECEIPT_CONFLICT);
        return false;
    }
    *slot = Some(receipt.clone());
    record.updated_at = Some(super::now_timestamp());
    true
}

fn refuse_receipt_conflict(field: &str, run_id: &str, conflict: Option<&str>) -> Result<()> {
    conflict.map_or(Ok(()), |conflict| {
        Err(Error::validation_invalid_argument(
            field,
            conflict,
            Some(run_id.to_string()),
            None,
        ))
    })
}

/// SQLite JSON path of [`AgentTaskRunRecord::revision`] inside the run row.
const RUN_REVISION_JSON_PATH: &str = "$.agent_task_run.revision";

/// The compare-and-swap half of every production record write (#15718).
pub(super) struct RecordWriteGuard {
    /// Commit only while the stored revision still equals this value.
    pub expected_revision: u64,
    /// Run state the transition was decided from, recorded on its event.
    pub from: RunExecutionState,
    /// Stable name of a typed transition, recorded as a `run.transitioned`
    /// event. `None` for an annotation, which records no transition.
    pub transition: Option<&'static str>,
    typed_transition: bool,
}

impl RecordWriteGuard {
    /// Fence a write at the revision `record` was read at, without recording
    /// a transition event.
    pub(super) fn annotation(record: &AgentTaskRunRecord) -> Self {
        Self {
            expected_revision: record.revision,
            from: record.state(),
            transition: None,
            typed_transition: false,
        }
    }
}

/// How a record write is fenced against the stored revision.
pub(super) enum RecordWriteFence<'a> {
    /// Compare-and-swap: every production write.
    Revision(&'a RecordWriteGuard),
    /// Unconditional replacement. Exists only for test fixtures, so no
    /// production writer can commit a snapshot without a revision check.
    #[cfg(any(test, feature = "test-support"))]
    Unfenced,
}

impl RecordWriteFence<'_> {
    fn guard(&self) -> Option<&RecordWriteGuard> {
        match self {
            Self::Revision(guard) => Some(guard),
            #[cfg(any(test, feature = "test-support"))]
            Self::Unfenced => None,
        }
    }
}

/// Outcome of a guarded record write.
pub(super) enum GuardedRecordWrite {
    Committed(AgentTaskRunRecord),
    /// The stored revision moved; nothing was written.
    Conflict {
        actual_revision: u64,
        actual_state: Option<RunExecutionState>,
    },
}

fn stored_run_revision(metadata_json: &Value) -> u64 {
    metadata_json
        .pointer("/agent_task_run/revision")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// A fenced write whose conflict is surfaced as an `Error` carrying
/// `agent_task_transition_conflict`. Nothing is written on conflict.
fn write_record_fenced(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    aggregate: Option<AgentTaskAggregate>,
    preserve_terminal: bool,
    emit_events: bool,
    guard: RecordWriteGuard,
) -> Result<AgentTaskRunRecord> {
    match write_record_guarded(
        lifecycle_store,
        record,
        aggregate,
        preserve_terminal,
        emit_events,
        RecordWriteFence::Revision(&guard),
    )? {
        GuardedRecordWrite::Committed(committed) => Ok(committed),
        GuardedRecordWrite::Conflict {
            actual_revision,
            actual_state,
        } => Err(
            AgentTaskTransitionError::Conflict(AgentTaskTransitionConflict {
                run_id: record.run_id.clone(),
                expected_revision: guard.expected_revision,
                actual_revision,
                actual_state,
                transition: guard.transition.unwrap_or("annotate"),
            })
            .into(),
        ),
    }
}

/// This process's claim on the exact step that authorized it.
fn execution_step_process(intent_id: &str) -> Result<ExecutionStepProcess> {
    let pid = std::process::id();
    Ok(ExecutionStepProcess {
        intent_id: intent_id.into(),
        job_id: std::env::var(homeboy_core::daemon::step_job::STEP_JOB_ID_ENV).ok(),
        pid,
        process_start_identity: homeboy_core::process::process_start_identity(pid)
            .map_err(Error::internal_unexpected)?,
    })
}

/// A record write validated and projected against the stored row, ready to
/// commit.
struct PreparedRecordWrite {
    store: ObservationStore,
    record: AgentTaskRunRecord,
    projected: RunRecord,
    events: Vec<homeboy_core::observation::PreparedControlPlaneEventAppend>,
    execution_intent: Option<homeboy_core::observation::WorkIntent>,
    stored_state: Option<RunExecutionState>,
    stored_revision: u64,
    increment: bool,
}

/// Validates a record write against the stored row and projects the row,
/// events, and intents it commits. A stale fence breaks with the conflict.
fn prepare_record_write(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    aggregate: Option<AgentTaskAggregate>,
    preserve_terminal: bool,
    emit_events: bool,
    guard: Option<&RecordWriteGuard>,
) -> Result<ControlFlow<GuardedRecordWrite, PreparedRecordWrite>> {
    super::cancellation::validate_cancellation_invariant(record)?;
    #[cfg(any(test, feature = "test-support"))]
    if FAIL_NEXT_RECORD_WRITE.replace(false) {
        return Err(Error::internal_io(
            "injected lifecycle record persistence failure",
            Some(record.run_id.clone()),
        ));
    }
    let store = lifecycle_store.open_observation_initialized()?;
    let existing = store.get_run(&record.run_id)?;
    let homeboy_version = existing
        .as_ref()
        .map(|run| run.homeboy_version.clone())
        .unwrap_or_else(|| Some(build_identity::current().version));
    let existing_metadata = existing
        .map(|run| run.metadata_json)
        .unwrap_or_else(|| json!({}));
    let stored_revision = stored_run_revision(&existing_metadata);
    let stored_state = existing_metadata
        .pointer("/agent_task_run/state")
        .cloned()
        .and_then(|state| serde_json::from_value::<RunExecutionState>(state).ok());
    if let Some(guard) = guard {
        if guard.expected_revision != stored_revision {
            return Ok(ControlFlow::Break(GuardedRecordWrite::Conflict {
                actual_revision: stored_revision,
                actual_state: stored_state,
            }));
        }
    }
    // The run state graph is enforced here, against the record the fenced
    // write was decided from, so no prepared record or mutation closure can
    // commit an edge it does not name (#15718). Only a test fixture writes
    // unfenced, and it seeds a state rather than taking an edge.
    if let (Some(guard), Some(from)) = (guard, stored_state) {
        if !from.can_transition_to(record.state()) {
            return Err(super::terminal_transition::illegal_state_transition(
                &record.run_id,
                from,
                record.state(),
                guard.transition.unwrap_or("annotate"),
                &format!(
                    "agent-task run `{}` cannot move from {from:?} to {:?}; nothing was written",
                    record.run_id,
                    record.state()
                ),
            ));
        }
    }
    let mut record = record.clone();
    let execution_intent = record.take_pending_execution_intent(&SealedWrite(()));
    if let Some(intent) = &execution_intent {
        intent.validate(&record.run_id)?;
        let execution = crate::agent_task_service::ExecutionStepIntent::parse(&intent.payload)?;
        if intent.kind != crate::agent_task_service::EXECUTION_STEP_KIND
            || intent.version != 1
            || intent.id != execution.intent_id
            || !execution.authorizes(&record)
        {
            return Err(Error::validation_invalid_argument(
                "execution_intent",
                "execution draft does not authorize its lifecycle record",
                None,
                None,
            ));
        }
    }
    // The store owns the revision: whatever the caller carried, the committed
    // row is one past the stored one. SQL repeats the bump atomically.
    record.revision = stored_revision + 1;
    let stored_record = existing_metadata
        .get("agent_task_run")
        .cloned()
        .map(serde_json::from_value::<AgentTaskRunRecord>)
        .transpose()
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    // Whole-record annotation and import writes cannot replace sealed promotion state.
    if guard.is_some_and(|guard| !guard.typed_transition) {
        record.keep_promotion_state_from(&SealedWrite(()), stored_record.as_ref());
    }
    // Steer receipts are append-only, including across plan materialization
    // and runner projections that replace attempt metadata.
    if let Some(stored) = &stored_record {
        let mut receipts = stored.steers.clone();
        for receipt in std::mem::take(&mut record.steers) {
            if !receipts.iter().any(|old| old["id"] == receipt["id"]) {
                receipts.push(receipt);
            }
        }
        record.steers = receipts;
    }
    // Unfenced test fixtures seed a state, rather than taking an edge.
    super::cook_run_state::transition_record(
        &record,
        stored_record.as_ref().filter(|_| guard.is_some()),
    )?;
    if let Some(owner) =
        existing_metadata.pointer("/agent_task_run/metadata/client_context/caller_context")
    {
        if let Some(incoming) = record.metadata.pointer("/client_context/caller_context") {
            if incoming != owner {
                return Err(Error::validation_invalid_argument(
                    "caller_context",
                    "A durable task's original caller ownership cannot be reassigned",
                    Some(record.run_id.clone()),
                    None,
                ));
            }
        }
        if record.metadata["client_context"].is_null() {
            record.metadata["client_context"] = json!({});
        }
        record.metadata["client_context"]["caller_context"] = owner.clone();
    }
    if let Some(requester) =
        existing_metadata.pointer("/agent_task_run/metadata/client_context/requester")
    {
        if record.metadata["client_context"].is_null() {
            record.metadata["client_context"] = json!({});
        }
        record.metadata["client_context"]["requester"] = requester.clone();
    }
    let run = homeboy_control_plane_contract::RunId::new(&record.run_id).map_err(|error| {
        Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(record.run_id.clone()),
            None,
        )
    })?;
    let receipts = store
        .control_plane_event_receipt_digests(&run)?
        .into_iter()
        .collect();
    let ledger = store.control_plane_event_stream(&run)?.unwrap_or_default();
    let mut events = if emit_events {
        super::durable_progress::prepared_progress_events(&record, aggregate.as_ref())?
    } else {
        Vec::new()
    };
    if emit_events {
        events.extend(super::durable_progress::prepared_unreceipted_action_events(
            &record, &store, &receipts, &ledger,
        )?);
    }
    let transition = guard.and_then(|guard| guard.transition.map(|name| (guard.from, name)));
    if let Some((from, name)) = transition {
        // The transition is the cause; the progress events it produces follow
        // it, so a run's log still ends on its state event rather than on the
        // audit record.
        events.insert(
            0,
            super::durable_progress::prepared_transition_event(&record, from, name)?,
        );
    }
    let stored_snapshot = transition.is_none().then(|| existing_metadata.clone());
    let mut metadata_json =
        merge_observation_metadata(existing_metadata, observation_metadata(&record, aggregate)?);
    if !preserve_terminal {
        metadata_json["agent_task_aggregate"] = Value::Null;
    }
    let status = run_status(record.state()).to_string();
    let finished_at = terminal_finished_at(&record);
    if status == RunStatus::Running.as_str() {
        // A live owner write supersedes any stale verdict another process
        // stamped on the row; a `running` row cannot carry one (#15978).
        if let Some(object) = metadata_json.as_object_mut() {
            object.remove("homeboy_reconciled");
        }
    }
    if let Some(cook_id) = record
        .cook_id()
        .filter(|cook_id| !cook_id.is_empty() && *cook_id != record.run_id)
    {
        metadata_json["parent_run_id"] = json!(cook_id);
    }
    // The revision versions the run snapshot. A rewrite that leaves it
    // identical (an idempotent replay, or a write that only refreshes the
    // mirrored aggregate or row projection) cannot invalidate a decision made
    // from that snapshot, so it keeps the stored revision.
    let mut increment = true;
    if let Some(stored_snapshot) = stored_snapshot {
        let mut candidate = metadata_json["agent_task_run"].clone();
        match stored_snapshot.pointer("/agent_task_run/revision") {
            Some(revision) => candidate["revision"] = revision.clone(),
            None => {
                if let Some(run) = candidate.as_object_mut() {
                    run.remove("revision");
                }
            }
        }
        if stored_snapshot.get("agent_task_run") == Some(&candidate) {
            metadata_json["agent_task_run"] = candidate;
            record.revision = stored_revision;
            increment = false;
        }
    }
    let projected = RunRecord {
        id: record.run_id.clone(),
        kind: "agent-task".to_string(),
        component_id: plan_id_component(&record),
        started_at: record.submitted_at.clone(),
        finished_at,
        status,
        command: Some("homeboy agent-task".to_string()),
        cwd: None,
        homeboy_version,
        git_sha: None,
        rig_id: None,
        metadata_json,
    };
    let record = normalize_decoded_record(&projected, record)?;
    Ok(ControlFlow::Continue(PreparedRecordWrite {
        store,
        record,
        projected,
        events,
        execution_intent,
        stored_state,
        stored_revision,
        increment,
    }))
}

/// The single lifecycle write path. Every write bumps the run-level revision
/// in the same statement as the row replacement. A [`RecordWriteFence::Revision`]
/// makes it a compare-and-swap, and a typed transition additionally appends a
/// `run.transitioned` event in the same transaction (#15718).
pub(super) fn write_record_guarded(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    aggregate: Option<AgentTaskAggregate>,
    preserve_terminal: bool,
    emit_events: bool,
    fence: RecordWriteFence<'_>,
) -> Result<GuardedRecordWrite> {
    let guard = fence.guard();
    // Preparation runs in its own stack frame, so its temporaries are not
    // held under the resource projection, which re-enters Cook state.
    let PreparedRecordWrite {
        store,
        record,
        projected,
        events,
        execution_intent,
        stored_state,
        stored_revision,
        increment,
    } = match prepare_record_write(
        lifecycle_store,
        record,
        aggregate,
        preserve_terminal,
        emit_events,
        guard,
    )? {
        ControlFlow::Break(conflict) => return Ok(conflict),
        ControlFlow::Continue(prepared) => prepared,
    };
    let resource_projection = agent_task_record_write_projection(&store, &record)?;
    let mission = crate::agent_task_lifecycle::canonical_mission(&record)?;
    let mut intents = work_intents_for_record(&record)?;
    intents.extend(execution_intent);
    let applied = store.upsert_imported_run_with_events_intents_and_revision(
        &projected,
        // A rearm resets both the stored record and its observation status.
        preserve_terminal
            && !(record.state() == RunExecutionState::Queued
                && stored_state.is_some_and(RunExecutionState::is_terminal)),
        mission.as_ref().map(|mission| mission.as_str()),
        Some(&resource_projection),
        &events,
        &intents,
        Some(RunMetadataRevision {
            path: RUN_REVISION_JSON_PATH,
            // An unchanged rewrite must not regress a revision a writer
            // outside the lock committed in between; it is skipped instead.
            expected: match guard {
                Some(guard) => Some(guard.expected_revision),
                None if !increment => Some(stored_revision),
                None => None,
            },
            increment,
        }),
    )?;
    let committed = store.get_run(&record.run_id)?.ok_or_else(|| {
        Error::internal_unexpected(format!(
            "committed agent-task run record is unavailable: {}",
            record.run_id
        ))
    })?;
    if !applied {
        let committed_revision = stored_run_revision(&committed.metadata_json);
        if committed_revision != stored_revision {
            if guard.is_some() {
                // Another writer committed between our read and the statement.
                return Ok(GuardedRecordWrite::Conflict {
                    actual_revision: committed_revision,
                    actual_state: committed
                        .metadata_json
                        .pointer("/agent_task_run/state")
                        .cloned()
                        .and_then(|state| serde_json::from_value(state).ok()),
                });
            }
            // An unchanged unfenced rewrite yields to the newer revision.
        } else {
            // The revision did not move, so the terminal-row guard refused
            // this write. Over a row the lifecycle itself finished, that is a
            // late live write losing to a final record, and the stored record
            // is the answer. Over any other row the refusal would drop a live
            // owner's write while reporting it committed (#15978), so it is an
            // error rather than a silent success.
            let stored_state = committed
                .metadata_json
                .pointer("/agent_task_run/state")
                .cloned()
                .and_then(|state| serde_json::from_value::<RunExecutionState>(state).ok());
            if !stored_state.is_some_and(RunExecutionState::is_terminal) {
                return Err(Error::internal_unexpected(format!(
                    "agent-task record write refused by the terminal-row guard: run {} is stored as `{}` over a non-terminal typed record and the refused write projected `{}`",
                    record.run_id, committed.status, projected.status,
                )));
            }
        }
    }
    snapshot_from_run(&resolve_run_payloads(&store, committed)?).map(GuardedRecordWrite::Committed)
}

fn work_intents_for_record(
    record: &AgentTaskRunRecord,
) -> Result<Vec<homeboy_core::observation::WorkIntent>> {
    let mut intents = Vec::new();
    if let Some(intent) = crate::agent_task_service::cook_ship_intent(record) {
        intents.push(intent);
    }
    let Some(super::CookContinuationWork {
        cook_id,
        stage: super::CookContinuationStage::Pending { .. },
        generation,
        ..
    }) = record.cook_continuation_work()
    else {
        return Ok(intents);
    };
    intents.push(homeboy_core::observation::WorkIntent {
        id: format!("terminal-cook:{cook_id}:{}:{generation}", record.run_id),
        run_id: record.run_id.clone(),
        kind: "terminal-cook-continuation".to_string(),
        version: 1,
        retry: None,
        payload: json!({
            "schema": "homeboy/terminal-cook-continuation-request/v1",
            "cook_id": cook_id,
            "run_id": record.run_id,
            "generation": generation,
        }),
    });
    Ok(intents)
}
/// Rebuild one record's projection without disturbing Cook alias ownership.
///
/// An ordinary record write knows its own lifecycle state but nothing about
/// which attempt currently owns the Cook alias. Recomputing the projection from
/// the record alone would therefore publish an empty alias set and silently
/// retract an alias that [`AgentTaskLifecycleStore::write_cook_index_attempt_locked`] owns, so
/// the current alias and Cook index carry forward unchanged.
fn agent_task_record_write_projection(
    observations: &ObservationStore,
    record: &AgentTaskRunRecord,
) -> Result<ControlPlaneResourceProjection> {
    let mut projection = agent_task_resource_projection(record, None);
    if let Some(existing) =
        observations.control_plane_resource_projection_exact("agent_task_run", &record.run_id)?
    {
        projection.aliases = existing.aliases;
        if let Some(cook_index) = existing.provenance.get("cook_index") {
            projection.provenance["cook_index"] = cook_index.clone();
        }
    }
    Ok(projection)
}

/// Agent-task owns the interpretation of this generic authority payload. The
/// observation store atomically persists it beside the run projection so action
/// admission can never observe a lifecycle version from another write.
fn agent_task_resource_projection(
    record: &AgentTaskRunRecord,
    cook_index: Option<&AgentTaskCookIndex>,
) -> ControlPlaneResourceProjection {
    // Canonical resource IDs resolve directly and must not also occupy the
    // movable alias namespace used by Cook's latest-attempt pointer.
    let mut aliases = Vec::new();
    let cook_id = record
        .cook_id()
        .or_else(|| cook_index.map(|index| index.cook_id.as_str()));
    if let Some(cook_id) = cook_id {
        // Alias ownership is the SQLite projection committed with the lifecycle
        // record; the filesystem index is derived from it.
        if let Some(index) = cook_index {
            if index.latest_run_id == record.run_id && cook_id != record.run_id {
                aliases.push(cook_id.to_string());
            }
        }
    }
    ControlPlaneResourceProjection {
        resource_type: "agent_task_run".to_string(),
        resource_id: record.run_id.clone(),
        version: record
            .updated_at
            .clone()
            .unwrap_or_else(|| record.submitted_at.clone()),
        // Execution state is read from the attempt's lifecycle record, never
        // copied into the resource row.
        state: "unknown".to_string(),
        aliases,
        // Action eligibility is derived from the live record at read and
        // admission time; a copy computed at write time would be stale.
        eligibility: json!({}),
        provenance: json!({
            "source": "agent_task_lifecycle",
            "record_schema": record.schema,
            "persisted_data_window": "sqlite-canonical-cook-index/v1",
            // The complete index rematerializes the compatibility file after a
            // crash or write failure; it is never read as lifecycle authority.
            "cook_index": cook_index,
        }),
    }
}

pub(super) fn read_record(run_id: &str) -> Result<AgentTaskRunRecord> {
    AgentTaskLifecycleStore::from_environment()?.read_record(run_id)
}

/// Read one durable record under the observation store's read-only busy budget.
/// Inspection does not initialize the store or run startup artifact maintenance.
pub(super) fn read_record_bounded(run_id: &str) -> Result<AgentTaskRunRecord> {
    AgentTaskLifecycleStore::from_environment()?.read_record_bounded(run_id)
}

/// Bypass typed record validation solely to seed corruption-recovery fixtures.
/// Production writes use `mutate_record` or a typed transition; normal test
/// rewrites use `write_record`.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn inject_raw_record_metadata_for_corruption_test(
    run_id: &str,
    inject: impl FnOnce(&mut Value),
) -> Result<()> {
    let store = ObservationStore::open_initialized_for_lifecycle()?;
    let mut run = store.get_run(run_id)?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "run_id",
            format!("agent-task run record not found: {run_id}"),
            Some(run_id.to_string()),
            None,
        )
    })?;
    inject(&mut run.metadata_json);
    store.upsert_imported_run(&run)
}

/// Commit one complete Cook index: its canonical SQLite projection and the
/// alias it owns. There is no filesystem copy.
///
/// Callers hand over the whole index rather than a set of attempt fields, so a
/// mutation to any other field — a cancellation fence above all — is persisted
/// instead of being silently dropped by a rebuild from storage.
pub(super) fn persist_cook_index_in_store(
    store: &AgentTaskLifecycleStore,
    index: &AgentTaskCookIndex,
) -> Result<()> {
    let cook_id = sanitize_run_id(&index.cook_id);
    // Publishing an alias is an index operation, not a record read: a root may
    // legitimately index an attempt whose lifecycle record it does not hold.
    let latest_projection = match store.read_record(&index.latest_run_id) {
        Ok(latest) => agent_task_resource_projection(&latest, Some(index)),
        Err(error) if error.code == ErrorCode::ValidationInvalidArgument => {
            ControlPlaneResourceProjection {
                resource_type: "agent_task_run".to_string(),
                resource_id: index.latest_run_id.clone(),
                version: index
                    .attempts
                    .last()
                    .map(|entry| entry.recorded_at.clone())
                    .unwrap_or_default(),
                state: "unknown".to_string(),
                aliases: vec![cook_id.clone()],
                eligibility: json!({}),
                provenance: json!({
                    "source": "agent_task_lifecycle_cook_index",
                    "cook_index": index,
                }),
            }
        }
        Err(error) => return Err(error),
    };
    let observations = store.open_observation_initialized()?;
    let previous = observations.control_plane_resource_projection("agent_task_run", &cook_id)?;
    let mut projections = Vec::new();
    if let Some(previous) = previous.filter(|previous| previous.resource_id != index.latest_run_id)
    {
        let previous_record = store.read_record(&previous.resource_id)?;
        // The superseded attempt surrenders both the alias and the index. Only
        // the current alias owner may carry the Cook index, because a reader
        // that resolves this record must not find an index naming a different
        // owner.
        projections.push(agent_task_resource_projection(&previous_record, None));
    }
    projections.push(latest_projection);
    observations.replace_control_plane_resource_projections(&projections)
}

#[cfg(test)]
pub(super) fn write_cook_index_for_test(index: &AgentTaskCookIndex) -> Result<()> {
    let cook_id = sanitize_run_id(&index.cook_id);
    // SQLite owns Cook alias resolution, so seeding a fixture index has to
    // publish the canonical projection rather than only its derived file.
    // Fixture attempts have no lifecycle records, so the alias owner is
    // declared directly instead of being rebuilt from one.
    AgentTaskLifecycleStore::from_environment()?
        .open_observation_initialized()?
        .upsert_control_plane_resource_projection(&ControlPlaneResourceProjection {
            resource_type: "agent_task_run".to_string(),
            resource_id: index.latest_run_id.clone(),
            version: index
                .attempts
                .last()
                .map(|attempt| attempt.recorded_at.clone())
                .unwrap_or_else(|| "fixture".to_string()),
            state: "unknown".to_string(),
            aliases: vec![cook_id.clone()],
            eligibility: json!({}),
            provenance: json!({
                "source": "agent_task_lifecycle_test_fixture",
                "cook_index": index,
            }),
        })
}

pub(super) fn read_cook_index(cook_id: &str) -> Result<AgentTaskCookIndex> {
    AgentTaskLifecycleStore::from_environment()?.read_cook_index(cook_id)
}

pub(super) fn projected_cook_index_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<Option<AgentTaskCookIndex>> {
    cook_index_from_observations(&store.open_observation_without_repair()?, cook_id)
}

/// Resolve an exact Cook alias using an already-open observation store.
pub fn cook_index_from_observations(
    store: &ObservationStore,
    cook_id: &str,
) -> Result<Option<AgentTaskCookIndex>> {
    let Some(projection) = store.control_plane_resource_projection("agent_task_run", cook_id)?
    else {
        return Ok(None);
    };
    let Some(value) = projection.provenance.get("cook_index") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let index = serde_json::from_value::<AgentTaskCookIndex>(value.clone())
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    // Resolving an attempt id reaches that attempt's own projection, which
    // carries the index it owns for a different alias. That is an ordinary
    // "this id is not a Cook alias" answer, not a corrupt projection.
    if index.cook_id != cook_id {
        return Ok(None);
    }
    if index.latest_run_id != projection.resource_id {
        return Err(Error::internal_unexpected(
            "control-plane Cook-index projection does not match its alias owner",
        ));
    }
    Ok(Some(index))
}

/// Read a run's execution state, and whether it has an aggregate, using an
/// already-open observation store. The state lives in the record's typed
/// lifecycle fields, which content-addressing leaves inline, so SQLite extracts
/// it without decoding the record. Polled on every daemon health refresh for
/// each active job. A row whose state is not readable that way is decoded, so
/// it still reads correctly or reports why it cannot.
pub(crate) fn run_state_from_observations(
    store: &ObservationStore,
    run_id: &str,
) -> Result<(RunExecutionState, bool)> {
    let not_found = || {
        Error::validation_invalid_argument(
            "run_id",
            format!("agent-task run record not found: {run_id}"),
            Some(run_id.to_string()),
            None,
        )
    };
    let row = store.agent_task_run_state(run_id)?.ok_or_else(not_found)?;
    if row.schema.as_deref() == Some(super::records::schemas::RUN) {
        if let Some(state) = row.state {
            let state = serde_json::from_value(Value::String(state))
                .map_err(|error| Error::internal_json(error.to_string(), None))?;
            return Ok((state, row.has_aggregate));
        }
    }
    let run = store.get_run(run_id)?.ok_or_else(not_found)?;
    Ok((stored_snapshot(store, run)?.state(), row.has_aggregate))
}

/// Claim within one explicitly rooted store. `cook_dir` as a free
/// function is `AgentTaskLifecycleStore::from_environment()?`, so the store's own method is used here: the
/// claim marker is a bare filesystem create with no record read in front of it,
/// and an ambient reach would land the marker in another home without failing.
fn continuation_failed_notification_event(run_id: &str) -> String {
    format!(
        "notification-continuation-failed-{}",
        sanitize_run_id(run_id)
    )
}

fn claim_cook_notification_event_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    event: &str,
    marker: &Value,
) -> Result<bool> {
    let delivered_path = store
        .cook_dir(&sanitize_run_id(cook_id))
        .join(format!("{event}.json"));
    if delivered_path.exists() {
        return Ok(false);
    }
    let path = delivered_path.with_file_name(format!("{event}-claim.json"));
    if path.exists() {
        let stale = fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .and_then(|modified| modified.elapsed().map_err(std::io::Error::other))
            .map(|age| age >= COOK_NOTIFICATION_CLAIM_LEASE)
            // An unreadable claim is not proof of delivery; leave it eligible
            // for the normal create-new race rather than making it permanent.
            .unwrap_or(true);
        if !stale {
            return Ok(false);
        }
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::internal_io(
                    error.to_string(),
                    Some(path.display().to_string()),
                ));
            }
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            Error::internal_io(error.to_string(), Some(parent.display().to_string()))
        })?;
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write;
            let bytes = serde_json::to_vec(marker).map_err(|error| {
                Error::internal_json(error.to_string(), Some(path.display().to_string()))
            })?;
            file.write_all(&bytes).map_err(|error| {
                Error::internal_io(error.to_string(), Some(path.display().to_string()))
            })?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(Error::internal_io(
            error.to_string(),
            Some(path.display().to_string()),
        )),
    }
}

fn confirm_cook_notification_event_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    event: &str,
    marker: &Value,
) -> Result<()> {
    let delivered_path = store
        .cook_dir(&sanitize_run_id(cook_id))
        .join(format!("{event}.json"));
    write_private_json(&delivered_path, marker)
}

fn release_cook_notification_event_claim_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    event: &str,
) -> Result<()> {
    let path = store
        .cook_dir(&sanitize_run_id(cook_id))
        .join(format!("{event}-claim.json"));
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::internal_io(
            error.to_string(),
            Some(path.display().to_string()),
        )),
    }
}

pub fn read_cook_notification_outcome(cook_id: &str) -> Result<Option<Value>> {
    let path = cook_dir(&sanitize_run_id(cook_id))?.join("notification-outcome.json");
    if !path.exists() {
        return Ok(None);
    }
    read_json(&path).map(Some)
}

pub(super) fn record_exists(run_id: &str) -> Result<bool> {
    Ok(ObservationStore::open_initialized_for_lifecycle()?
        .get_run(run_id)?
        .is_some())
}

/// Check an existing observation store without creating its directory, running
/// migrations, or triggering startup repair work.
pub(super) fn record_exists_readonly(run_id: &str) -> Result<bool> {
    AgentTaskLifecycleStore::from_environment()?.record_exists_readonly(run_id)
}

/// Bound on a single source run's retry lineage. Deliberately far above any
/// plausible retry count: an exceeded lineage is reported as an error, and this
/// is the threshold at which "this is a runaway, not a lineage" becomes true.
const RETRY_SUCCESSOR_SCAN_LIMIT: usize = 256;

/// Read every retry successor of `source_run_id`.
///
/// Callers treat an empty or non-matching result as "no reservation exists"
/// and then create one, so a truncated lineage would silently double-book a
/// retry. The page is therefore read with an explicit truncation signal and a
/// truncated lineage fails loudly rather than answering wrongly (#11177).
#[cfg(test)]
pub(super) fn read_retry_successors(
    source_run_id: &str,
    run_id_prefix: &str,
) -> Result<Vec<AgentTaskRunRecord>> {
    AgentTaskLifecycleStore::from_environment()?.read_retry_successors(source_run_id, run_id_prefix)
}

fn records_with_health(
    store: &ObservationStore,
    observation_runs: Vec<RunRecord>,
) -> Result<(Vec<AgentTaskRunRecord>, super::AgentTaskRecordHealthSummary)> {
    let mut health = super::AgentTaskRecordHealthSummary::healthy();
    let mut records = Vec::new();
    #[cfg(test)]
    RECORDS_DECODED.with(|decoded| decoded.set(decoded.get() + observation_runs.len()));
    for run in observation_runs {
        let diagnosed = match super::health::diagnose_run(&run) {
            Err(item) if item.reason == super::AgentTaskRecordHealthReason::MalformedMetadata => {
                // A payload that cannot be read leaves the row malformed.
                resolve_run_payloads(store, run)
                    .map_or(Err(item), |run| super::health::diagnose_run(&run))
            }
            diagnosed => diagnosed,
        };
        match diagnosed {
            Ok(record) => {
                health.healthy += 1;
                records.push(record);
            }
            Err(item) => super::health::record_health_item(&mut health, item),
        }
    }
    Ok((records, health))
}

/// Preserve readable rows and their exact observation ordering keys.
fn page_records(
    store: &ObservationStore,
    observation_runs: Vec<RunRecord>,
) -> Result<Vec<AgentTaskRecordPageRecord>> {
    let mut records = Vec::new();
    for run in observation_runs {
        let cursor = ObservationRunCursor::from_run(&run);
        if let Ok(record) = stored_snapshot(store, run) {
            records.push(AgentTaskRecordPageRecord { record, cursor });
        }
    }
    Ok(records)
}

fn bounded_agent_task_filter(limit: usize) -> RunListFilter {
    RunListFilter {
        kind: Some("agent-task".to_string()),
        limit: Some(i64::try_from(limit.clamp(1, 1000)).expect("bounded record limit")),
        ..Default::default()
    }
}

fn observation_metadata(
    record: &AgentTaskRunRecord,
    aggregate: Option<AgentTaskAggregate>,
) -> Result<Value> {
    let record_json = serde_json::to_value(record).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some(format!("serialize agent-task run {}", record.run_id)),
        )
    })?;
    Ok(json!({
        "schema": "homeboy/agent-task-observation-record/v1",
        "agent_task_run": record_json,
        "agent_task_aggregate": aggregate,
    }))
}

fn merge_observation_metadata(mut existing: Value, typed: Value) -> Value {
    if !existing.is_object() {
        existing = json!({ "homeboy_original_metadata": existing });
    }
    if let (Some(existing), Some(typed)) = (existing.as_object_mut(), typed.as_object()) {
        for (key, value) in typed {
            existing.insert(key.clone(), value.clone());
        }
    }
    existing
}

/// The single lifecycle read: the stored snapshot exactly as persisted.
///
/// There is no read projection. Cancellation is a write invariant enforced by
/// [`write_record_guarded`], and every production write is fenced on the
/// revision it read, so the stored snapshot is the run's state (#15718).
pub(crate) fn snapshot_from_run(run: &RunRecord) -> Result<AgentTaskRunRecord> {
    let record = parse_record_from_run(run)?;
    if record.schema != super::records::schemas::RUN {
        return Err(Error::validation_invalid_argument(
            "agent_task_run.schema",
            format!(
                "unsupported durable agent-task run schema `{}`; this Homeboy build supports `{}`; re-cook this work with the current binary",
                record.schema,
                super::records::schemas::RUN
            ),
            Some(run.id.clone()),
            None,
        ));
    }
    normalize_decoded_record(run, record)
}

fn record_and_aggregate_from_run(
    run: &RunRecord,
) -> Result<(AgentTaskRunRecord, Option<AgentTaskAggregate>)> {
    Ok((snapshot_from_run(run)?, aggregate_from_run(run)?))
}

fn parse_record_from_run(run: &RunRecord) -> Result<AgentTaskRunRecord> {
    let value = run.metadata_json.get("agent_task_run").ok_or_else(|| {
        Error::new(
            ErrorCode::InternalJsonError,
            format!(
                "observation run {} is missing agent_task_run metadata",
                run.id
            ),
            json!({ "context": run.id }),
        )
    })?;
    let record = serde_json::from_value(value.clone()).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some(format!("parse agent-task run {}; incompatible record shape: re-cook this work with the current binary", run.id)),
        )
    })?;
    Ok(record)
}

fn normalize_decoded_record(
    run: &RunRecord,
    record: AgentTaskRunRecord,
) -> Result<AgentTaskRunRecord> {
    if let Some(problem) = record.lab_handoff_validation_error() {
        return Err(Error::internal_json(
            problem,
            Some(format!("validate agent-task Lab handoff {}; incompatible record shape: re-cook this work with the current binary", run.id)),
        ));
    }
    if let Some(identity) = record.workspace_identity.as_ref() {
        identity.verify()?;
        if record.workspace_owner_lease.as_ref().is_some_and(|lease| {
            lease.workspace != *identity
                || lease.lifecycle_revision != record.workspace_lifecycle_revision
                || lease.owner_id != record.run_id
        }) {
            return Err(Error::validation_invalid_argument(
                "workspace_owner_lease",
                "agent-task workspace owner lease contradicts durable identity or lifecycle revision",
                Some(run.id.clone()),
                None,
            ));
        }
    }
    Ok(record)
}

fn read_mirrored_aggregate_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<AgentTaskAggregate>> {
    let store = lifecycle_store.open_observation_initialized()?;
    let Some(run) = store.get_run(run_id)? else {
        return Ok(None);
    };
    aggregate_from_run(&resolve_aggregate_payloads(&store, run)?)
}

/// Large authoritative values may be content-addressed to keep SQLite rows
/// bounded. Resolve them before deserializing typed lifecycle fields.
fn resolve_run_payloads(store: &ObservationStore, mut run: RunRecord) -> Result<RunRecord> {
    run.metadata_json =
        homeboy_core::observation::store::metadata_payloads::resolve_metadata_payload(
            &run.metadata_json,
            &store.artifact_root()?,
        )?;
    Ok(run)
}

/// Decode a stored row as is, and follow its payload references only when that
/// fails: a row over the metadata cap can keep any large value, including one
/// inside a typed field, as a reference.
fn stored_snapshot(store: &ObservationStore, run: RunRecord) -> Result<AgentTaskRunRecord> {
    match snapshot_from_run(&run) {
        Ok(record) => Ok(record),
        Err(_) => snapshot_from_run(&resolve_run_payloads(store, run)?),
    }
}

/// Aggregate-only readers consume just `agent_task_aggregate`; resolving the
/// rest of the row (for example externalized promotion reports) is wasted IO
/// on hot polling paths.
fn resolve_aggregate_payloads(store: &ObservationStore, mut run: RunRecord) -> Result<RunRecord> {
    if let Some(aggregate) = run
        .metadata_json
        .get_mut("agent_task_aggregate")
        .filter(|value| !value.is_null())
    {
        *aggregate = homeboy_core::observation::store::metadata_payloads::resolve_metadata_payload(
            aggregate,
            &store.artifact_root()?,
        )?;
    }
    Ok(run)
}

fn aggregate_from_run(run: &RunRecord) -> Result<Option<AgentTaskAggregate>> {
    let Some(value) = run
        .metadata_json
        .get("agent_task_aggregate")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some(format!("parse agent-task aggregate {}", run.id)),
            )
        })
}

/// Whether a run state is a terminal outcome a row can report, rather than
/// a live state or an `Unknown` one.
pub(super) fn has_outcome(state: RunExecutionState) -> bool {
    state.is_terminal() && state != RunExecutionState::Unknown
}

/// The one mapping from a run state onto its observation row status.
fn run_status(state: RunExecutionState) -> &'static str {
    match state {
        RunExecutionState::Queued | RunExecutionState::Running => RunStatus::Running.as_str(),
        RunExecutionState::Succeeded => RunStatus::Pass.as_str(),
        RunExecutionState::CandidateRecoverable => RunStatus::Fail.as_str(),
        RunExecutionState::PartialFailure | RunExecutionState::Failed => RunStatus::Fail.as_str(),
        RunExecutionState::Unknown => RunStatus::Fail.as_str(),
        RunExecutionState::Cancelled => RunStatus::Skipped.as_str(),
    }
}

fn terminal_finished_at(record: &AgentTaskRunRecord) -> Option<String> {
    if record.state().is_terminal() {
        record
            .updated_at
            .clone()
            .or_else(|| Some(record.submitted_at.clone()))
    } else {
        None
    }
}

fn plan_id_component(record: &AgentTaskRunRecord) -> Option<String> {
    let source = record
        .unmaterialized_admission()
        .map(|admission| &admission.binding["source"]);
    crate::agent_task_service::admitted_component_id(
        source.and_then(|source| source.get("repository_identity")),
    )
    .or_else(|| {
        record
            .repository_component()
            .and_then(|component| component.admitted_id())
            .map(ToString::to_string)
    })
    .or_else(|| {
        source
            .and_then(|source| source["repository"].as_str())
            .filter(|component| !component.is_empty())
            .map(ToString::to_string)
    })
    .or_else(|| {
        record
            .runner_phase()
            .kind
            .map(|kind| kind.as_str().to_string())
    })
}

fn read_json<T: serde::de::DeserializeOwned>(path: &PathBuf) -> Result<T> {
    let raw = fs::read_to_string(path)
        .map_err(|error| Error::internal_io(error.to_string(), Some(path.display().to_string())))?;
    serde_json::from_str(&raw)
        .map_err(|error| Error::internal_json(error.to_string(), Some(path.display().to_string())))
}

pub(super) fn run_dir(run_id: &str) -> Result<PathBuf> {
    Ok(AgentTaskLifecycleStore::from_environment()?.run_dir(run_id))
}

fn cook_dir(cook_id: &str) -> Result<PathBuf> {
    Ok(AgentTaskLifecycleStore::from_environment()?.cook_dir(cook_id))
}
