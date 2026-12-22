use super::acceptance_verifier::{
    validate_acceptance_requirement, validate_attestation, with_acceptance_verifier,
};
use super::run_owner::OwnerLiveness;
use super::*;
use homeboy_core::cook_status::{CookStatus, GateVerdict};
use homeboy_core::daemon::orchestration::WorkIntentReceipt;
use homeboy_core::process::ProcessStartIdentity;

const DETACHED_COOK_ADMISSION_LEASE_SECONDS: i64 = 30;
use chrono::DateTime;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};

pub(crate) const EXPIRED_LAB_HANDOFF_REASON: &str =
    "runner handoff acceptance deadline expired before a runner job was recorded";

pub(crate) struct LabHandoffLock {
    // Retains the advisory lock until acceptance or expiry has been persisted.
    _file: File,
}

impl LabHandoffLock {
    /// Take the Lab handoff acceptance lock inside an explicitly rooted store.
    ///
    /// There is deliberately no ambient constructor. This lock serializes
    /// acceptance against expiry for one run, and every state it guards — the
    /// record, its submission intent, its aggregate — is read and written
    /// through a lifecycle store. A lock file resolved from
    /// `paths::homeboy_data()` while those reads and writes followed an
    /// injected store would sit in a different installation than the state it
    /// protects, and a lock taken in the wrong home excludes nobody: expiry and
    /// acceptance would both believe they held it (#7505). Requiring the store
    /// in the signature is what makes that divergence unrepresentable.
    ///
    /// Deriving the path from `run_dir` also sanitizes the run id, so the lock
    /// names a path that agrees with the run's own record and aggregate.
    pub(crate) fn lock_in_store(
        lifecycle_store: &AgentTaskLifecycleStore,
        run_id: &str,
    ) -> Result<Self> {
        let lock_path = lifecycle_store.lab_handoff_lock_path(run_id);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| Error::internal_io(error.to_string(), None))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some("open Lab handoff lock".to_string()))
            })?;
        #[cfg(unix)]
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) } != 0 {
            return Err(Error::internal_io(
                std::io::Error::last_os_error().to_string(),
                Some("lock Lab handoff".to_string()),
            ));
        }
        Ok(Self { _file: file })
    }
}
/// Restore the terminal aggregate only when one persisted executor outcome maps
/// exactly to the run's one planned task.
pub fn recover_single_task_aggregate_from_executor_outcome_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    outcome: AgentTaskOutcome,
) -> Result<()> {
    let plan = lifecycle_store.read_controller_plan(&record.run_id)?;
    if plan.tasks.len() != 1
        || record.tasks.len() != 1
        || plan.tasks[0].task_id != outcome.task_id
        || record.tasks[0].task_id != outcome.task_id
    {
        return Err(Error::new(
            ErrorCode::ValidationInvalidArgument,
            "executor outcome cannot reconstruct an unambiguous aggregate",
            json!({
                "run_id": record.run_id,
                "outcome_task_id": outcome.task_id,
                "plan_task_ids": plan.tasks.iter().map(|task| task.task_id.as_str()).collect::<Vec<_>>(),
                "record_task_ids": record.tasks.iter().map(|task| task.task_id.as_str()).collect::<Vec<_>>(),
            }),
        ));
    }

    let outcomes = vec![outcome];
    let aggregate = AgentTaskAggregate {
        schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
        plan_id: plan.plan_id.clone(),
        totals: AgentTaskAggregateTotals::from_outcomes(plan.tasks.len(), &outcomes),
        events: events_for_outcomes(&outcomes),
        outcomes,
        artifact_lineage: Vec::new(),
        child_runs: Vec::new(),
        artifact_bindings: Vec::new(),
        queue: AgentTaskQueueStatus {
            max_concurrency: plan.options.max_concurrency,
            completed: 1,
            ..AgentTaskQueueStatus::default()
        },
    };
    let mut recovered_record = record.clone();
    apply_aggregate_to_record(&mut recovered_record, &plan, &aggregate);
    lifecycle_store.project_terminal_aggregate(&recovered_record, record.state(), &aggregate)?;
    Ok(())
}

pub fn submit_plan(
    plan: &AgentTaskPlan,
    requested_run_id: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    submit_plan_in_store(&lifecycle_store, plan, requested_run_id)
}

/// Submit a plan into an explicitly rooted store.
///
/// The admission cancellation check is the reach that has to move with the
/// submission: it decides whether to abandon a queued admission by reading the
/// run's own terminal state. Reading that ambiently would let another home's
/// record of the same identity abandon this store's admission, or leave a
/// cancellation recorded here unseen while the controller waits on the
/// admission lock. The controller-runtime store follows the same root now
/// (#12859), so the admission queue and its lock belong to this installation
/// rather than the machine.
pub fn submit_plan_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    plan: &AgentTaskPlan,
    requested_run_id: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    submit_plan_with_runtime_admission_in_store(
        lifecycle_store,
        plan,
        requested_run_id,
        execution_runner_id(),
        None,
        None,
        |_| Ok(homeboy_core::controller_runtime::current()),
    )
}

/// Persist a controller-owned placeholder without waiting for runtime admission.
///
/// Detached launchers use this for their handoff parent: the parent is only a
/// discoverability and cancellation anchor, not executable work. The eventual
/// Cook attempt still goes through [`submit_plan_in_store`] and therefore retains
/// the normal runtime admission contract.
/// Persist a detached Cook's handoff parent inside an explicitly rooted store.
///
/// Both admission guards read the store the parent is written into. The alias
/// guard consults this store's own Cook index, so an attempt published in
/// another home can neither reject a fresh parent here nor let one be minted
/// over an attempt that already exists here. The collision guard is the same
/// decision for the record: read ambiently, an unrelated run in another home
/// could veto this parent, or the idempotent re-record of a live handoff could
/// be misread as a collision.
pub fn record_detached_cook_handoff_parent_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<AgentTaskRunRecord> {
    let cook_id = sanitize_run_id(cook_id);
    let resolved_run_id = resolve_run_id_in_store(lifecycle_store, &cook_id)?;
    if resolved_run_id != cook_id {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "detached Cook id already resolves to an existing Cook attempt",
            Some(cook_id),
            None,
        ));
    }
    // This existence check only needs `cook_id`'s own row.
    if let Ok(record) = lifecycle_store.read_record_bounded(&cook_id) {
        if record.detached_handoff().is_some() {
            return Ok(record);
        }
        return Err(Error::validation_invalid_argument(
            "run_id",
            "detached Cook id collides with an existing non-handoff run",
            Some(cook_id),
            None,
        ));
    }

    let plan = AgentTaskPlan::new(format!("detached-cook-handoff-{cook_id}"), Vec::new());
    let mut handoff = DetachedHandoff::new(DetachedAdmission::PreSupervisor);
    handoff.task_slice = crate::agent_task_service::task_cook_reservation::handoff_task_slice(
        lifecycle_store,
        &cook_id,
    )?
    .map(Box::new);
    record_launcher_custody(&mut handoff);
    let record = submit_plan_with_runtime_admission_in_store_optional::<fn(&str) -> Result<Value>>(
        lifecycle_store,
        &plan,
        Some(&cook_id),
        None,
        None,
        None,
        None,
        None,
        Some(handoff),
        None,
    )?;
    record_cook_progress_in_store(
        lifecycle_store,
        &record.run_id,
        "detached_handoff_pending",
        0,
        Some("waiting for the detached Cook to materialize its first attempt"),
    )
}

/// Claim a detached Cook handoff parent for one launcher. Generic parent
/// recording remains idempotent for recovery, but a launcher must never adopt
/// another launcher's pending parent and gain authority to fail it on drop.
pub fn claim_detached_cook_handoff_parent_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    launcher_id: &str,
) -> Result<AgentTaskRunRecord> {
    let cook_id = sanitize_run_id(cook_id);
    let _ = record_detached_cook_handoff_parent_in_store(lifecycle_store, &cook_id)?;
    // The local launcher claims, then publishes supervision (`supervising`),
    // then a later step in the same admission — output-file bootstrap in the
    // detached child — claims again with that same owner id. Refusing because
    // admission has advanced is a self-collision: the owner is asking for the
    // handoff it already holds (#14768). Identity match here is not a second
    // owner; it is idempotent re-entry.
    if let Ok(existing) = lifecycle_store.read_record_bounded(&cook_id) {
        if existing
            .detached_handoff()
            .and_then(DetachedHandoff::launcher_id)
            == Some(launcher_id)
            && !existing.state().is_terminal()
            && detached_cook_launcher_is_live(&existing, chrono::Utc::now())
        {
            return Ok(existing);
        }
    }
    let event = CookHandoffEvent::Claim(launcher_id);
    let claimed = apply_cook_handoff_event(lifecycle_store, &cook_id, event)?;
    // The pending-with-no-PID parking phase cannot outlive an ownership
    // claim: an owner is on record now, and recovery reads that, not the
    // unclaimed placeholder phase (#14710, #14706).
    record_cook_progress_in_store(
        lifecycle_store,
        &claimed.run_id,
        "detached_handoff_claimed",
        0,
        Some("a live launcher owns the handoff and is materializing the first attempt"),
    )?;
    Ok(claimed)
}

/// Bind a handoff's launcher liveness to this process, with the lease as the
/// fallback when its identity cannot be observed.
fn record_launcher_custody(handoff: &mut DetachedHandoff) {
    handoff.launcher = Some(ProcessOwner::current());
    handoff.deadline = Some(detached_admission_deadline());
}

fn detached_admission_deadline() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::seconds(DETACHED_COOK_ADMISSION_LEASE_SECONDS)
}

fn detached_process_is_live(
    owner: Option<&ProcessOwner>,
    handoff: &DetachedHandoff,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    match owner
        .filter(|owner| owner.start_identity.is_some())
        .map(ProcessOwner::liveness)
    {
        Some(OwnerLiveness::Live) => true,
        Some(OwnerLiveness::Dead) => false,
        Some(OwnerLiveness::Unverifiable) | None => {
            handoff.deadline.is_some_and(|deadline| deadline > now)
        }
    }
}

fn detached_cook_launcher_is_live(
    record: &AgentTaskRunRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    record
        .detached_handoff()
        .is_some_and(|handoff| detached_process_is_live(handoff.launcher.as_ref(), handoff, now))
}

/// Create a complete detached parent and immutable admission binding in the
/// first durable run-record write. Input bytes remain staged and this state is
/// deliberately invisible to runner selection until publication is recovered.
pub fn prepare_unmaterialized_cook_admission(
    cook_id: &str,
    binding: Value,
    requested_state: &str,
    reason: &str,
) -> Result<AgentTaskRunRecord> {
    prepare_unmaterialized_cook_admission_for_supervisor(
        cook_id,
        binding,
        requested_state,
        reason,
        None,
    )
}

/// A controller step can transfer its existing Cook to durable Lab admission
/// without allocating another identity or releasing custody between writes.
pub fn prepare_unmaterialized_cook_admission_for_supervisor(
    cook_id: &str,
    binding: Value,
    requested_state: &str,
    reason: &str,
    supervisor_job_id: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    let requested_state = validate_unmaterialized_admission_input(&binding, requested_state)?;
    let store = AgentTaskLifecycleStore::from_environment()?;
    let cook_id = sanitize_run_id(cook_id);
    store.with_store_lock(|| {
        let admission = unmaterialized_admission(
            binding,
            UnmaterializedAdmissionState::PreparingInputs,
            requested_state,
            reason,
        );
        if let Some(existing) =
            require_unmaterialized_cook_id(&store, &cook_id, supervisor_job_id, |a| {
                a.binding == admission.binding
            })?
        {
            if existing.unmaterialized_admission().is_some() {
                return Ok(existing);
            }
            return advance_detached_handoff_with_execution_intent(
                &store,
                &cook_id,
                |record, write| {
                    let Some(mut handoff) = record.detached_handoff().cloned() else {
                        return Ok(false);
                    };
                    if record.state().is_terminal()
                        || !owns_cook_admission(&handoff, supervisor_job_id)
                    {
                        return Ok(false);
                    }
                    bind_admission_workspace(record, write, &admission.binding)?;
                    handoff.admission = DetachedAdmission::Unmaterialized;
                    handoff.unmaterialized = Some(admission.clone());
                    handoff.deadline = None;
                    record.set_detached_handoff(write, Some(handoff));
                    Ok(true)
                },
            )?
            .ok_or_else(|| unmaterialized_binding_conflict(&cook_id));
        }
        submit_unmaterialized_cook_root(&store, &cook_id, admission, serde_json::Map::new())
    })
}

/// Shared Cook-id ownership checks for unmaterialized admission: the id must
/// not alias a published attempt, an existing row must be a detached handoff
/// parent, and its admission must satisfy `admission_matches`.
fn require_unmaterialized_cook_id(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    supervisor_job_id: Option<&str>,
    admission_matches: impl Fn(&UnmaterializedAdmission) -> bool,
) -> Result<Option<AgentTaskRunRecord>> {
    let invalid = |problem: &str| {
        Err(Error::validation_invalid_argument(
            "run_id",
            problem,
            Some(cook_id.to_string()),
            None,
        ))
    };
    if resolve_run_id_in_store(store, cook_id)? != cook_id {
        return invalid("detached Cook id already resolves to an existing Cook attempt");
    }
    let Ok(record) = store.read_record(cook_id) else {
        return Ok(None);
    };
    let Some(handoff) = record.detached_handoff() else {
        return invalid("detached Cook id collides with an existing non-handoff run");
    };
    if !handoff.unmaterialized.as_ref().map_or_else(
        || !record.state().is_terminal() && owns_cook_admission(handoff, supervisor_job_id),
        admission_matches,
    ) {
        return Err(unmaterialized_binding_conflict(cook_id));
    }
    Ok(Some(record))
}

fn owns_cook_admission(handoff: &DetachedHandoff, supervisor_job_id: Option<&str>) -> bool {
    supervisor_job_id.is_some()
        && handoff.admission == DetachedAdmission::Supervising
        && handoff.supervisor_job_id.as_deref() == supervisor_job_id
}

fn unmaterialized_binding_conflict(cook_id: &str) -> Error {
    Error::validation_invalid_argument(
        "run_id",
        "Cook id is already bound to a different unmaterialized admission request",
        Some(cook_id.to_string()),
        None,
    )
}

fn bind_admission_workspace(
    record: &mut AgentTaskRunRecord,
    write: &SealedWrite,
    request: &Value,
) -> Result<()> {
    if record.caller_workspace().is_none() {
        if let Some(workspace) = crate::caller_context::caller_workspace(request) {
            let workspace = serde_json::from_value(workspace.clone())
                .map_err(|error| Error::internal_json(error.to_string(), None))?;
            let binding = record.cook_workspace_binding_mut(write);
            binding.caller_workspace = Some(workspace);
            binding.caller_checkout_pending = false;
        } else if crate::caller_context::declares_caller_workspace(request)
            || request["repo"].is_string()
        {
            record
                .cook_workspace_binding_mut(write)
                .caller_checkout_pending = true;
        }
    }
    Ok(())
}

/// Submit a fresh detached handoff root that carries its unmaterialized
/// admission binding in the first durable write.
fn submit_unmaterialized_cook_root(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    admission: UnmaterializedAdmission,
    metadata: serde_json::Map<String, Value>,
) -> Result<AgentTaskRunRecord> {
    let mut plan = AgentTaskPlan::new(format!("detached-cook-handoff-{cook_id}"), Vec::new());
    if let Some(workspace) = admission.binding.get("caller_workspace") {
        crate::caller_context::put_caller_workspace(&mut plan.metadata, workspace.clone());
    }
    let mut handoff = DetachedHandoff::new(DetachedAdmission::Unmaterialized);
    handoff.unmaterialized = Some(admission);
    submit_plan_with_runtime_admission_in_store_optional(
        store,
        &plan,
        Some(cook_id),
        execution_runner_id(),
        Some(metadata),
        None,
        None,
        Some(|_: &str| Ok(homeboy_core::controller_runtime::current())),
        Some(handoff),
        None,
    )
}

fn validate_unmaterialized_admission_input(
    binding: &Value,
    state: &str,
) -> Result<UnmaterializedAdmissionState> {
    let Some(state) = UnmaterializedAdmissionState::parse_requested(state) else {
        return Err(Error::validation_invalid_argument(
            "cook_admission.state",
            "unmaterialized Cook admission requires a typed queued or runner-blocked state",
            Some(state.to_string()),
            None,
        ));
    };
    if !binding.is_object() {
        return Err(Error::validation_invalid_argument(
            "cook_admission.binding",
            "unmaterialized Cook admission requires an immutable object binding",
            None,
            None,
        ));
    }
    Ok(state)
}

fn unmaterialized_admission(
    binding: Value,
    state: UnmaterializedAdmissionState,
    requested_state: UnmaterializedAdmissionState,
    reason: &str,
) -> UnmaterializedAdmission {
    UnmaterializedAdmission {
        state,
        requested_state,
        reason: homeboy_core::redaction::redact_string(reason),
        binding,
    }
}

/// Leave the terminal record of a Cook that was admitted for its task but
/// whose launcher released the admission before writing any lifecycle record
/// (#20791). The record is an unmaterialized admission root carrying
/// `binding` (its task refs make it visible to `history`), failed with
/// `reason` so `status` and `diagnose` explain it and the terminal
/// notification fires. A Cook that has a record by now keeps it untouched.
pub(crate) fn record_abandoned_cook_admission_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    binding: Value,
    reason: &str,
) -> Result<()> {
    let cook_id = sanitize_run_id(cook_id);
    let created = store.with_store_lock(|| {
        let observations = store.open_observation_without_repair()?;
        if AgentTaskLifecycleStore::record_exists_in_observations(&observations, &cook_id, true)? {
            return Ok(false);
        }
        // Inputs are never published, so no scheduler can act on the root
        // before it is failed.
        let admission = unmaterialized_admission(
            binding,
            UnmaterializedAdmissionState::PreparingInputs,
            UnmaterializedAdmissionState::Queued,
            reason,
        );
        submit_unmaterialized_cook_root(store, &cook_id, admission, serde_json::Map::new())?;
        Ok(true)
    })?;
    if created {
        fail_detached_cook_handoff_parent_in_store(store, &cook_id, reason)?;
    }
    Ok(())
}

/// An unmaterialized admission has no executable task plan. It can progress
/// only through its fenced admission reconciler.
pub fn is_unmaterialized_cook_admission(record: &AgentTaskRunRecord) -> bool {
    record.unmaterialized_admission().is_some()
}

pub fn record_unmaterialized_cook_admission_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    binding: Value,
    state: &str,
    reason: &str,
) -> Result<AgentTaskRunRecord> {
    record_unmaterialized_cook_admission_with_metadata_in_store(
        lifecycle_store,
        cook_id,
        binding,
        state,
        reason,
        serde_json::Map::new(),
    )
}

pub(crate) fn record_unmaterialized_cook_admission_with_metadata_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    binding: Value,
    state: &str,
    reason: &str,
    metadata: serde_json::Map<String, Value>,
) -> Result<AgentTaskRunRecord> {
    lifecycle_store.with_store_lock(|| {
        record_unmaterialized_cook_admission_locked(
            lifecycle_store,
            cook_id,
            binding,
            state,
            reason,
            metadata,
        )
    })
}

fn record_unmaterialized_cook_admission_locked(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    binding: Value,
    state: &str,
    reason: &str,
    metadata: serde_json::Map<String, Value>,
) -> Result<AgentTaskRunRecord> {
    let state = validate_unmaterialized_admission_input(&binding, state)?;

    let cook_id = sanitize_run_id(cook_id);
    if lifecycle_store.read_record(&cook_id).is_err() {
        let record = submit_unmaterialized_cook_root(
            lifecycle_store,
            &cook_id,
            unmaterialized_admission(binding, state, state, reason),
            metadata,
        )?;
        return record_cook_progress_in_store(
            lifecycle_store,
            &record.run_id,
            state.as_str(),
            0,
            Some(reason),
        );
    }
    let _ = record_detached_cook_handoff_parent_in_store(lifecycle_store, &cook_id)?;
    let reason = homeboy_core::redaction::redact_string(reason);
    let binding_for_write = binding.clone();
    let record = advance_detached_handoff_with_execution_intent(
        lifecycle_store,
        &cook_id,
        |record, write| {
            if record.state().is_terminal() {
                return Ok(false);
            }
            if is_unmaterialized_cook_admission(record) {
                // The first immutable admission owns retry/lease state. An
                // idempotent duplicate must not erase active execution ownership.
                return Ok(false);
            }
            bind_admission_workspace(record, write, &binding_for_write)?;
            // Unlike the short pre-spawn lease, this admission is daemon-owned and
            // remains live until cancellation, exhaustion, or materialization.
            let mut handoff = record
                .detached_handoff()
                .expect("admitted detached parent")
                .clone();
            handoff.admission = DetachedAdmission::Unmaterialized;
            handoff.unmaterialized = Some(unmaterialized_admission(
                binding_for_write.clone(),
                state,
                state,
                &reason,
            ));
            handoff.deadline = None;
            record.set_detached_handoff(write, Some(handoff));
            Ok(true)
        },
    )?;
    let Some(record) = record else {
        let existing = lifecycle_store.read_record(&cook_id)?;
        if existing
            .unmaterialized_admission()
            .is_none_or(|admission| admission.binding != binding)
        {
            return Err(unmaterialized_binding_conflict(&cook_id));
        }
        return Ok(existing);
    };
    record_cook_progress_in_store(
        lifecycle_store,
        &record.run_id,
        state.as_str(),
        0,
        Some(&reason),
    )
}

/// Validate immutable Cook admission ownership before the CLI snapshots any
/// replay bytes. The final parent+binding write repeats this decision under the
/// same lifecycle lock, so this is an early rejection optimization, not authority.
pub fn precheck_unmaterialized_cook_admission(
    cook_id: &str,
    request_ref: &str,
    supervisor_job_id: Option<&str>,
) -> Result<Option<AgentTaskRunRecord>> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let cook_id = sanitize_run_id(cook_id);
    store.with_store_lock(|| {
        let record = require_unmaterialized_cook_id(&store, &cook_id, supervisor_job_id, |a| {
            a.binding["request_ref"].as_str() == Some(request_ref)
        })?;
        Ok(record.filter(is_unmaterialized_cook_admission))
    })
}

/// Recover or complete the atomic input-directory publication for one prepared
/// admission, then expose its requested queue state in the same locked update.

pub fn recover_unmaterialized_cook_input_publication_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<AgentTaskRunRecord> {
    let cook_id = sanitize_run_id(cook_id);
    store.with_store_lock(|| {
        let current = store.read_record(&cook_id)?;
        let Some(admission) = current
            .unmaterialized_admission()
            .filter(|admission| admission.state == UnmaterializedAdmissionState::PreparingInputs)
        else {
            return Ok(current);
        };
        let publication = &admission.binding["input_publication"];
        let staging = publication["staging_root"].as_str().ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_admission.input_publication",
                "prepared admission has no durable staging root",
                Some(cook_id.clone()),
                None,
            )
        })?;
        let published = publication["published_root"].as_str().ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_admission.input_publication",
                "prepared admission has no durable publication root",
                Some(cook_id.clone()),
                None,
            )
        })?;
        let staging = std::path::PathBuf::from(staging);
        let published = std::path::PathBuf::from(published);
        let admission_root = store.data_root().join("agent-task-cook-admissions");
        if !staging.starts_with(&admission_root) || !published.starts_with(&admission_root) {
            return Err(Error::validation_invalid_argument(
                "cook_admission.input_publication",
                "prepared admission input roots escape durable admission storage",
                Some(cook_id.clone()),
                None,
            ));
        }
        if !published.exists() {
            if !staging.is_dir() {
                return Err(Error::internal_io(
                    "prepared Cook input staging directory is unavailable".to_string(),
                    Some(staging.display().to_string()),
                ));
            }
            if let Some(parent) = published.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    Error::internal_io(error.to_string(), Some(parent.display().to_string()))
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(
                        |error| {
                            Error::internal_io(
                                error.to_string(),
                                Some(parent.display().to_string()),
                            )
                        },
                    )?;
                }
            }
            fs::rename(&staging, &published).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(format!(
                        "publish {} -> {}",
                        staging.display(),
                        published.display()
                    )),
                )
            })?;
        }
        // Verify the immutable manifest and every input before discarding the
        // only remaining staged copy, including redelivery after rename.
        crate::agent_task_service::prepare_admission_arguments(&admission.binding, &cook_id)?;
        for directory in [
            Some(published.as_path()),
            published.parent(),
            Some(admission_root.as_path()),
        ]
        .into_iter()
        .flatten()
        {
            fs::File::open(directory)
                .and_then(|file| file.sync_all())
                .map_err(|error| {
                    Error::internal_io(error.to_string(), Some(directory.display().to_string()))
                })?;
        }
        if staging.exists() {
            fs::remove_dir_all(&staging).map_err(|error| {
                Error::internal_io(error.to_string(), Some(staging.display().to_string()))
            })?;
        }
        let updated = store.transition_when(&cook_id, |stored, write| {
            let mut prepared = stored.clone();
            let admission = prepared
                .unmaterialized_admission_mut(write)
                .filter(|admission| {
                    admission.state == UnmaterializedAdmissionState::PreparingInputs
                })?;
            admission.state = admission.requested_state;
            admission.binding["input_publication"]["state"] = json!("published");
            admission.binding["input_publication"]["published_at"] =
                json!(chrono::Utc::now().to_rfc3339());
            prepared.updated_at = Some(now_timestamp());
            Some(AgentTaskTransition::Advance {
                kind: AgentTaskAdvance::DetachedHandoff,
                prepared: Box::new(prepared),
            })
        })?;
        Ok(updated.unwrap_or(current))
    })
}

/// Rearm one blocked admission for an explicit scoped resume. Active execution or
/// materialization ownership is preserved; terminal records are never reopened.
pub fn rearm_unmaterialized_cook_admission(cook_id: &str) -> Result<AgentTaskRunRecord> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let cook_id = sanitize_run_id(cook_id);
    let current = store.read_record(&cook_id)?;
    let Some(_subject_lock) =
        crate::agent_task_service::try_execution_subject_lock_in_store(&store, &cook_id)?
    else {
        return Ok(current);
    };
    if current.state() != RunExecutionState::Queued {
        return Ok(current);
    }
    // Probe the actual step authority rather than claiming that rewriting a
    // lifecycle string has cleared a daemon-side refusal.
    if let Some(wait) = crate::agent_task_service::execution_step_wait(&current) {
        if let Some(runner) = wait["runner_eligible"].as_str() {
            let jobs = homeboy_core::api_jobs::JobStore::open_without_reconciliation(
                homeboy_core::paths::observation_db()?,
            )?;
            let key = current
                .current_execution_intent_id()
                .expect("live step has an intent");
            let observation = jobs.recheck_step_runner_wait(key)?;
            let reason = observation.as_ref().map(|wait| wait["reason"].clone());
            let kind = AgentTaskAdvance::ProviderExecution;
            let updated = store.advance_when(&cook_id, kind, |record, write| {
                record.execution_step_mut(write).resume_probe = Some(ExecutionStepResumeProbe {
                    runner_id: runner.to_string(),
                    reason: reason.clone(),
                    checked_at: chrono::Utc::now().to_rfc3339(),
                });
                true
            })?;
            return Ok(updated.unwrap_or(current));
        }
    }
    let updated =
        advance_detached_handoff_with_execution_intent(&store, &cook_id, |record, write| {
            let queued = record.state() == RunExecutionState::Queued;
            let Some(admission) = record
                .unmaterialized_admission_mut(write)
                .filter(|_| queued)
            else {
                return Ok(false);
            };
            admission.reason = "explicit scoped resume requested".to_string();
            Ok(true)
        })?;
    Ok(updated.unwrap_or(current))
}

/// Authorize one queued Cook admission to execute locally without creating a new
/// Cook. The admission parent remains the canonical mission/run identity; only
/// its unconsumed execution route changes. An exact-step owner, materializing child,
/// or any provider execution has crossed the ownership boundary and is refused.
pub fn update_unmaterialized_cook_placement_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    placement: &str,
    actor: &str,
) -> Result<AgentTaskRunRecord> {
    if placement != "local" {
        return Err(Error::validation_invalid_argument(
            "placement",
            "queued Cook placement updates currently require explicit local placement",
            Some(placement.to_string()),
            None,
        ));
    }
    let cook_id = sanitize_run_id(cook_id);
    let _subject_lock =
        crate::agent_task_service::try_execution_subject_lock_in_store(store, &cook_id)?
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "placement",
                    "an execution child owns this admission",
                    Some(cook_id.clone()),
                    None,
                )
            })?;
    store.with_store_lock(|| {
        let mut intent_error = None;
        let mut authorize_local = |record: &mut AgentTaskRunRecord, write: &SealedWrite| {
            let execution_started = record.metadata["provider_executions"]
                .as_array()
                .is_some_and(|executions| !executions.is_empty())
                || record.detached_handoff().and_then(|handoff| handoff.materializing_attempt_run_id.as_deref())
                    .is_some_and(|run_id| store.read_record(run_id).is_ok());
            let already_local = record.metadata["placement_update"]["placement"] == "local";
            let queued = record.state() == RunExecutionState::Queued;
            let Some(admission) = record
                .unmaterialized_admission_mut(write)
                .filter(|_| queued && !execution_started)
            else {
                return false;
            };
            if admission.binding["placement"]["requested"] == "local"
                && already_local {
                return false;
            }
            let Some(argv) = admission.binding["admission_inputs"]["argv"].as_array_mut() else {
                return false;
            };
            // Explicit local placement replaces a runner pin as well as the
            // placement flag; retaining both would make normal CLI parsing
            // reject the newly authorized admission.
            let mut index = 0;
            while index < argv.len() {
                if argv[index] == "--runner" {
                    if index + 1 == argv.len() { return false; }
                    argv.drain(index..index + 2);
                } else if argv[index].as_str().is_some_and(|value| value.starts_with("--runner=")) {
                    argv.remove(index);
                } else {
                    index += 1;
                }
            }
            let mut found = false;
            let mut index = 0;
            while index < argv.len() {
                if argv[index] == "--placement" {
                    if let Some(value) = argv.get_mut(index + 1) {
                        *value = json!("local");
                        found = true;
                        break;
                    }
                    return false;
                }
                if argv[index]
                    .as_str()
                    .is_some_and(|value| value.starts_with("--placement="))
                {
                    argv[index] = json!("--placement=local");
                    found = true;
                    break;
                }
                index += 1;
            }
            if !found {
                argv.insert(1, json!("--placement=local"));
            }
            admission.binding["placement"]["requested"] = json!("local");
            admission.binding["placement"]["runner_ref"] = Value::Null;
            admission.binding["placement"]["local_fallback"] = json!(true);
            admission.state = UnmaterializedAdmissionState::Queued;
            admission.reason = "explicit local placement authorized".to_string();
            record.metadata["placement_update"] = json!({
                "schema": "homeboy/unmaterialized-cook-placement-update/v1",
                "placement": "local",
                "actor": homeboy_core::redaction::redact_string(actor),
                "confirmed_at": now_timestamp(),
                "preserved_identity": true,
            });
            if let Err(error) = crate::agent_task_service::prepare_execution_intent(store, record, write, None) {
                intent_error = Some(error);
                return false;
            }
            record.updated_at = Some(now_timestamp());
            true
        };
        let updated = store.transition_when(&cook_id, |stored, write| {
            let mut prepared = stored.clone();
            authorize_local(&mut prepared, write).then(|| AgentTaskTransition::Advance {
                kind: AgentTaskAdvance::DetachedHandoff,
                prepared: Box::new(prepared),
            })
        })?;
        if let Some(error) = intent_error { return Err(error); }
        if let Some(updated) = updated {
            return Ok(updated);
        }
        let current = store.read_record(&cook_id)?;
        if current.metadata["placement_update"]["placement"] == "local" {
            return Ok(current);
        }
        Err(Error::validation_invalid_argument(
            "placement",
            "placement update requires an unexecuted queued Cook admission with no active execution ownership",
            Some(cook_id),
            None,
        ))
    })
}

/// Read the durable cancellation fence from an explicitly rooted store.
///
/// The fence is a field on the handoff parent record, not a separate marker
/// file, so rooting the record read roots the whole decision. It has to be the
/// store the child will materialize its attempt into: a fence read from another
/// home would let a cancelled handoff proceed here, or let an open one be
/// refused because an unrelated parent elsewhere was cancelled. An absent or
/// unreadable record is still an open fence — a parent that was never persisted
/// cannot have been cancelled.
pub fn require_detached_cook_handoff_fence_open_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<()> {
    let cook_id = sanitize_run_id(cook_id);
    match lifecycle_store.read_record(&cook_id) {
        // After materialization the Cook index's mission fence governs. A child
        // that already ran its agent did materialize, whatever the parent says.
        Ok(record)
            if record.detached_handoff().is_some()
                && record.detached_admission() != Some(&DetachedAdmission::Materialized)
                && record.state() == RunExecutionState::Cancelled
                && materialized_child_of_cancelled_handoff(lifecycle_store, &cook_id, &record)
                    .is_none() =>
        {
            Err(Error::validation_invalid_argument(
                "cook_id",
                "detached Cook handoff was cancelled before its attempt could materialize",
                Some(cook_id),
                None,
            ))
        }
        _ => Ok(()),
    }
}

/// The child attempt that materialized and ran even though its handoff parent
/// was cancelled before the handoff redirected to it (#19561, #19621).
///
/// The parent's cancellation only fences an attempt that never got going. A
/// child that already holds agent progress (provider work, a recorded outcome
/// or a harvested candidate) has materialized; refusing its boundaries would
/// only discard finished work. The answer is `None` when the mission carries
/// an operator cancellation fence or the child itself was cancelled, so an
/// operator's cancellation stays authoritative.
pub(crate) fn materialized_child_of_cancelled_handoff(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    parent: &AgentTaskRunRecord,
) -> Option<String> {
    let handoff = parent.detached_handoff()?;
    if parent.state() != RunExecutionState::Cancelled
        || handoff.admission == DetachedAdmission::Materialized
    {
        return None;
    }
    let index = lifecycle_store.read_cook_index(cook_id).ok();
    if index
        .as_ref()
        .is_some_and(|index| index.cancellation_fence.is_some())
    {
        return None;
    }
    let child_run_id = handoff
        .child_attempt_run_id()
        .map(str::to_owned)
        .or_else(|| index.map(|index| index.latest_run_id))
        .filter(|run_id| run_id != cook_id)?;
    lifecycle_store
        .read_record(&child_run_id)
        .is_ok_and(|child| {
            child.state() != RunExecutionState::Cancelled && child.has_cook_agent_progress()
        })
        .then_some(child_run_id)
}

/// Atomically transfer a claimed handoff parent to its submitted supervisor.
///
/// A launcher has a live child after spawn but before the child can materialize
/// its first attempt. Persisting the child identity and daemon job together
/// makes cancellation in that interval able to signal the exact process, while
/// the launcher id prevents a stale launcher from publishing another owner's
/// child or supervisor.
pub fn record_claimed_detached_cook_step_admission_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    launcher_id: &str,
    job_id: &str,
) -> Result<AgentTaskRunRecord> {
    apply_cook_handoff_event(
        lifecycle_store,
        &sanitize_run_id(cook_id),
        CookHandoffEvent::Admit(launcher_id, job_id),
    )
}

pub fn record_claimed_detached_cook_handoff_supervision_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    launcher_id: &str,
    pid: u32,
    start_identity: homeboy_core::process::ProcessStartIdentity,
    job_id: &str,
) -> Result<AgentTaskRunRecord> {
    let event = CookHandoffEvent::Supervise(launcher_id, pid, &start_identity, job_id);
    apply_cook_handoff_event(lifecycle_store, &sanitize_run_id(cook_id), event)
}

/// Reserve a detached Cook's first attempt within its explicitly selected
/// lifecycle roots.
pub fn reserve_detached_cook_handoff_materialization_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    attempt_run_id: &str,
) -> Result<()> {
    let (cook_id, attempt_run_id) = (sanitize_run_id(cook_id), sanitize_run_id(attempt_run_id));
    if lifecycle_store.read_record(&cook_id).is_ok() {
        let event = CookHandoffEvent::Reserve(&attempt_run_id);
        apply_cook_handoff_event(lifecycle_store, &cook_id, event)?;
    }
    Ok(())
}

pub fn cancel_reserved_detached_cook_handoff_attempt_if_cancelled_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<bool> {
    let cook_id = sanitize_run_id(cook_id);
    let Ok(parent) = lifecycle_store.read_record(&cook_id) else {
        return Ok(false);
    };
    let attempt_run_id = parent
        .detached_handoff()
        .and_then(|handoff| handoff.materializing_attempt_run_id.as_deref())
        .filter(|_| parent.state() == RunExecutionState::Cancelled);
    // The reservation makes an unindexed child reachable, but it does not give
    // parent cancellation authority to overwrite a child that already finished.
    match attempt_run_id.map(|run_id| (run_id, lifecycle_store.read_record(run_id))) {
        Some((run_id, Ok(child))) if !child.state().is_terminal() => {
            let reason = Some("detached Cook handoff cancelled");
            super::cancellation::cancel_exact_run_in_store(lifecycle_store, run_id, reason, None)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Terminalize a still-pending handoff parent inside an explicitly rooted
/// store.
///
/// The two protections that make a parent authoritative — a published Cook
/// index, and a materializing attempt whose record already exists — are read
/// from the same store the mutation lands in. Reading them ambiently would let
/// another home's index or attempt record veto, or fail to veto, a terminal
/// transition in this one.
pub fn fail_detached_cook_handoff_parent_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    reason: &str,
) -> Result<AgentTaskRunRecord> {
    let event = CookHandoffEvent::Fail(reason);
    apply_cook_handoff_event(lifecycle_store, &sanitize_run_id(cook_id), event)
}

/// Terminalize a pending parent only when the launcher that created its claim
/// exits before daemon ownership is published.
pub fn fail_claimed_detached_cook_handoff_parent_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    launcher_id: &str,
    reason: &str,
) -> Result<AgentTaskRunRecord> {
    let event = CookHandoffEvent::FailClaimed(launcher_id, reason);
    apply_cook_handoff_event(lifecycle_store, &sanitize_run_id(cook_id), event)
}

fn complete_detached_cook_handoff_parent_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    attempt_run_id: &str,
) -> Result<()> {
    let (cook_id, attempt_run_id) = (sanitize_run_id(cook_id), sanitize_run_id(attempt_run_id));
    if lifecycle_store.read_record(&cook_id).is_ok() {
        let event = CookHandoffEvent::Complete(&attempt_run_id);
        apply_cook_handoff_event(lifecycle_store, &cook_id, event)?;
    }
    Ok(())
}

/// One admission event on a detached Cook root (#18938). Which events are
/// legal in which phase is decided only by [`cook_handoff_event_admits`].
#[derive(Debug, Clone, Copy)]
pub(crate) enum CookHandoffEvent<'a> {
    /// `(launcher_id)` takes ownership of a pre-supervisor parent.
    Claim(&'a str),
    /// `(launcher_id, supervisor_job_id)` transfers custody before step start.
    Admit(&'a str, &'a str),
    /// `(launcher_id, child_pid, child_start_identity, supervisor_job_id)`.
    Supervise(&'a str, u32, &'a ProcessStartIdentity, &'a str),
    /// `(attempt_run_id)` takes custody before its Cook index is published.
    Reserve(&'a str),
    /// `(attempt_run_id)` was published; custody transfers without settling the Cook.
    Complete(&'a str),
    /// `(launcher_id, reason)`: the claimant exited before supervision.
    FailClaimed(&'a str, &'a str),
    /// `(reason)`: a live parent failed before handoff, announced.
    Fail(&'a str),
    /// `(reason)`: the admission lease lapsed, unannounced.
    Expire(&'a str),
}

/// The one `(phase, event)` legality table for a detached Cook handoff.
pub(crate) fn cook_handoff_event_admits(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    record: &AgentTaskRunRecord,
    event: CookHandoffEvent,
) -> bool {
    use CookHandoffEvent::*;
    use DetachedAdmission::*;
    let Some(handoff) = record.detached_handoff() else {
        return false;
    };
    let live = !record.state().is_terminal();
    let reserved = handoff.materializing_attempt_run_id.as_deref();
    match (&handoff.admission, event) {
        (Failed { .. }, Claim(_)) => {
            record.state() == RunExecutionState::Failed
                && lifecycle_store.read_cook_index(cook_id).is_err()
                && !is_unmaterialized_cook_admission(record)
                && reserved.is_none()
        }
        (PreSupervisor, Claim(_)) => {
            live && !(handoff.launcher_id.is_some()
                && detached_cook_launcher_is_live(record, chrono::Utc::now()))
        }
        (PreSupervisor, FailClaimed(launcher_id, _))
        | (PreSupervisor | StepAdmitted, Admit(launcher_id, _) | Supervise(launcher_id, ..)) => {
            live && handoff.launcher_id() == Some(launcher_id)
        }
        (_, Reserve(attempt_run_id)) if reserved.is_some() => reserved == Some(attempt_run_id),
        (Materialized, Reserve(_)) => true,
        // A reserved child that already ran holds custody even after the
        // parent was cancelled, so its publication still redirects the handoff.
        (_, Complete(attempt_run_id))
            if !live
                && reserved == Some(attempt_run_id)
                && materialized_child_of_cancelled_handoff(lifecycle_store, cook_id, record)
                    .as_deref()
                    == Some(attempt_run_id) =>
        {
            true
        }
        (
            PreSupervisor | StepAdmitted | Supervising | ChildAttached | Unmaterialized,
            Reserve(_),
        ) => live,
        (
            PreSupervisor | StepAdmitted | Supervising | ChildAttached | Unmaterialized,
            Complete(_),
        ) => live,
        (
            PreSupervisor | StepAdmitted | Supervising | ChildAttached | Unmaterialized,
            Fail(_) | Expire(_),
        ) => live && reserved.is_none_or(|attempt| lifecycle_store.read_record(attempt).is_err()),
        _ => false,
    }
}

/// Apply one handoff event under the store lock and return the written
/// record. A refused terminal event is a successful no-op returning the
/// current record; a refused claim, supervision or reservation is an error.
pub(crate) fn apply_cook_handoff_event(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    event: CookHandoffEvent,
) -> Result<AgentTaskRunRecord> {
    use CookHandoffEvent::*;
    let admits = |record: &AgentTaskRunRecord| {
        cook_handoff_event_admits(lifecycle_store, cook_id, record, event)
    };
    let decide = |record: &AgentTaskRunRecord, write: &SealedWrite| {
        if !admits(record) {
            return None;
        }
        let mut handoff = record.detached_handoff()?.clone();
        match event {
            Complete(attempt_run_id) => {
                handoff.admission = DetachedAdmission::Materialized;
                handoff.attempt_run_id = Some(attempt_run_id.to_owned());
                handoff.materializing_attempt_run_id = None;
                let mut prepared = record.clone();
                release_launcher_ownership(&mut prepared, write);
                prepared.set_detached_handoff(write, Some(handoff));
                prepared.updated_at = Some(now_timestamp());
                return Some(AgentTaskTransition::Advance {
                    kind: AgentTaskAdvance::DetachedHandoff,
                    prepared: Box::new(prepared),
                });
            }
            Fail(reason) | FailClaimed(_, reason) | Expire(reason) => {
                let boundary = if matches!(event, Expire(_)) {
                    DetachedFailureBoundary::AdmissionLease
                } else {
                    DetachedFailureBoundary::Launch
                };
                handoff.admission = DetachedAdmission::Failed {
                    reason: reason.to_owned(),
                    boundary,
                };
            }
            _ => {
                let mut prepared = record.clone();
                match event {
                    Claim(launcher_id) => {
                        if record.state().is_terminal() {
                            set_run_state(&mut prepared, RunExecutionState::Queued);
                            prepared.lifecycle.execution.finished_at = None;
                            handoff.admission = DetachedAdmission::PreSupervisor;
                        }
                        handoff.launcher_id = Some(launcher_id.to_owned());
                        record_launcher_custody(&mut handoff);
                    }
                    Admit(_, job_id) => {
                        handoff.admission = DetachedAdmission::StepAdmitted;
                        handoff.supervisor_job_id = Some(job_id.to_owned());
                        release_launcher_ownership(&mut prepared, write);
                    }
                    Supervise(_, pid, identity, job_id) => {
                        release_launcher_ownership(&mut prepared, write);
                        handoff.admission = DetachedAdmission::Supervising;
                        handoff.child = Some(ProcessOwner {
                            pid,
                            start_identity: Some(identity.clone()),
                            boot_id: homeboy_core::process::boot_id(),
                        });
                        handoff.supervisor_job_id = Some(job_id.to_owned());
                    }
                    Reserve(attempt_run_id)
                        if handoff.materializing_attempt_run_id.is_none()
                            && handoff.admission != DetachedAdmission::Materialized =>
                    {
                        handoff.materializing_attempt_run_id = Some(attempt_run_id.to_owned());
                        release_launcher_ownership(&mut prepared, write);
                        if let Some(admission) = handoff.unmaterialized.as_mut() {
                            admission.state = UnmaterializedAdmissionState::Materializing;
                            admission.reason = format!("materializing attempt {attempt_run_id}");
                        }
                    }
                    _ => {}
                }
                prepared.set_detached_handoff(write, Some(handoff));
                prepared.updated_at = Some(now_timestamp());
                return Some(AgentTaskTransition::Advance {
                    kind: AgentTaskAdvance::DetachedHandoff,
                    prepared: Box::new(prepared),
                });
            }
        }
        Some(AgentTaskTransition::EndDetachedHandoff {
            handoff,
            metadata: Default::default(),
        })
    };
    let record = lifecycle_store.transition_when(cook_id, decide)?;
    let (message, existing) = match (record, event) {
        (Some(record), _) => {
            // Explicit handoff failures own the terminal announcement. Lease expiry
            // only retires a parent anchor and must not consume its notification claim.
            if matches!(event, Fail(_) | FailClaimed(..)) {
                crate::agent_task_service::finish_cook_terminal(lifecycle_store, cook_id)?;
            }
            return Ok(record);
        }
        (None, Claim(_)) => (
            "detached Cook handoff is already owned or has advanced",
            lifecycle_store.read_record_bounded(cook_id).ok(),
        ),
        (None, Admit(..) | Supervise(..)) => (
            "detached Cook handoff is not owned by this launcher or has advanced",
            lifecycle_store.read_record(cook_id).ok(),
        ),
        (None, Reserve(_)) => (
            "detached Cook handoff was cancelled or terminal before its attempt could materialize",
            None,
        ),
        // A protected parent is a successful no-op.
        (None, _) => return lifecycle_store.read_record(cook_id),
    };
    // The one rejection error for a refused claim, supervision or reservation.
    let mut error =
        Error::validation_invalid_argument("cook_id", message, Some(cook_id.to_string()), None);
    let Some(record) = existing else {
        return Err(error);
    };
    let handoff = record.detached_handoff();
    let details = &mut error.details;
    details["handoff_state"] = json!(record
        .detached_admission()
        .map(DetachedAdmission::handoff_label));
    details["admission_state"] = json!(record.detached_admission().map(DetachedAdmission::label));
    details["run_state"] = json!(format!("{:?}", record.state()));
    if let Supervise(launcher_id, ..) = event {
        details["expected_launcher_id"] = json!(launcher_id);
        details["actual_launcher_id"] = json!(handoff.and_then(DetachedHandoff::launcher_id));
        details["attempt_run_id"] =
            json!(handoff.and_then(|handoff| handoff.attempt_run_id.as_deref()));
        details["reason"] = json!(record
            .detached_admission()
            .and_then(DetachedAdmission::reason));
    } else {
        details["launcher_id"] = json!(handoff.and_then(DetachedHandoff::launcher_id));
        details["launcher_live"] =
            json!(detached_cook_launcher_is_live(&record, chrono::Utc::now()));
    }
    Err(error)
}

/// A handoff transfer moves custody to the supervisor or child attempt it
/// records. The process that ran the parent until then (the launcher or the
/// admission step) is no longer its owner, so its pid stops being evidence
/// about the parent's liveness (#19561).
fn release_launcher_ownership(parent: &mut AgentTaskRunRecord, write: &SealedWrite) {
    parent.release_run_owner(write, super::RunOwnerRole::Runner);
}

/// Return custody of a reconciler-cancelled handoff parent to the child attempt
/// that already ran (#19561, #19621).
///
/// The child is decided by [`materialized_child_of_cancelled_handoff`]; the
/// fence already lets it through, and recovery persists that answer. Recording the
/// child as the materialized attempt hands the decision to the Cook index's
/// mission fence, as for any materialized Cook; an operator-fenced mission
/// stays retired. Returns whether the parent was reopened.
pub fn reopen_cancelled_detached_cook_handoff_for_candidate_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<bool> {
    let cook_id = sanitize_run_id(cook_id);
    lifecycle_store.with_store_lock(|| {
        let Ok(parent) = lifecycle_store.read_record(&cook_id) else {
            return Ok(false);
        };
        let Some(child_run_id) =
            materialized_child_of_cancelled_handoff(lifecycle_store, &cook_id, &parent)
        else {
            return Ok(false);
        };
        let reopened = lifecycle_store.transition_when(&cook_id, |stored, write| {
            let mut handoff = stored.detached_handoff()?.clone();
            handoff.admission = DetachedAdmission::Materialized;
            handoff.attempt_run_id = Some(child_run_id.clone());
            handoff.materializing_attempt_run_id = None;
            let mut parent = stored.clone();
            parent.set_detached_handoff(write, Some(handoff));
            release_launcher_ownership(&mut parent, write);
            parent.updated_at = Some(now_timestamp());
            Some(AgentTaskTransition::Advance {
                kind: AgentTaskAdvance::DetachedHandoff,
                prepared: Box::new(parent),
            })
        })?;
        Ok(reopened.is_some())
    })
}

/// A detached Cook parent is admission state, never an executable queued plan.
/// A terminal root that never handed off still reports its pending admission.
pub fn has_pending_detached_cook_handoff(record: &AgentTaskRunRecord) -> bool {
    record.detached_admission().is_some_and(|admission| {
        !matches!(
            admission,
            DetachedAdmission::Materialized | DetachedAdmission::Failed { .. }
        )
    })
}

pub fn detached_cook_admission_is_live(
    record: &AgentTaskRunRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let Some(handoff) = record.detached_handoff() else {
        return false;
    };
    // A reserved child attempt holds custody from reservation on, exactly as a
    // materialized one does: the launcher exits by design and the root settles
    // from its attempt, never by reaping a dead launcher pid (#19561).
    if handoff.materializing_attempt_run_id.is_some() {
        return !record.state().is_terminal();
    }
    match handoff.admission {
        DetachedAdmission::Supervising | DetachedAdmission::StepAdmitted => true,
        DetachedAdmission::Unmaterialized => {
            record.state() == RunExecutionState::Queued
                && handoff
                    .unmaterialized
                    .as_ref()
                    .is_some_and(|admission| admission.state.is_waiting())
        }
        DetachedAdmission::ChildAttached => {
            detached_process_is_live(handoff.child.as_ref(), handoff, now)
        }
        DetachedAdmission::PreSupervisor => detached_cook_launcher_is_live(record, now),
        // Custody moved to the attempt; the root's own step exits by design
        // and the root settles from its attempt, never by reaping (#19515).
        DetachedAdmission::Materialized => !record.state().is_terminal(),
        DetachedAdmission::Failed { .. } => false,
    }
}

pub fn has_expired_detached_cook_admission(
    record: &AgentTaskRunRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    has_pending_detached_cook_handoff(record)
        && !detached_cook_admission_is_live(record, now)
        && !has_orphaned_unmaterialized_cook_admission(record)
}

/// An unmaterialized Cook admission an exact execution step claimed, whose
/// step process has since exited before any attempt materialized (#18377).
///
/// The admission is durable daemon work, not the step's (or the submitting
/// CLI's) property: the claim records the step pid only so a live step is not
/// superseded. Once that process is gone, nothing has executed on the Cook's
/// behalf, so the admission goes back to the daemon's queue instead of
/// expiring as an ownerless detached handoff.
pub fn has_orphaned_unmaterialized_cook_admission(record: &AgentTaskRunRecord) -> bool {
    record.detached_handoff().is_some_and(|handoff| {
        handoff.admission == DetachedAdmission::Unmaterialized
            && handoff.materializing_attempt_run_id.is_none()
    }) && record.state() == RunExecutionState::Running
        && record.current_execution_intent_id().is_some()
        && !record.has_live_execution_step_owner()
        && !record.owner_process_is_running()
}

/// Return an orphaned unmaterialized Cook admission to the daemon-drained
/// admission queue under a fresh execution intent. Returns whether it was
/// requeued; a live step owner, a materializing attempt, or a published Cook
/// index leaves the record untouched.
pub fn requeue_orphaned_unmaterialized_cook_admission_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<bool> {
    let cook_id = sanitize_run_id(cook_id);
    if !has_orphaned_unmaterialized_cook_admission(&lifecycle_store.read_record(&cook_id)?) {
        return Ok(false);
    }
    // The crash-released subject lock is the exact step's side-effect
    // boundary: while anything still holds it, the admission is owned.
    let Some(_subject_lock) =
        crate::agent_task_service::try_execution_subject_lock_in_store(lifecycle_store, &cook_id)?
    else {
        return Ok(false);
    };
    let mut intent_error = None;
    let requeued = lifecycle_store.transition_when(&cook_id, |stored, write| {
        if !has_orphaned_unmaterialized_cook_admission(stored) {
            return None;
        }
        let mut prepared = stored.clone();
        reset_for_requeue(&mut prepared, write);
        let reason =
            "execution step exited before the Cook materialized; requeued for daemon admission";
        let admission = prepared.unmaterialized_admission_mut(write)?;
        admission.state = UnmaterializedAdmissionState::Queued;
        admission.reason = reason.to_string();
        prepared.updated_at = Some(now_timestamp());
        let not_before = Some((chrono::Utc::now() + chrono::Duration::seconds(2)).to_rfc3339());
        if let Err(error) = crate::agent_task_service::prepare_execution_intent(
            lifecycle_store,
            &mut prepared,
            write,
            not_before,
        ) {
            intent_error = Some(error);
            return None;
        }
        Some(AgentTaskTransition::Advance {
            kind: AgentTaskAdvance::Requeue,
            prepared: Box::new(prepared),
        })
    })?;
    if let Some(error) = intent_error {
        return Err(error);
    }
    Ok(requeued.is_some())
}

/// Expire a detached Cook's admission lease inside an explicitly rooted store.
///
/// The liveness read and the terminal handoff write share one store, so an
/// expiry decided from one queue's evidence can never terminalize a parent
/// admission in another. Liveness itself is computed from the record and the
/// process table, both of which are already root-free.
pub fn expire_detached_cook_admission_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<bool> {
    let record = lifecycle_store.read_record(cook_id)?;
    if !has_expired_detached_cook_admission(&record, chrono::Utc::now()) {
        return Ok(false);
    }
    // Expiring a family parent is bookkeeping, not a failed launch owned by
    // this observer. Do not settle or announce a separate Cook for the anchor.
    let reason =
        "detached Cook admission lease expired before child or supervisor ownership attached";
    let event = CookHandoffEvent::Expire(reason);
    let terminal = apply_cook_handoff_event(lifecycle_store, &sanitize_run_id(cook_id), event)?;
    Ok(terminal.state() == RunExecutionState::Failed
        && matches!(
            terminal.detached_admission(),
            Some(DetachedAdmission::Failed { .. })
        ))
}

/// Build the canonical decision for a run this controller is about to execute
/// itself. Identity is read off the plan's own workspace so the durable record
/// names the same checkout the run operates on.
fn controller_local_placement_decision(
    plan: &AgentTaskPlan,
) -> homeboy_lab_contract::ExecutionPlacementDecision {
    let workspace_root = plan
        .tasks
        .first()
        .and_then(|task| task.workspace.root.as_deref());
    // `local_override` is the preflight record of an operator's explicit
    // `--placement local`. Carrying it here is what gives a locally-created run
    // an authorized owner rather than a merely-default one.
    let requested = if homeboy_core::resource_policy_context::captured_context()
        .is_some_and(|context| context.local_override)
    {
        homeboy_lab_contract::Placement::Local
    } else {
        homeboy_lab_contract::Placement::Auto
    };
    homeboy_lab_contract::ExecutionPlacementDecision::controller_local(
        homeboy_lab_contract::CONTROLLER_LOCAL_SUBMISSION_POLICY_ID,
        "v1",
        homeboy_lab_contract::ExecutionPlacementIdentity {
            repository: workspace_root
                .and_then(|root| std::path::Path::new(root).file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "controller-local".to_string()),
            workspace: workspace_root
                .map(str::to_string)
                .unwrap_or_else(|| "controller-local".to_string()),
            task: plan
                .tasks
                .first()
                .map(|task| task.task_id.clone())
                .unwrap_or_else(|| plan.plan_id.clone()),
            candidate: None,
            base: None,
        },
        requested,
    )
}

/// Append a provider-verified placement outcome to the durable run without
/// re-evaluating policy.
///
/// `routed` is the decision of the route that executed the run. It is offered
/// to the record's placement owner first, so a run submitted before routing
/// (#11600) carries the decision its outcome is verified against. A decision
/// id the record did not adopt is a stale/replayed attempt and fails closed.
pub fn record_execution_placement_outcome(
    run_id: &str,
    routed: &homeboy_lab_contract::ExecutionPlacementDecision,
    outcome: homeboy_lab_contract::ExecutionPlacementOutcome,
) -> Result<()> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    record_execution_placement_outcome_in_store(&lifecycle_store, run_id, routed, outcome)
}

/// Append a provider-verified placement outcome inside an explicitly rooted
/// store.
///
/// The decision this outcome is checked against and the record it is appended
/// to are read and written through the same store. Reading the decision
/// ambiently would let another home's routing decide whether a verified
/// execution here is a stale replay, and would fail closed or open on evidence
/// that never described this run.
pub fn record_execution_placement_outcome_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    routed: &homeboy_lab_contract::ExecutionPlacementDecision,
    outcome: homeboy_lab_contract::ExecutionPlacementOutcome,
) -> Result<()> {
    let mut record = lifecycle_store.read_record(&sanitize_run_id(run_id))?;
    lifecycle_store.advance_record(
        &mut record,
        AgentTaskAdvance::ExecutionPlacement,
        |record, write| {
            record.adopt_execution_placement(
                write,
                routed.clone(),
                ExecutionPlacementSource::Route,
            );
            let decision = record.execution_placement_decision().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "execution_placement_decision",
                    "durable run has no canonical placement decision",
                    Some(run_id.to_string()),
                    None,
                )
            })?;
            if decision
                .outcome(outcome.effective, outcome.runner_id.clone())
                .as_ref()
                != Some(&outcome)
            {
                return Err(Error::validation_invalid_argument(
                    "execution_placement_outcome",
                    "verified placement outcome contradicts the durable routing decision",
                    Some(run_id.to_string()),
                    None,
                ));
            }
            record.metadata["execution_placement_outcome"] = serde_json::to_value(outcome)
                .map_err(|error| {
                    Error::internal_json(
                        error.to_string(),
                        Some("serialize placement outcome".to_string()),
                    )
                })?;
            Ok(())
        },
    )
}

/// `transition_execution_placement_for_continuation` against an explicitly
/// rooted lifecycle store.
pub fn transition_execution_placement_for_continuation_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    replacement: homeboy_lab_contract::ExecutionPlacementDecision,
) -> Result<()> {
    use homeboy_lab_contract::ExecutionPlacementRequirement;

    let mut record = lifecycle_store.read_record(&sanitize_run_id(run_id))?;
    let prior = record
        .execution_placement_decision()
        .cloned()
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "execution_placement_decision",
                "durable run has no canonical placement decision",
                Some(run_id.to_string()),
                None,
            )
        })?;
    let pre_provider_failure = record.metadata["pre_execution_failure"].is_object()
        && record.metadata["provider_executions"]
            .as_array()
            .is_none_or(Vec::is_empty);
    if prior.required == ExecutionPlacementRequirement::Lab
        || !replacement.permits_local_execution()
        || !pre_provider_failure
        || prior.identity != replacement.identity
        || prior.policy_id != replacement.policy_id
        || prior.policy_revision != replacement.policy_revision
        || record.metadata["execution_placement_transition"].is_object()
        || record.metadata["transport_admission_reset"].is_object()
    {
        return Err(Error::validation_invalid_argument(
            "placement",
            "explicit local continuation is permitted once after a pre-provider failure from a non-Lab-required placement with the same execution identity",
            Some(run_id.to_string()),
            None,
        ));
    }

    let replacement_decision_id = replacement.decision_id.clone();
    lifecycle_store.advance_record(
        &mut record,
        AgentTaskAdvance::ExecutionPlacement,
        |record, write| {
            record.adopt_execution_placement(
                write,
                replacement,
                ExecutionPlacementSource::LocalContinuation,
            );
            record.metadata["execution_placement_outcome"] = Value::Null;
            record.metadata["execution_placement_transition"] = json!({
                "kind": "explicit_local_continuation",
                "prior_decision_id": prior.decision_id,
                "replacement_decision_id": replacement_decision_id,
                "reason": "pre_provider_failure",
            });
            // This is a one-shot admission reset, not a retry-budget reset. The
            // replacement run consumes it by receiving a new transport identity.
            record.metadata["transport_admission_reset"] = json!({
                "kind": "placement_transition",
                "prior_decision_id": prior.decision_id,
                "replacement_decision_id": replacement_decision_id,
                "reason": "explicit_local_continuation_after_pre_provider_failure",
            });
            Ok(())
        },
    )
}

#[cfg(test)]
mod execution_placement_tests {

    /// Tests are the entry point for their own unit of work, so the store
    /// resolves once here (#7505).
    fn test_lifecycle_store() -> crate::agent_task_lifecycle::AgentTaskLifecycleStore {
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .expect("lifecycle store")
    }
    use super::*;
    use homeboy_lab_contract::{
        EffectiveExecutionPlacement, ExecutionPlacementFallback, ExecutionPlacementIdentity,
        ExecutionPlacementOverrideAuthorization, ExecutionPlacementRequirement,
        ExecutionPlacementRunnerSelection, Placement, RunnerSelectionSource,
    };

    fn decision() -> homeboy_lab_contract::ExecutionPlacementDecision {
        homeboy_lab_contract::ExecutionPlacementDecision::new(
            "test-policy",
            "1",
            ExecutionPlacementIdentity {
                repository: "repo".to_string(),
                workspace: "workspace".to_string(),
                task: "task".to_string(),
                candidate: Some("candidate-a".to_string()),
                base: Some("base-a".to_string()),
            },
            Placement::Lab,
            ExecutionPlacementRequirement::Lab,
            EffectiveExecutionPlacement::Lab,
            Some(ExecutionPlacementRunnerSelection {
                runner_id: "lab-a".to_string(),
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

    fn local_continuation(
        prior: &homeboy_lab_contract::ExecutionPlacementDecision,
    ) -> homeboy_lab_contract::ExecutionPlacementDecision {
        homeboy_lab_contract::ExecutionPlacementDecision::new(
            prior.policy_id.clone(),
            prior.policy_revision.clone(),
            prior.identity.clone(),
            Placement::Local,
            ExecutionPlacementRequirement::Either,
            EffectiveExecutionPlacement::Local,
            None,
            ExecutionPlacementFallback {
                local_allowed: false,
                reason: None,
            },
            ExecutionPlacementOverrideAuthorization {
                authorized: true,
                authority: Some("operator --placement local".to_string()),
            },
        )
    }

    #[test]
    fn explicit_local_continuation_replaces_only_pre_provider_auto_lab_placement() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let plan = super::super::tests::test_plan();
            let lab = decision();
            let prior = homeboy_lab_contract::ExecutionPlacementDecision::new(
                lab.policy_id,
                lab.policy_revision,
                lab.identity,
                Placement::Auto,
                ExecutionPlacementRequirement::Either,
                EffectiveExecutionPlacement::Lab,
                lab.runner,
                ExecutionPlacementFallback {
                    local_allowed: true,
                    reason: None,
                },
                lab.override_authorization,
            );
            submit_plan_with_runtime_admission_in_store(
                &AgentTaskLifecycleStore::from_environment().unwrap(),
                &plan,
                Some("local-continuation"),
                execution_runner_id(),
                None,
                None,
                |_| Ok(json!({})),
            )
            .expect("submit routed Lab attempt");
            AgentTaskLifecycleStore::from_environment()
                .unwrap()
                .adopt_execution_placement(
                    "local-continuation",
                    &prior,
                    ExecutionPlacementSource::Route,
                )
                .expect("route the attempt");
            record_pre_execution_failure(
                "local-continuation",
                &plan,
                "lab_handoff_preacceptance",
                &Error::internal_unexpected("Lab disconnected before provider start"),
            )
            .expect("record pre-provider failure");

            let replacement = local_continuation(&prior);
            let mut stale_identity = prior.identity.clone();
            stale_identity.candidate = Some("candidate-b".to_string());
            let stale = homeboy_lab_contract::ExecutionPlacementDecision::new(
                prior.policy_id.clone(),
                prior.policy_revision.clone(),
                stale_identity,
                Placement::Local,
                ExecutionPlacementRequirement::Either,
                EffectiveExecutionPlacement::Local,
                None,
                ExecutionPlacementFallback {
                    local_allowed: false,
                    reason: None,
                },
                ExecutionPlacementOverrideAuthorization {
                    authorized: true,
                    authority: Some("operator --placement local".to_string()),
                },
            );
            transition_execution_placement_for_continuation_in_store(
                &test_lifecycle_store(),
                "local-continuation",
                stale,
            )
            .expect_err("a stale placement decision is rejected");
            transition_execution_placement_for_continuation_in_store(
                &test_lifecycle_store(),
                "local-continuation",
                replacement.clone(),
            )
            .expect("explicit local continuation is authorized");

            let record = status("local-continuation").expect("read transitioned attempt");
            assert_eq!(record.execution_placement_decision(), Some(&replacement));
            assert_eq!(
                record.metadata["execution_placement_transition"]["prior_decision_id"],
                prior.decision_id
            );
            assert_eq!(
                record.metadata["transport_admission_reset"]["replacement_decision_id"],
                replacement.decision_id
            );
            transition_execution_placement_for_continuation_in_store(
                &test_lifecycle_store(),
                "local-continuation",
                replacement,
            )
            .expect_err("the placement transition cannot mint another admission reset");
        });
    }

    #[test]
    fn explicit_local_continuation_rejects_lab_required_policy() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let plan = super::super::tests::test_plan();
            let prior = decision();
            submit_plan_with_runtime_admission_in_store(
                &AgentTaskLifecycleStore::from_environment().unwrap(),
                &plan,
                Some("lab-only-continuation"),
                execution_runner_id(),
                None,
                None,
                |_| Ok(json!({})),
            )
            .expect("submit Lab-required attempt");
            AgentTaskLifecycleStore::from_environment()
                .unwrap()
                .adopt_execution_placement(
                    "lab-only-continuation",
                    &prior,
                    ExecutionPlacementSource::Route,
                )
                .expect("route the attempt");
            record_pre_execution_failure(
                "lab-only-continuation",
                &plan,
                "lab_handoff_preacceptance",
                &Error::internal_unexpected("Lab disconnected before provider start"),
            )
            .expect("record pre-provider failure");

            let error = transition_execution_placement_for_continuation_in_store(
                &test_lifecycle_store(),
                "lab-only-continuation",
                local_continuation(&prior),
            )
            .expect_err("Lab-required policy fails closed");
            assert!(error.message.contains("non-Lab-required"));
            assert_eq!(
                status("lab-only-continuation")
                    .expect("read unchanged attempt")
                    .execution_placement_decision(),
                Some(&prior)
            );
        });
    }

    #[test]
    fn verified_outcome_keeps_one_decision_identity_and_stale_outcomes_fail_closed() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let plan = super::super::tests::test_plan();
            let placement = decision();
            submit_plan_with_runtime_admission_in_store(
                &AgentTaskLifecycleStore::from_environment().unwrap(),
                &plan,
                Some("placement-run"),
                execution_runner_id(),
                None,
                None,
                |_| Ok(json!({ "runtime": "test" })),
            )
            .expect("submit plan");
            AgentTaskLifecycleStore::from_environment()
                .unwrap()
                .adopt_execution_placement(
                    "placement-run",
                    &placement,
                    ExecutionPlacementSource::Route,
                )
                .expect("route the attempt");
            assert_eq!(
                status("placement-run")
                    .expect("status")
                    .execution_placement_decision(),
                Some(&decision())
            );
            record_execution_placement_outcome(
                "placement-run",
                &decision(),
                decision()
                    .outcome(EffectiveExecutionPlacement::Lab, Some("lab-a".to_string()))
                    .expect("Lab is authorized"),
            )
            .expect("record verified outcome");
            let status = status("placement-run").expect("status");
            assert_eq!(
                status.metadata["execution_placement_outcome"]["decision_id"],
                decision().decision_id
            );
            let error = record_execution_placement_outcome(
                "placement-run",
                &decision(),
                homeboy_lab_contract::ExecutionPlacementOutcome {
                    decision_id: "stale".to_string(),
                    effective: EffectiveExecutionPlacement::Local,
                    runner_id: None,
                },
            )
            .expect_err("reject a stale or contradictory outcome");
            assert_eq!(error.code, ErrorCode::ValidationInvalidArgument);
        });
    }

    #[test]
    fn a_plan_without_a_routing_decision_persists_a_canonical_local_one() {
        // The originating defect in #11600: an explicitly local Cook submitted
        // a plan that had never been routed anywhere, so nothing wrote a
        // canonical decision and `execution_placement_decision` stayed null.
        // Retry then could not decode the owner of the run it was recovering.
        homeboy_core::test_support::with_isolated_home(|_| {
            let plan = super::super::tests::test_plan();
            let record = submit_plan_with_runtime_admission_in_store(
                &AgentTaskLifecycleStore::from_environment().unwrap(),
                &plan,
                Some("local-run"),
                execution_runner_id(),
                None,
                None,
                |_| Ok(json!({ "runtime": "test" })),
            )
            .expect("submit plan");

            let decision = record
                .execution_placement_decision()
                .cloned()
                .expect("a controller-local run records a canonical decision");
            assert!(decision.is_submission_stamp());
            assert_eq!(decision.selected, EffectiveExecutionPlacement::Local);
            assert!(decision.runner.is_none());
            assert!(decision.permits_local_execution());
            assert_eq!(load_plan(&record.run_id).expect("durable plan"), plan);

            // The whole point of recording it: the local outcome now verifies.
            record_execution_placement_outcome(
                "local-run",
                &decision,
                decision
                    .outcome(EffectiveExecutionPlacement::Local, None)
                    .expect("a controller-local decision authorizes a local outcome"),
            )
            .expect("record verified local outcome");
        });
    }

    #[test]
    fn a_submission_stamp_is_superseded_by_the_routing_decision_that_verified_it() {
        // The stamp exists so a purely local run has an owner. It is derived,
        // not routed, so when routing later produces its own decision for the
        // same run the routed one wins — otherwise the stamp would collide with
        // the outcome it was introduced to make recordable.
        homeboy_core::test_support::with_isolated_home(|_| {
            let plan = super::super::tests::test_plan();
            submit_plan_with_runtime_admission_in_store(
                &AgentTaskLifecycleStore::from_environment().unwrap(),
                &plan,
                Some("stamped-run"),
                execution_runner_id(),
                None,
                None,
                |_| Ok(json!({})),
            )
            .expect("submit plan");
            let stamped = store::read_record("stamped-run").expect("read record");
            assert_eq!(
                stamped
                    .execution_placement_decision()
                    .map(|d| d.policy_id.as_str()),
                Some(homeboy_lab_contract::CONTROLLER_LOCAL_SUBMISSION_POLICY_ID)
            );

            let routed = homeboy_lab_contract::ExecutionPlacementDecision::controller_local(
                "lab-route-contract",
                "v1",
                ExecutionPlacementIdentity {
                    repository: "homeboy".to_string(),
                    workspace: "/workspace/homeboy".to_string(),
                    task: "routed-task".to_string(),
                    candidate: None,
                    base: None,
                },
                Placement::Local,
            );
            record_execution_placement_outcome(
                "stamped-run",
                &routed,
                routed
                    .outcome(EffectiveExecutionPlacement::Local, None)
                    .expect("local outcome"),
            )
            .expect("the routed decision now owns the record");
        });
    }
}

// `submit_plan_with_runtime_admission_on_runner_with_metadata` lived here. Its
// only caller was the retry admission, which now calls
// `submit_plan_with_runtime_admission_in_store` with the store it was handed
// rather than resolving a second one from the environment (#7505).
//
// `submit_plan_with_runtime_admission_on_runner` lived here too, and went the
// same way for a weaker reason: it never had a caller at all. It resolved a
// root from the environment and passed it to
// `submit_plan_with_runtime_admission_in_store` with an explicit
// `execution_runner_id`, which is what every remaining caller already does with
// the store it was handed (#7505).

pub(crate) fn submit_plan_with_runtime_admission_in_store<F>(
    lifecycle_store: &AgentTaskLifecycleStore,
    plan: &AgentTaskPlan,
    requested_run_id: Option<&str>,
    execution_runner_id: Option<String>,
    submission_metadata: Option<serde_json::Map<String, Value>>,
    admission_status: Option<&dyn Fn(&str) -> Option<Value>>,
    admit_runtime: F,
) -> Result<AgentTaskRunRecord>
where
    F: FnOnce(&str) -> Result<Value>,
{
    submit_plan_with_runtime_admission_in_store_optional(
        lifecycle_store,
        plan,
        requested_run_id,
        execution_runner_id,
        submission_metadata,
        None,
        admission_status,
        Some(admit_runtime),
        None,
        None,
    )
}

/// Submit a Cook attempt whose record inherits `mission_placement`, the
/// mission's recorded Lab dispatch decision, in its first commit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_cook_attempt_in_store<F>(
    lifecycle_store: &AgentTaskLifecycleStore,
    plan: &AgentTaskPlan,
    run_id: &str,
    execution_runner_id: Option<String>,
    submission_metadata: serde_json::Map<String, Value>,
    mission_placement: Option<&homeboy_lab_contract::ExecutionPlacementDecision>,
    admission_status: Option<&dyn Fn(&str) -> Option<Value>>,
    admit_runtime: F,
) -> Result<AgentTaskRunRecord>
where
    F: FnOnce(&str) -> Result<Value>,
{
    submit_plan_with_runtime_admission_in_store_optional(
        lifecycle_store,
        plan,
        Some(run_id),
        execution_runner_id,
        Some(submission_metadata),
        mission_placement,
        admission_status,
        Some(admit_runtime),
        None,
        None,
    )
}

/// Seed a queued run record for tests that exercise discovery over many runs.
///
/// Persists the same record, plan, and index entries as [`submit_plan`] but
/// skips controller-runtime admission, which costs tens of milliseconds per
/// run and is irrelevant to discovery. Fixtures that submit a thousand runs
/// otherwise spend a minute in admission and exceed CI test deadlines.
#[cfg(any(test, feature = "test-support"))]
pub fn seed_queued_run_for_tests(
    plan: &AgentTaskPlan,
    requested_run_id: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    submit_plan_with_runtime_admission_in_store_without_runtime(
        &lifecycle_store,
        plan,
        requested_run_id,
    )
}

fn submit_plan_with_runtime_admission_in_store_without_runtime(
    lifecycle_store: &AgentTaskLifecycleStore,
    plan: &AgentTaskPlan,
    requested_run_id: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    submit_plan_with_runtime_admission_in_store_optional::<fn(&str) -> Result<Value>>(
        lifecycle_store,
        plan,
        requested_run_id,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn submit_plan_with_runtime_admission_in_store_optional<F>(
    lifecycle_store: &AgentTaskLifecycleStore,
    plan: &AgentTaskPlan,
    requested_run_id: Option<&str>,
    execution_runner_id: Option<String>,
    submission_metadata: Option<serde_json::Map<String, Value>>,
    mission_placement: Option<&homeboy_lab_contract::ExecutionPlacementDecision>,
    admission_status: Option<&dyn Fn(&str) -> Option<Value>>,
    admit_runtime: Option<F>,
    detached_handoff: Option<DetachedHandoff>,
    retry_preparation: Option<crate::agent_task_service::RetryPreparation>,
) -> Result<AgentTaskRunRecord>
where
    F: FnOnce(&str) -> Result<Value>,
{
    let workspace_claim_store = lifecycle_store.workspace_claim_store();
    let mut normalized_plan = plan.clone();
    if ["HOMEBOY_CALLER_CONTEXT", "HOMEBOY_REQUESTER"]
        .iter()
        .any(|key| {
            std::env::var(key)
                .ok()
                .is_some_and(|value| !value.trim().is_empty())
        })
    {
        let context = crate::caller_context::capture(
            normalized_plan
                .metadata
                .get("client_context")
                .cloned()
                .unwrap_or_else(|| json!({})),
        )?;
        normalized_plan.metadata["client_context"] = context;
    }
    if normalized_plan.workspace_identity.is_none() {
        normalized_plan.workspace_identity = identity_for_plan(&normalized_plan)?;
    }
    let run_id = requested_run_id
        .map(sanitize_run_id)
        .unwrap_or_else(default_run_id);
    if let Ok(existing) = lifecycle_store.read_record_bounded(&run_id) {
        if existing.execution_scheduling().is_some() && !existing.state().is_terminal() {
            let current_job = std::env::var(homeboy_core::daemon::step_job::STEP_JOB_ID_ENV).ok();
            let pid = std::process::id();
            let authorized = if let Some(owner) = existing.current_execution_step_process() {
                existing.state() == RunExecutionState::Running
                    && owner.pid == pid
                    && owner.job_id == current_job
                    && owner.process_start_identity
                        == homeboy_core::process::process_start_identity(pid)
                            .map_err(Error::internal_unexpected)?
            } else {
                false
            };
            if !authorized {
                return Err(Error::validation_invalid_argument("run_id",
                    "execution intent owns this run; observe its canonical step instead of submitting it again",
                    Some(run_id), None));
            }
        }
    }
    if let Some(identity) = normalized_plan.workspace_identity.clone() {
        normalized_plan.workspace_owner_lease = Some(register_local_workspace_owner_in_store(
            &workspace_claim_store,
            identity,
            &run_id,
        )?);
        normalized_plan.workspace_lifecycle_revision = normalized_plan
            .workspace_owner_lease
            .as_ref()
            .expect("registered owner lease")
            .lifecycle_revision;
    }
    let plan = &normalized_plan;
    let plan_path = match lifecycle_store.write_controller_plan(&run_id, plan) {
        Ok(path) => path,
        Err(error) => {
            if let Some(lease) = plan.workspace_owner_lease.as_ref() {
                let _ = release_local_workspace_owner_in_store(&workspace_claim_store, lease);
            }
            return Err(error);
        }
    };

    let mut metadata = json!({
        "task_count": plan.tasks.len(),
        "max_concurrency": plan.options.max_concurrency,
        "provider_run_ids": [],
        "controller_identity": homeboy_core::build_identity::current().display,
        "lifecycle_schema": RUN_LIFECYCLE_RECORD_SCHEMA,
        "note": "submitted tasks are durable; provider run ids are recorded after an executor returns them as generic artifacts or evidence refs"
    });
    // Persist compact ownership and attribution independently of the plan file.
    if let Some(context) = plan.metadata.get("client_context") {
        let mut projection = serde_json::Map::new();
        for field in ["caller_context", "requester"] {
            if let Some(value) = context.get(field) {
                projection.insert(field.into(), value.clone());
            }
        }
        metadata["client_context"] = Value::Object(projection);
    }
    if let Some(identity) = plan.metadata.get("cook_repository_identity") {
        metadata["cook_repository_identity"] = identity.clone();
    }
    let activity_contexts = plan
        .tasks
        .iter()
        .map(|task| {
            json!({
                "task_url": task.workspace.task_url.clone().or_else(|| task.source_refs.iter().find(|source| source.kind == "task").or_else(|| task.source_refs.first()).map(|source| source.uri.clone())),
                "repository": task.workspace.task_url.as_deref().or_else(|| task.source_refs.iter().find(|source| source.kind == "task").or_else(|| task.source_refs.first()).map(|source| source.uri.as_str())).and_then(|url| url.split("github.com/").nth(1)).and_then(|path| { let mut segments = path.split('/'); Some(format!("{}/{}", segments.next()?, segments.next()?)) }),
                "worktree": task.workspace.root,
            })
        })
        .collect::<Vec<_>>();
    if let Some(context) = activity_contexts.first() {
        // Keep the original single-task context readable for mixed-version
        // consumers while publishing every identity in the additive array.
        metadata["activity_context"] = context.clone();
        metadata["activity_contexts"] = json!(activity_contexts);
    }
    // Discovery is a read over lifecycle records, so retain the branch scope
    // carried by the submitted plan instead of depending on later worktree
    // materialization metadata.
    if let Some(branch) = plan.tasks.first().and_then(|task| {
        task.workspace.branch.as_deref().or_else(|| {
            crate::agent_task::WorkspaceEvidence::LogicalBranch
                .get(&task.metadata)
                .and_then(Value::as_str)
        })
    }) {
        metadata["branch"] = json!(branch);
    }
    let acceptance_requirement = plan
        .metadata
        .get("acceptance")
        .cloned()
        .and_then(|value| serde_json::from_value::<AgentTaskAcceptanceRequirement>(value).ok());
    if let Some(requirement) = acceptance_requirement {
        validate_acceptance_requirement(&requirement)?;
        metadata["acceptance_requirement"] =
            serde_json::to_value(requirement).expect("acceptance requirement is serializable");
    }
    let mut bound_job_id = None;
    if let Some(runner_id) = execution_runner_id.as_deref() {
        if let Some(execution_context) =
            homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::from_direct_daemon_child_environment(
                runner_id,
            )?
        {
            project_runner_execution_context(&mut metadata, &execution_context)?;
            bound_job_id = Some(execution_context.runner_job_id().to_owned());
        }
    }
    // The placement decision this submission offers the record, its only
    // owner. A Cook attempt inherits its mission's; a routed run's route
    // offers its decision to the record after submission.
    let offered_placement = mission_placement
        .cloned()
        .map(|decision| (decision, ExecutionPlacementSource::CookMission))
        // Without a mission, this controller is submitting a run it is about
        // to execute itself unless a route later supersedes the stamp. That
        // is a placement, and it has to be *recorded* rather than inferred
        // later, or retry of an explicitly local Cook has no decision to
        // decode (#11600). A submission carrying
        // `execution_runner_id` is a runner-side projection of a decision
        // the controller already owns; it is not this process's to author.
        .or_else(|| {
            execution_runner_id.is_none().then(|| {
                (
                    controller_local_placement_decision(plan),
                    ExecutionPlacementSource::Submission,
                )
            })
        });
    // A replacement decision is only reviewable after it reaches the durable
    // run record. Keep its invalidation evidence alongside the decision rather
    // than leaving it in the transient plan file.
    if let Some(invalidation) = plan.metadata.get("execution_placement_invalidated") {
        metadata["execution_placement_invalidated"] = invalidation.clone();
    }
    if let Some(fanout) = plan.metadata.get("fanout") {
        canonical_fanout_mission(&plan.metadata)?;
        metadata["fanout"] = fanout.clone();
    }
    // Surface controller-owned worktree convergence in the run record as well
    // as the immutable plan, so status and resumed execution retain the same
    // reviewer-facing evidence.
    if let Some(provision) = plan
        .tasks
        .first()
        .and_then(|task| task.metadata.get("worktree_provision"))
    {
        metadata["worktree_provision"] = provision.clone();
    }
    if let Some(route) = homeboy_core::notification_route::current() {
        route.insert_into_metadata(&mut metadata);
    }
    if let Some(resolution) = homeboy_core::notification_route::current_resolution() {
        resolution.insert_into_metadata(&mut metadata);
    }
    let replaces_control_plane_submission = submission_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.contains_key("control_plane_submission"));
    if let Some(submission_metadata) = submission_metadata {
        metadata
            .as_object_mut()
            .expect("submission metadata is an object")
            .extend(submission_metadata);
    }
    // A submission only needs `run_id`'s own row to merge forward, whether
    // it is brand new or a resubmission of a record this same write path
    // already committed to SQLite.
    let existing = lifecycle_store.read_record_bounded(&run_id).ok();
    // A resubmission keeps the detached admission the stored record holds.
    let detached_handoff = match &existing {
        Some(existing) => existing.detached_handoff().cloned(),
        None => detached_handoff,
    };
    let mut record = AgentTaskRunRecord::new_submission(
        run_id.clone(),
        plan.plan_id.clone(),
        plan_path.display().to_string(),
        now_timestamp(),
        detached_handoff,
    );
    record.tasks = plan.tasks.iter().map(queued_task).collect();
    record.lifecycle = lifecycle_for_submitted_plan(plan);
    record.workspace_identity = plan.workspace_identity.clone();
    record.workspace_lifecycle_revision = plan.workspace_lifecycle_revision;
    record.workspace_owner_lease = plan.workspace_owner_lease.clone();
    record.metadata = metadata;
    let mut preserved_controller_runtime = None;
    let mut pre_execution_recovery = false;
    let mut controller_pre_execution_recovery = false;
    let mut keeps_lab_handoff = false;
    if let Some(existing) = &existing {
        // The submission replaces exactly this record: it is fenced at the
        // revision the merge below reads from (#15718).
        record.revision = existing.revision;
        // A resubmission for this exact run id always rebuilds `record` fresh
        // above, defaulting `state` to `Queued`. That discards a `Running`
        // existing record's state before the caller's subsequent
        // `mark_running` call ever runs, so a controller recovering a stale
        // child (whose owner process is gone, not one that is still working)
        // can never observe `reclaimed_stale_running`: `mark_running_in_store`
        // only sets it when the record it mutates is already `Running`.
        // Preserve that state here so the reclaim it is about to record stays
        // durable evidence instead of silently reading as a fresh start.
        if existing.state() == RunExecutionState::Running && !existing.owner_process_is_running() {
            set_run_state(&mut record, existing.state());
        }
        let existing_fanout = canonical_fanout_mission(&existing.metadata)?;
        let submitted_fanout = canonical_fanout_mission(&record.metadata)?;
        if existing_fanout.is_some()
            && submitted_fanout.is_some()
            && existing_fanout != submitted_fanout
        {
            return Err(Error::validation_invalid_argument(
                "fanout.id",
                "an existing run cannot be rebound to a different fanout mission",
                Some(run_id.clone()),
                None,
            ));
        }
        if submitted_fanout.is_none() {
            if let Some(fanout) = existing.metadata.get("fanout") {
                record.metadata["fanout"] = fanout.clone();
            }
        }
        pre_execution_recovery =
            crate::agent_task_service::cook_pre_execution::retryable_pre_execution_failure(
                existing,
            );
        controller_pre_execution_recovery = execution_runner_id.is_none() && pre_execution_recovery;
        for key in ["cook_id", "cook_attempt", "cook_progress"] {
            if let Some(value) = existing.metadata.get(key) {
                record.metadata[key] = value.clone();
            }
        }
        record.set_cook_declaration(existing.cook_declaration());
        if !replaces_control_plane_submission {
            if let Some(value) = existing.metadata.get("control_plane_submission") {
                record.metadata["control_plane_submission"] = value.clone();
            }
        }
        if execution_runner_id.is_none()
            && existing
                .lab_preacceptance()
                .is_some_and(|receipt| receipt.fallback.is_some())
        {
            // Local dispatch re-submits the plan, but cannot undo the Cook's
            // durable placement outcome selected before provisioning.
            record.metadata["execution_placement_outcome"] =
                existing.metadata["execution_placement_outcome"].clone();
        }
        if pre_execution_recovery {
            // Placement transition is durable continuation authority, not
            // plan-derived decoration. Re-submitting the original semantic
            // attempt must not restore its exhausted route over an operator's
            // explicit local recovery decision (#11897).
            for key in [
                "execution_placement_transition",
                "transport_admission_reset",
            ] {
                if let Some(value) = existing.metadata.get(key) {
                    record.metadata[key] = value.clone();
                }
            }
        }
        // A runner re-submitting a retry must not erase its lineage. It is
        // durable authority, not plan state.
        for key in [
            "retry_of",
            "retried_from",
            "retry_root",
            "retries",
            "retry_requested_at",
            "retry_origin",
        ] {
            if let Some(value) = existing.metadata.get(key) {
                record.metadata[key] = value.clone();
            }
        }
        if execution_runner_id.as_deref().is_some_and(|runner_id| {
            existing
                .runner_id()
                .is_none_or(|existing_runner_id| existing_runner_id == runner_id)
        }) {
            // A foreground daemon binds its job before launching runner-local
            // `run-plan`. Keep that transport identity when run-plan replaces
            // the staged record, or terminal projection cannot join its daemon
            // snapshot back to the completed agent-task run.
            if bound_job_id.is_none() {
                bound_job_id = existing.runner_job_id().map(str::to_owned);
            }
            preserved_controller_runtime = existing
                .metadata
                .get(homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY)
                .cloned();
            keeps_lab_handoff = CookRunState::accepted_lab_handoff(existing);
        }
        // A replay of the same run retains its fenced ownership. A different
        // claim is never silently substituted after ownership was established.
        if existing.workspace_identity == record.workspace_identity
            && existing.workspace_lifecycle_revision == record.workspace_lifecycle_revision
        {
            record.workspace_owner_lease = existing.workspace_owner_lease.clone();
        }
    }
    let env_supervisor =
        std::env::var(homeboy_core::daemon::step_job::LOCAL_COOK_SUPERVISOR_JOB_ID_ENV)
            .ok()
            .filter(|job_id| !job_id.trim().is_empty())
            .map(|job_id| ExecutionSupervisor::supervising(job_id, &run_id));
    // The submission's sealed fields, set by whichever typed transition
    // commits it: the `Submit` advance or the pre-execution rearm.
    let seal_submission = |record: &mut AgentTaskRunRecord, write: &SealedWrite| -> Result<()> {
        if !keeps_lab_handoff {
            record.set_runner_binding(
                write,
                execution_runner_id.as_deref(),
                bound_job_id.as_deref(),
            );
        }
        if let Some(supervisor) = env_supervisor.clone() {
            record.execution_custody_mut(write).supervisor = Some(supervisor);
        }
        if let Some(existing) = &existing {
            record.resubmit_sealed_state_from(write, existing, keeps_lab_handoff);
        } else {
            record.bind_delivery_repair_base(write, plan.delivery_repair_base.as_ref());
        }
        bind_admission_workspace(record, write, &plan.metadata)?;
        if record
            .cook_workspace_binding()
            .and_then(|binding| binding.pinned_base.as_ref())
            .is_none()
        {
            if let Some(base) = &plan.cook_workspace_base {
                record.cook_workspace_binding_mut(write).pinned_base = Some(base.clone());
            }
        }
        // A recovery resubmission replays the original attempt; its plan has
        // no authority over the decision the record already holds (#11897).
        if let Some((decision, source)) = offered_placement.clone() {
            if !pre_execution_recovery || record.execution_placement_decision().is_none() {
                record.adopt_execution_placement(write, decision, source);
            }
        }
        if matches!(record.execution_supervisor(),
            Some(ExecutionSupervisor::Supervising { pinned_run_id, .. }) if pinned_run_id == &run_id)
        {
            // This process is the daemon-supervised local executor. Publish
            // its identity in the first visible record rather than leaving a
            // queued or re-submitted plan temporarily ownerless until
            // `mark_running`.
            record.record_runner_metadata(write, false);
        }
        if let Some(preparation) = retry_preparation.clone() {
            record.execution_step_mut(write).retry_preparation = Some(preparation);
        }
        // Retry intents derive their runner from the adopted placement.
        if record.execution_scheduling().is_none()
            && (is_unmaterialized_cook_admission(record) || record.metadata["retry_of"].is_string())
        {
            crate::agent_task_service::prepare_execution_intent(
                lifecycle_store,
                record,
                write,
                None,
            )?;
        }
        Ok(())
    };
    require_record_workspace_owner_in_store(&workspace_claim_store, &record)?;
    // Leave the terminal evidence intact until runtime admission succeeds.
    // The rearm below validates it again and atomically replaces it with the
    // queued submission, clearing its synthetic failure aggregate.
    if !pre_execution_recovery || admit_runtime.is_none() {
        lifecycle_store.advance_record(&mut record, AgentTaskAdvance::Submit, &seal_submission)?;
    }

    // The queue is durable independently of this foreground controller. Status
    // and cancellation can therefore resolve a waiter after a restart.
    if admit_runtime.is_some() {
        if let Some(admission) = admission_status.and_then(|project| project(&run_id)) {
            record.metadata["controller_admission"] = admission.clone();
            if let Some(updated) = lifecycle_store.mutate_record(&run_id, |stored| {
                stored.metadata["controller_admission"] = admission;
                true
            })? {
                record.revision = updated.revision;
            }
        }
    }

    let Some(admit_runtime) = admit_runtime else {
        return Ok(record);
    };

    match admit_runtime(&run_id) {
        Ok(admission) => {
            // The admission claim checks this state under the queue lock. Read
            // it once more before recording runtime provenance or dispatching
            // any provider work in case cancellation won immediately after.
            // Bounded: this run's own just-committed row, not history (#14962).
            if let Ok(cancelled) = lifecycle_store.read_record_bounded(&run_id) {
                if cancelled.state().is_terminal() && !controller_pre_execution_recovery {
                    return Ok(cancelled);
                }
            }
            if let Some(controller_runtime) = preserved_controller_runtime {
                // The runner executes the portable plan, but the durable run
                // remains owned by the controller that admitted the handoff.
                // Keep their immutable pins distinct across host boundaries.
                record.metadata
                    [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY] =
                    controller_runtime;
                record.metadata["runner_execution_runtime"] = admission.clone();
            } else {
                record.metadata
                    [homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY] =
                    admission.clone();
            }
            if pre_execution_recovery {
                // Clear the terminal pre-provider projection. The record
                // already carries the controller pin chosen above; runner
                // execution keeps its own runtime provenance (#13552).
                record = lifecycle_store.rearm_pre_execution_record(&record, &seal_submission)?;
            } else {
                // Admission may have waited in the queue. Apply the runtime
                // provenance to the record read under the lock, so a
                // cancellation request or progress committed meanwhile is
                // kept rather than overwritten by this pre-wait copy (#15718).
                let key = homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY;
                let runtime = record.metadata[key].clone();
                let runner_runtime = record.metadata.get("runner_execution_runtime").cloned();
                if let Some(updated) = lifecycle_store.mutate_record(&run_id, |stored| {
                    if stored.state().is_terminal() {
                        return false;
                    }
                    stored.metadata[key] = runtime;
                    if let Some(runner_runtime) = runner_runtime {
                        stored.metadata["runner_execution_runtime"] = runner_runtime;
                    }
                    true
                })? {
                    record = updated;
                }
            }
        }
        Err(error) => {
            // Cancellation is persisted before removing a queue entry. Do not
            // overwrite that terminal lifecycle state with a synthetic
            // pre-execution admission failure when the waiter wakes up.
            // Bounded: this run's own just-committed row, not history (#14962).
            if let Ok(cancelled) = lifecycle_store.read_record_bounded(&run_id) {
                if cancelled.state() == RunExecutionState::Cancelled {
                    return Ok(cancelled);
                }
            }
            record_pre_execution_failure_in_store(
                lifecycle_store,
                &run_id,
                plan,
                "controller_admission",
                &error,
            )?;
            return Err(error);
        }
    }
    Ok(record)
}

pub(crate) fn project_runner_execution_context(
    metadata: &mut Value,
    execution_context: &homeboy_core::runner_job_execution_context::RunnerJobExecutionContext,
) -> Result<()> {
    execution_context.verify_integrity()?;
    metadata["runner_execution_context"] = execution_context.evidence_record()?;
    Ok(())
}

pub(crate) fn persist_controller_plan_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    plan: &AgentTaskPlan,
) -> Result<()> {
    lifecycle_store
        .write_controller_plan(run_id, plan)
        .map(|_| ())
}

pub(crate) fn execution_runner_id() -> Option<String> {
    std::env::var(homeboy_core::lab_contract::LAB_EXECUTION_RUNNER_ID_ENV)
        .ok()
        .filter(|runner_id| !runner_id.trim().is_empty())
}

/// Bind an inherited route when a detached workload recreates an agent-task run.
pub fn persist_notification_route(
    run_id: &str,
    route: &homeboy_core::notification_route::NotificationRoute,
) -> Result<()> {
    AgentTaskLifecycleStore::from_environment()?
        .mutate_record(run_id, |record| {
            route.insert_into_metadata(&mut record.metadata);
            true
        })
        .map(|_| ())
}

/// Read back the route a run was launched with.
///
/// The route a caller supplied is bound to the launching *thread*
/// (`notification_route::current`), which a process that did not launch the
/// cook — operator `agent-task recover`, controller adoption, claimed continuation — never
/// inherits. It is also persisted on the durable record by
/// [`persist_notification_route`], and that copy survives the process. This is
/// the same durable read the daemon completion backstop and `runs watch`
/// already perform (#11115).
///
/// A missing record, a record without a route, or a malformed route is `None`:
/// notification routing is observability and must never fail a cook.
pub fn durable_notification_route(
    run_id: &str,
) -> Option<homeboy_core::notification_route::NotificationRoute> {
    if run_id.trim().is_empty() {
        return None;
    }
    let record = store::read_record(&resolve_run_id(run_id).ok()?).ok()?;
    homeboy_core::notification_route::NotificationRoute::from_metadata(&record.metadata)
}

/// [`durable_notification_route`] read from the store that owns the run.
pub(crate) fn durable_notification_route_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Option<homeboy_core::notification_route::NotificationRoute> {
    if run_id.trim().is_empty() {
        return None;
    }
    let run_id = resolve_run_id_in_store(lifecycle_store, run_id).ok()?;
    let record = lifecycle_store.read_record(&run_id).ok()?;
    homeboy_core::notification_route::NotificationRoute::from_metadata(&record.metadata)
}

/// Claim a Cook's single terminal notification within an explicitly rooted
/// store. The `O_EXCL` marker is created beside that store's own Cook index, so
/// two stores are two independent claims and neither consumes the other's
/// exactly-once eligibility.
///
/// The empty-id guard is repeated here rather than delegated to the ambient
/// entry point. A blank Cook id is not an identity: `sanitize_run_id` turns
/// `""` into a freshly minted `agent-task-<uuid>` and `"   "` into `___`,
/// either of which would win a durable claim keyed to a Cook nobody can name.
/// The ambient shim keeps its own copy so a broken environment still answers
/// `Ok(false)` without constructing a store, exactly as it does today.
pub fn claim_cook_terminal_notification_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    delivered_by: &str,
) -> Result<bool> {
    if cook_id.trim().is_empty()
        || lifecycle_store
            .read_cook_index(cook_id)
            .is_ok_and(|index| index.cancellation_fence.is_some())
    {
        return Ok(false);
    }
    lifecycle_store.claim_cook_notification(
        cook_id,
        &json!({
            "at": now_timestamp(),
            "by": delivered_by,
        }),
    )
}

/// Persist a consumed terminal claim beside the injected store's own Cook
/// index. `state` records what consumed it (`delivered`, `queued`, or
/// `suppressed`), never an assumed delivery. Like the claim it commits, this is a bare filesystem write with no
/// record read in front of it, so an ambient reach here would consume the wrong
/// root's eligibility without ever failing.
///
/// No empty-id guard is added: the ambient function has never had one, and a
/// sibling that refused an id its pair accepts would not be the same operation.
pub fn confirm_cook_terminal_notification_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    delivered_by: &str,
    state: &str,
) -> Result<()> {
    lifecycle_store.confirm_cook_notification(
        cook_id,
        &json!({
            "at": now_timestamp(),
            "by": delivered_by,
            "state": state,
        }),
    )
}

/// Allow a later terminal observer to retry a notification that did not reach
/// its transport. Notification delivery remains non-fatal to Cook execution.
/// Release a provisional terminal-notification claim inside an explicitly
/// rooted store.
///
/// This is the third step of the same exactly-once protocol as
/// [`claim_cook_terminal_notification_in_store`] and
/// [`confirm_cook_terminal_notification_in_store`]. It must release in the
/// store the claim was taken in: a claim released against another root leaves
/// the real claim standing until its lease expires, which is the
/// duplicate-notification outcome the claim exists to prevent.
pub fn release_cook_terminal_notification_claim_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<()> {
    lifecycle_store.release_cook_notification_claim(cook_id)
}

/// Store the latest compact notification delivery outcome in the injected
/// store's own Cook directory. The marker is a file, not an observation row, so it follows this store's data root rather than the
/// ambient one.
pub fn record_cook_terminal_notification_outcome_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    outcome: Value,
) -> Result<()> {
    lifecycle_store.write_cook_notification_outcome(cook_id, &outcome)
}

/// Read the latest terminal notification outcome without loading Cook attempts.
pub use store::read_cook_notification_outcome as cook_terminal_notification_outcome;

pub fn record_completed_run(
    plan: &AgentTaskPlan,
    aggregate: &AgentTaskAggregate,
    requested_run_id: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let mut record = submit_plan_in_store(&lifecycle_store, plan, requested_run_id)?;
    record_aggregate_in_store(&lifecycle_store, &mut record, plan, aggregate)
}

pub fn load_plan(run_id: &str) -> Result<AgentTaskPlan> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    load_plan_in_store(&lifecycle_store, run_id)
}

/// [`load_plan`] against explicitly injected durable lifecycle roots.
pub fn load_plan_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskPlan> {
    let run_id = resolve_run_id_in_store(lifecycle_store, run_id)?;
    lifecycle_store.read_controller_plan(&run_id)
}

/// Load the plan owned by this controller's durable run identity. Runner paths
/// projected into lifecycle metadata are transport evidence, not retry input.
pub fn load_controller_plan(run_id: &str) -> Result<AgentTaskPlan> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    load_controller_plan_in_store(&lifecycle_store, run_id)
}

/// Load the controller-owned plan from an explicitly rooted store. Both halves
/// follow the injected root: the Cook alias is resolved against that store's
/// own index, and the plan is read from that store's own run directory.
pub fn load_controller_plan_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskPlan> {
    let run_id = resolve_run_id_in_store(lifecycle_store, run_id)?;
    lifecycle_store.read_controller_plan(&run_id)
}

/// Load a durable plan for a scheduler or provider execution without mutation.

/// [`load_plan_for_execution`] against explicitly injected durable lifecycle
/// roots.
///
/// Alias resolution and canonical plan validation follow the same rooted store.
pub fn load_plan_for_execution_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskPlan> {
    let run_id = resolve_run_id_in_store(lifecycle_store, run_id)?;
    let record = lifecycle_store.read_record_bounded(&run_id)?;
    super::reject_retired_run_workspace_evidence(&record.metadata, &run_id)?;
    let plan = lifecycle_store.read_controller_plan(&run_id)?;
    super::reject_retired_plan_workspace_evidence(&plan.metadata, &run_id)?;
    Ok(plan)
}

pub fn mark_running(run_id: &str) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    mark_running_in_store(&lifecycle_store, run_id)
}

pub fn mark_running_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let mut error = None;
    lifecycle_store
        .transition_when(&run_id, |stored, write| {
            let mut prepared = stored.clone();
            let record = &mut prepared;
            if record.state() == RunExecutionState::Queued
                && record.execution_scheduling().is_some()
            {
                error = Some(Error::validation_invalid_argument(
                    "run_id",
                    "queued execution is owned by its exact durable step",
                    Some(run_id.clone()),
                    None,
                ));
                return None;
            }
            if record.state() == RunExecutionState::Running && record.owner_process_is_running() {
                error = Some(Error::validation_invalid_argument(
                    "run_id",
                    format!(
                        "agent-task run '{}' is already running under pid {}",
                        record.run_id,
                        record.owner_pid().unwrap_or_default()
                    ),
                    Some(record.run_id.clone()),
                    None,
                ));
                return None;
            }
            if record.state().is_terminal() {
                error = Some(Error::validation_invalid_argument(
                    "run_id",
                    format!(
                        "agent-task run '{}' is already terminal with state {:?}",
                        record.run_id,
                        record.state()
                    ),
                    Some(record.run_id.clone()),
                    None,
                ));
                return None;
            }
            let reclaimed_stale = record.state() == RunExecutionState::Running;
            record.updated_at = Some(now_timestamp());
            start_run(record);
            record.record_runner_metadata(write, reclaimed_stale);
            Some(AgentTaskTransition::Advance {
                kind: AgentTaskAdvance::Start,
                prepared: Box::new(prepared),
            })
        })?
        .ok_or_else(|| {
            error.unwrap_or_else(|| {
                Error::internal_unexpected("agent-task run transition was not applied")
            })
        })
}

/// A typed detached-handoff advance whose accepted change also commits a fresh
/// execution intent in the same write. A failed draft aborts the write.
fn advance_detached_handoff_with_execution_intent(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    mut mutate: impl FnMut(&mut AgentTaskRunRecord, &SealedWrite) -> Result<bool>,
) -> Result<Option<AgentTaskRunRecord>> {
    let mut failure = None;
    let record = store.transition_when(run_id, |stored, write| {
        let mut prepared = stored.clone();
        let accepted = mutate(&mut prepared, write).and_then(|accepted| {
            if accepted {
                crate::agent_task_service::prepare_execution_intent(
                    store,
                    &mut prepared,
                    write,
                    None,
                )?;
                prepared.updated_at = Some(now_timestamp());
            }
            Ok(accepted)
        });
        accepted
            .unwrap_or_else(|error| {
                failure = Some(error);
                false
            })
            .then(|| AgentTaskTransition::Advance {
                kind: AgentTaskAdvance::DetachedHandoff,
                prepared: Box::new(prepared),
            })
    })?;
    failure.map_or(Ok(record), Err)
}

/// Requeue the same zero-provider attempt after admission stalls or its step
/// is interrupted. Interrupted steps share the attempt's recovery budget.
pub(crate) fn defer_cook_runtime_admission_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    interruption: Option<(
        &homeboy_core::daemon::step_job::StepTerminalDelivery,
        u64,
        u64,
    )>,
) -> Result<bool> {
    requeue_cook_runtime_admission(lifecycle_store, run_id, interruption, None)
}

pub(crate) fn requeue_cook_runtime_admission(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    interruption: Option<(
        &homeboy_core::daemon::step_job::StepTerminalDelivery,
        u64,
        u64,
    )>,
    retry: Option<homeboy_core::observation::WorkIntentRetry>,
) -> Result<bool> {
    let run_id = sanitize_run_id(run_id);
    let now = now_timestamp();
    let mut intent_error = None;
    let deferred =
        lifecycle_store.advance_when(&run_id, AgentTaskAdvance::Requeue, |record, write| {
            if !matches!(
                record.state(),
                RunExecutionState::Queued | RunExecutionState::Running
            ) || !crate::agent_task_service::has_unambiguous_zero_execution(record)
            {
                return false;
            }
            if let Some((delivery, recovery_failures, limit)) = interruption {
                let key = record.current_execution_intent_id();
                let failures = record
                    .execution_scheduling()
                    .map_or(0, |scheduling| scheduling.recovery_failures)
                    .max(recovery_failures);
                if key.is_some_and(|key| key != delivery.key) || failures + 1 >= limit {
                    return false;
                }
                record
                    .execution_step_mut(write)
                    .scheduling
                    .get_or_insert_with(Default::default)
                    .recovery_failures = failures + 1;
                record.hand_run_owner(
                    write,
                    super::StoredRunOwner::job(
                        super::RunOwnerRole::RuntimeAdmission,
                        super::DaemonJobOwner::new(delivery.job_id.clone()),
                    ),
                );
            } else {
                record.release_run_owner(write, super::RunOwnerRole::RuntimeAdmission);
            }
            record.updated_at = Some(now.clone());
            reset_for_requeue(record, write);
            let not_before = retry
                .is_none()
                .then(|| (chrono::Utc::now() + chrono::Duration::seconds(2)).to_rfc3339());
            if let Err(error) = crate::agent_task_service::prepare_execution_intent(
                lifecycle_store,
                record,
                write,
                not_before,
            ) {
                intent_error = Some(error);
                return false;
            }
            let step = record.execution_step_mut(write);
            let scheduling = step.scheduling.get_or_insert_with(Default::default);
            if let Some(retry) = &retry {
                scheduling.transport_attempts = Some(retry.attempts);
                if let Some(intent) = step.pending_intent.as_mut() {
                    intent.retry = Some(retry.clone());
                }
            }
            scheduling.runtime_deferred = true;
            true
        })?;
    if let Some(error) = intent_error {
        return Err(error);
    }
    Ok(deferred.is_some())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderExecutionReservation {
    Acquired,
    AlreadyReserved,
}

pub fn reserve_provider_execution_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    task: &AgentTaskRequest,
    attempt: u32,
) -> Result<ProviderExecutionReservation> {
    let run_id = sanitize_run_id(run_id);
    require_record_workspace_owner_in_store(
        &lifecycle_store.workspace_claim_store(),
        &lifecycle_store.read_record(&run_id)?,
    )?;
    let execution_key = format!("{}:{attempt}", task.task_id);
    let mut reservation = ProviderExecutionReservation::AlreadyReserved;
    let kind = AgentTaskAdvance::ProviderExecution;
    lifecycle_store.advance_when(&run_id, kind, |record, write| {
        reservation = ProviderExecutionReservation::AlreadyReserved;
        let started_at = now_timestamp();
        {
            let metadata = record.ensure_metadata_object();
            let executions = metadata
                .entry("provider_executions".to_string())
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("provider_executions must be an array");
            if executions
                .iter()
                .any(|execution| execution["key"] == execution_key)
            {
                return false;
            }
            executions.push(json!({
                "key": execution_key,
                "task_id": task.task_id,
                "attempt": attempt,
                "backend": task.executor.backend,
                "model": task.executor.model(),
                "route": task.metadata["model_selection"]["requested"].as_str().or_else(|| task.executor.model()),
                "state": "running",
                "started_at": started_at.clone(),
                "owner_identity": format!("{run_id}:{execution_key}"),
                "execution_identity": format!("{run_id}:{execution_key}:execution"),
            }));
        }
        // This process owns the synchronous local provider boundary, captured
        // before the scheduler can block on it.
        record.hand_run_owner_to_current_process(write, super::RunOwnerRole::Provider);
        // Advance the heartbeat to provider-execution start for a local
        // (in-process) cook. Before this, a local cook left the heartbeat frozen
        // at submission time for the entire provider run, so operators could not
        // distinguish active execution from a hung preflight (#8396). Restrict
        // this to non-runner-backed runs: a runner-backed run's owner PID and
        // heartbeat are owned by the runner, not the controller reserving here.
        if !record.is_runner_backed() {
            record.updated_at = Some(started_at);
        }
        reservation = ProviderExecutionReservation::Acquired;
        true
    })?;
    Ok(reservation)
}

/// Attach the complete, redacted launch contract to the reservation before the
/// provider subprocess exists. Recovery can then distinguish a portable launch
/// from one still bound to ambient controller credentials.
pub fn record_provider_launch_context_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    context: &crate::agent_task_provider::AgentTaskProviderLaunchContext,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let key = format!("{task_id}:{attempt}");
    if context.run_id.as_deref() != Some(run_id.as_str())
        || context.task_id != task_id
        || context.attempt != attempt
    {
        return Err(Error::validation_invalid_argument(
            "provider_launch_context",
            "provider launch context identity does not match its reservation",
            Some(key),
            None,
        ));
    }
    let value = serde_json::to_value(context).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize provider launch context".to_string()),
        )
    })?;
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let Some(execution) = record.metadata["provider_executions"]
            .as_array_mut()
            .and_then(|executions| {
                executions
                    .iter_mut()
                    .find(|execution| execution["key"] == key)
            })
        else {
            return false;
        };
        if execution.get("launch_context").is_some() {
            return execution["launch_context"] == value;
        }
        execution["launch_context"] = value.clone();
        true
    })?;
    record.ok_or_else(|| {
        Error::validation_invalid_argument(
            "provider_execution",
            "cannot attach launch context to an unreserved or conflicting provider execution",
            Some(key),
            None,
        )
    })
}

/// Seal the current controller with a caller-owned bound on FIFO admission.
/// The request ID is also the durable Cook identity, so the queue timeout points
/// back to the record that the caller can inspect and retry.

pub fn record_provider_execution_process_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    pid: u32,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let key = format!("{task_id}:{attempt}");
    let kind = AgentTaskAdvance::ProviderExecution;
    let record = lifecycle_store.advance_when(&run_id, kind, |record, write| {
        if !record.metadata["provider_executions"]
            .as_array()
            .is_some_and(|executions| executions.iter().any(|execution| execution["key"] == key))
        {
            return false;
        }
        record.hand_run_owner(
            write,
            super::StoredRunOwner::process(super::RunOwnerRole::Provider, pid),
        );
        true
    })?;
    record.ok_or_else(|| {
        Error::validation_invalid_argument(
            "provider_execution",
            "cannot bind a process to an unreserved provider execution",
            Some(key),
            None,
        )
    })
}

/// Return the unambiguous running provider PID for activity sampling, from an
/// explicitly injected durable lifecycle root.
pub fn running_owner_pid_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<u32>> {
    Ok(lifecycle_store
        .read_record(&sanitize_run_id(run_id))?
        .owner_pid())
}

/// Persist the controller-owned Cook phase into an explicitly rooted store.
pub fn record_cook_progress_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    phase: &str,
    attempt: u32,
    detail: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    record_cook_progress_with_activity_in_store(
        lifecycle_store,
        run_id,
        phase,
        attempt,
        detail,
        None,
    )
}

/// Retain a redacted, bounded controller failure independently of continuation
/// claim transitions. Claims describe ownership; they must not replace cause.

pub fn record_cook_controller_failure_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    diagnostic: &Value,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let diagnostic = diagnostic.clone();
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        record
            .ensure_metadata_object()
            .insert("cook_controller_failure".to_string(), diagnostic);
        true
    })?;
    record.ok_or_else(|| Error::internal_unexpected("Cook controller failure record was unchanged"))
}

/// Restore a compensated controller failure without replacing evidence written
/// by a concurrent controller after the original failure was removed.
pub fn restore_cook_controller_failure_if_absent_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    diagnostic: &Value,
) -> Result<()> {
    let run_id = sanitize_run_id(run_id);
    let diagnostic = diagnostic.clone();
    lifecycle_store.mutate_record(&run_id, |record| {
        let metadata = record.ensure_metadata_object();
        if metadata.contains_key("cook_controller_failure") {
            return false;
        }
        metadata.insert("cook_controller_failure".to_string(), diagnostic);
        true
    })?;
    Ok(())
}

/// Clear a durable controller failure inside an explicitly rooted store.
///
/// A successful explicit rearm starts a new continuation pass. Its prior
/// controller failure remains in the failed continuation artifact, but must not
/// be presented as the cause of a later terminal promotion or finalization.
///
/// This is the erasing half of [`record_cook_controller_failure_in_store`] and
/// has to follow the same root. An ambient reach would leave the injected
/// store's failure standing — so a rearmed continuation would still be
/// presented as the cause of a later promotion — while silently erasing a
/// failure in whatever home the environment pointed at.
pub fn clear_cook_controller_failure_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<()> {
    take_cook_controller_failure_in_store(lifecycle_store, run_id).map(|_| ())
}

/// Atomically remove and return the controller failure so a cross-store rearm
/// can compensate if publishing queue ownership fails.
pub fn take_cook_controller_failure_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<Value>> {
    let run_id = sanitize_run_id(run_id);
    let mut removed = None;
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        removed = record
            .ensure_metadata_object()
            .remove("cook_controller_failure");
        removed.is_some()
    })?;
    let _ = record;
    Ok(removed)
}

pub fn record_cook_progress_with_activity_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    phase: &str,
    attempt: u32,
    detail: Option<&str>,
    activity: Option<Value>,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let now = now_timestamp();
        // A Cook's settled terminal outcome freezes its progress until a
        // resumed Cook clears it; an outcome without a status is only an exit
        // code, which the next progress write retires. A status reported
        // before the Cook settled carries no exit code and freezes nothing.
        match crate::agent_task_service::CookOutcome::from_run_metadata(&record.metadata) {
            Some(outcome) if outcome.is_settled() => return true,
            Some(outcome) if outcome.status.is_none() => {
                crate::agent_task_service::CookOutcome::write(&mut record.metadata, None);
            }
            _ => {}
        }
        {
            let metadata = record.ensure_metadata_object();
            let previous = metadata.get("cook_progress").cloned();
            let phase_started_at = previous
                .as_ref()
                .filter(|previous| previous["phase"].as_str() == Some(phase))
                .and_then(|previous| previous["phase_started_at"].as_str())
                .unwrap_or(&now)
                .to_string();
            let elapsed_ms = chrono::DateTime::parse_from_rfc3339(&now)
                .ok()
                .zip(chrono::DateTime::parse_from_rfc3339(&phase_started_at).ok())
                .map(|(now, started)| now.signed_duration_since(started).num_milliseconds().max(0))
                .unwrap_or_default() as u64;
            let wait_owner = match phase {
                phase if phase.starts_with("worktree") => "worktree_provider",
                phase if phase.starts_with("runtime_promotion") => "runtime_promotion",
                phase if phase.starts_with("queue") || phase == "queued" => "cook_queue",
                "provider_start" | "retry" => "provider_execution",
                phase if phase.contains("readiness") || phase == "provider_ready" => {
                    "provider_readiness"
                }
                phase if phase.starts_with("provider") => "provider_execution",
                phase if phase.starts_with("gate") || phase == "promotion" => "gate_or_promotion",
                _ => "cook_controller",
            };
            let mut progress = json!({
                "phase": phase,
                "attempt": attempt,
                "detail": detail,
                "updated_at": now,
                "phase_started_at": phase_started_at,
                "elapsed_ms": elapsed_ms,
                "wait_owner": wait_owner,
            });
            match activity {
                Some(activity) => {
                    progress["activity"] = activity;
                    progress["activity_observed_at"] = json!(now);
                }
                // A probe that could not read the worktree or the process table
                // says nothing about the provider. Carry the last real sample
                // forward with its own observation time so a reader can see both
                // what was last seen and how stale it is.
                None => {
                    if let Some(previous) = previous.as_ref() {
                        if let Some(retained) = previous
                            .get("activity")
                            .filter(|activity| !activity.is_null())
                        {
                            progress["activity"] = retained.clone();
                            progress["activity_observed_at"] = previous
                                .get("activity_observed_at")
                                .cloned()
                                .unwrap_or(Value::Null);
                        }
                    }
                }
            }
            metadata.insert("cook_progress".to_string(), progress);
        }
        if !record.state().is_terminal()
            && (!record.is_runner_backed() || record.is_controller_pre_provider_phase())
        {
            record.updated_at = Some(now_timestamp());
        }
        true
    })?;
    record.ok_or_else(|| Error::internal_unexpected("Cook progress record was unchanged"))
}

/// Append a landing decision to the child Cook before performing its side effect.
pub fn record_cook_landing_event_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    event: Value,
) -> Result<AgentTaskRunRecord> {
    lifecycle_store
        .mutate_record(run_id, |record| {
            record.landing_events.push(AgentTaskLandingEvent {
                at: now_timestamp(),
                event,
            });
            true
        })?
        .ok_or_else(|| Error::internal_unexpected("Cook landing event record was unchanged"))
}

pub fn record_cook_observer_event_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    phase: &str,
    diagnostic: Value,
) -> Result<AgentTaskRunRecord> {
    const MAX_EVENTS: usize = 16;

    let run_id = sanitize_run_id(run_id);
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let metadata = record.ensure_metadata_object();
        let events = metadata
            .entry("cook_observer_events".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let events = events
            .as_array_mut()
            .expect("cook observer events are an array");
        events.push(json!({
            "kind": "delivery_failed",
            "phase": phase,
            "at": now_timestamp(),
            "diagnostic": diagnostic,
        }));
        if events.len() > MAX_EVENTS {
            events.drain(..events.len() - MAX_EVENTS);
        }
        true
    })?;
    record.ok_or_else(|| Error::internal_unexpected("Cook observer event record was unchanged"))
}

/// Entries retained in the durable resource timeline.
///
/// At the fifteen-second heartbeat interval this is a rolling hour. A timeline
/// is only useful if it survives the run that produced it, and an unbounded one
/// would not: a long cook would grow its run record without limit, and the
/// record is rewritten on every heartbeat.
const MAX_COOK_RESOURCE_SAMPLES: usize = 240;

/// Supervision events retained. Decisions are announced on escalation only, so
/// a run reaches a handful of these, not hundreds.
const MAX_COOK_SUPERVISION_EVENTS: usize = 32;

pub fn record_cook_supervision_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    attempt: u32,
    sample: Option<Value>,
    decisions: Vec<Value>,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let now = now_timestamp();
        let metadata = record.ensure_metadata_object();
        if let Some(sample) = sample {
            let timeline = metadata
                .entry("cook_resource_timeline".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            let timeline = timeline
                .as_array_mut()
                .expect("cook resource timeline is an array");
            timeline.push(json!({
                "at": now,
                "attempt": attempt,
                "sample": sample,
            }));
            if timeline.len() > MAX_COOK_RESOURCE_SAMPLES {
                timeline.drain(..timeline.len() - MAX_COOK_RESOURCE_SAMPLES);
            }
        }
        if !decisions.is_empty() {
            let events = metadata
                .entry("cook_supervision_events".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            let events = events
                .as_array_mut()
                .expect("cook supervision events are an array");
            for decision in &decisions {
                events.push(json!({
                    "kind": "budget_breached",
                    "at": now,
                    "attempt": attempt,
                    "decision": decision,
                }));
            }
            if events.len() > MAX_COOK_SUPERVISION_EVENTS {
                events.drain(..events.len() - MAX_COOK_SUPERVISION_EVENTS);
            }
        }
        true
    })?;
    record.ok_or_else(|| Error::internal_unexpected("Cook supervision record was unchanged"))
}

pub fn record_cook_supervision_stop_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    attempt: u32,
    outcome: Value,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let metadata = record.ensure_metadata_object();
        let events = metadata
            .entry("cook_supervision_events".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let events = events
            .as_array_mut()
            .expect("cook supervision events are an array");
        events.push(json!({
            "kind": "stop_executed",
            "at": now_timestamp(),
            "attempt": attempt,
            "outcome": outcome,
        }));
        if events.len() > MAX_COOK_SUPERVISION_EVENTS {
            events.drain(..events.len() - MAX_COOK_SUPERVISION_EVENTS);
        }
        true
    })?;
    record.ok_or_else(|| Error::internal_unexpected("Cook supervision stop was unchanged"))
}

/// Record a Cook's terminal outcome on its latest attempt and write the phase
/// that outcome settles in the same commit: a Cook that ended without a
/// candidate (`no_candidate`, `no_changes`) has nothing to recover (#15294).
pub fn record_cook_terminal_result_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    status: CookStatus,
    exit_code: i32,
) -> Result<AgentTaskRunRecord> {
    record_cook_terminal_result_with_reason_in_store(
        lifecycle_store,
        run_id,
        status,
        exit_code,
        None,
    )
}

pub fn record_cook_terminal_result_with_reason_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    status: CookStatus,
    exit_code: i32,
    stop_reason: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let record = lifecycle_store.with_store_lock(|| {
        let mut outcome = RunExecutionState::Unknown;
        let mut cook_id = run_id.clone();
        let committed = lifecycle_store.mutate_record(&run_id, |record| {
            cook_id = record.metadata["cook_id"]
                .as_str()
                .unwrap_or(&run_id)
                .to_owned();
            outcome = super::cook_run_state::admitted_state(
                record,
                cook_terminal_state(record, status, exit_code),
            );
            let changed = crate::agent_task_service::CookOutcome::write(
                &mut record.metadata,
                Some(crate::agent_task_service::CookOutcome {
                    status: Some(status),
                    exit_code: Some(exit_code),
                    stop_reason: stop_reason.map(homeboy_core::redaction::redact_string),
                }),
            );
            // A controller error after a completed provider is a Cook failure,
            // not a failed provider execution. Preserve the separate attempt so
            // an exact retry can return the completed successor without replay.
            let completed_provider = status == CookStatus::DurableFailure
                && record.state() == RunExecutionState::Succeeded
                && outcome == RunExecutionState::Failed
                && cook_id != run_id;
            if outcome != record.state() && !completed_provider {
                record.updated_at = Some(now_timestamp());
                set_run_state(record, outcome);
                true
            } else {
                changed
            }
        })?;
        let record = match committed {
            Some(record) => record,
            None => lifecycle_store.read_record(&run_id)?,
        };
        let outcome = settle_cook_root_locked(lifecycle_store, &cook_id, &record, outcome)?;
        record_cook_outcome_span(lifecycle_store, &cook_id, outcome)?;
        Ok::<_, Error>(record)
    })?;
    let cook_id = record.metadata["cook_id"].as_str().unwrap_or(&run_id);
    super::cook_baselines::release_terminal_baselines(lifecycle_store, cook_id, &run_id);
    lifecycle_store.project_terminal_record_after_unlock(&run_id)?;
    Ok(record)
}

/// Choose the durable state when the Cook ends, not when its result is read.
fn cook_terminal_state(
    record: &AgentTaskRunRecord,
    status: CookStatus,
    exit_code: i32,
) -> RunExecutionState {
    use RunExecutionState as State;
    let state = record.state();
    if state == State::Cancelled || state == State::Unknown {
        return state;
    }
    if status == CookStatus::Cancelled && state.can_transition_to(State::Cancelled) {
        return State::Cancelled;
    }
    if status.is_published() || exit_code == 0 {
        return State::Succeeded;
    }
    match status {
        CookStatus::NoCandidate | CookStatus::Gate(GateVerdict::NoChanges) => State::PartialFailure,
        CookStatus::CandidateRecoverable => State::CandidateRecoverable,
        _ if state == State::CandidateRecoverable || record.has_harvested_candidate() => {
            State::CandidateRecoverable
        }
        _ if state == State::PartialFailure => state,
        _ => State::Failed,
    }
}

fn record_cook_outcome_span(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    state: RunExecutionState,
) -> Result<()> {
    if super::lifecycle_store::has_outcome(state) {
        lifecycle_store
            .open_observation_initialized()?
            .record_run_phase(cook_id, "cook", state != RunExecutionState::Succeeded)?;
    }
    Ok(())
}

/// Transfer the latest attempt's settled state to the mission root. A late
/// report from a superseded attempt cannot settle a newer mission generation.
pub(crate) fn settle_cook_root_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> Result<()> {
    lifecycle_store.with_store_lock(|| {
        let attempt = lifecycle_store.read_record(run_id)?;
        let state = settle_cook_root_locked(lifecycle_store, cook_id, &attempt, attempt.state())?;
        record_cook_outcome_span(lifecycle_store, cook_id, state)
    })?;
    super::cook_baselines::release_terminal_baselines(lifecycle_store, cook_id, run_id);
    Ok(())
}

fn settle_cook_root_locked(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    attempt: &AgentTaskRunRecord,
    mut outcome: RunExecutionState,
) -> Result<RunExecutionState> {
    if lifecycle_store
        .read_cook_index(cook_id)
        .is_ok_and(|index| index.latest_run_id != attempt.run_id)
    {
        return Ok(RunExecutionState::Unknown);
    }
    if super::lifecycle_store::has_outcome(outcome)
        && cook_id != attempt.run_id
        && lifecycle_store.record_exists(cook_id)?
    {
        lifecycle_store.mutate_record(cook_id, |root| {
            if !root.state().can_transition_to(outcome) {
                outcome = root.state();
            }
            outcome = super::cook_run_state::admitted_state(root, outcome);
            if root.state() == outcome {
                return false;
            }
            root.updated_at = attempt.updated_at.clone();
            set_run_state(root, outcome);
            true
        })?;
    }
    Ok(outcome)
}

pub fn record_provider_execution_terminal_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    state: &str,
) -> Result<AgentTaskRunRecord> {
    record_provider_execution_terminal_with_model_in_store(
        lifecycle_store,
        run_id,
        task_id,
        attempt,
        state,
        None,
    )
}

pub fn record_provider_execution_terminal_with_model_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    state: &str,
    model: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    if !matches!(
        state,
        "succeeded"
            | "cancelled"
            | "timed_out"
            | "candidate_recoverable"
            | "failed"
            | "admission_refused"
    ) {
        return Err(Error::validation_invalid_argument(
            "state",
            "provider execution terminal state is invalid",
            Some(state.to_string()),
            None,
        ));
    }
    let run_id = sanitize_run_id(run_id);
    let execution_key = format!("{task_id}:{attempt}");
    let mut found = false;
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let cancelled = record.state() == RunExecutionState::Cancelled;
        let Some(execution) = record
            .ensure_metadata_object()
            .get_mut("provider_executions")
            .and_then(Value::as_array_mut)
            .and_then(|executions| {
                executions
                    .iter_mut()
                    .find(|execution| execution["key"] == execution_key)
            })
        else {
            return false;
        };
        // A confirmed cancellation wins over a provider return that raced with
        // it. Conversely, cancellation observes a terminal provider state
        // before it mutates the run, allowing an already-completed result to be
        // imported instead of being discarded.
        if cancelled {
            found = true;
            return false;
        }
        if execution["state"] != json!("running") {
            found = true;
            return false;
        }
        execution["state"] = json!(state);
        if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
            execution["model"] = json!(model);
        }
        let now = now_timestamp();
        execution["finished_at"] = json!(now);
        let metadata = record.ensure_metadata_object();
        metadata.insert("phase".to_string(), json!("provider_done"));
        metadata.insert(
            "phase_activity".to_string(),
            json!("provider exited; harvesting candidate"),
        );
        metadata.insert("phase_started_at".to_string(), json!(now));
        found = true;
        true
    })?;
    if !found {
        return Err(Error::internal_unexpected(
            "provider execution reached a terminal result without its durable attempt record",
        ));
    }
    // The mutation is intentionally a no-op when cancellation or another
    // terminal writer won the race. That existing record is the durable outcome.
    Ok(record.unwrap_or(lifecycle_store.read_record(&run_id)?))
}

/// Attach stable, bounded provider stream references while the process is still
/// running. Cancellation can win before the scheduler receives an outcome, so
/// these references belong to the durable execution reservation rather than its
/// eventual aggregate.
pub(crate) fn record_provider_execution_runtime_evidence(
    run_id: &str,
    task_id: &str,
    attempt: u32,
    stdout_uri: Option<String>,
    stderr_uri: Option<String>,
    structured_progress_uri: Option<String>,
) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let run_id = sanitize_run_id(run_id);
    let key = format!("{task_id}:{attempt}");
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let Some(execution) = record.metadata["provider_executions"]
            .as_array_mut()
            .and_then(|executions| {
                executions
                    .iter_mut()
                    .find(|execution| execution["key"] == key)
            })
        else {
            return false;
        };
        execution["runtime_evidence"] = json!({
            "stdout": stdout_uri,
            "stderr": stderr_uri,
            "structured_progress": structured_progress_uri,
            "capture": "bounded_incremental",
        });
        true
    })?;
    record.ok_or_else(|| {
        Error::validation_invalid_argument(
            "provider_execution",
            "cannot attach runtime evidence to an unreserved provider execution",
            Some(key),
            None,
        )
    })
}

/// Persist the latest snapshot on the exact execution reservation, not its heartbeat.
pub(crate) fn record_provider_activity(
    store: Option<&AgentTaskLifecycleStore>,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    activity: ProviderActivitySnapshot,
) -> Result<()> {
    let ambient;
    let store = match store {
        Some(store) => store,
        None => {
            ambient = AgentTaskLifecycleStore::from_environment()?;
            &ambient
        }
    };
    let key = format!("{task_id}:{attempt}");
    store.mutate_record(run_id, |record| {
        if record.state().is_terminal() {
            return false;
        }
        if !record.metadata["provider_executions"]
            .as_array()
            .is_some_and(|executions| {
                executions
                    .iter()
                    .any(|item| item["key"] == key && item["state"] == "running")
            })
        {
            return false;
        }
        record.provider_activity = Some(Box::new(activity));
        true
    })?;
    Ok(())
}

/// Called only for observed progress, throttled by the provider supervisor.
pub(crate) fn record_provider_execution_progress(
    run_id: &str,
    task_id: &str,
    attempt: u32,
    source: &str,
) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let run_id = sanitize_run_id(run_id);
    let key = format!("{task_id}:{attempt}");
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let Some(execution) = record.metadata["provider_executions"]
            .as_array_mut()
            .and_then(|executions| {
                executions
                    .iter_mut()
                    .find(|execution| execution["key"] == key)
            })
        else {
            return false;
        };
        if execution["state"] != json!("running") {
            return false;
        }
        let now = now_timestamp();
        if source == "workspace_activity" {
            execution["workspace_activity_observed_at"] = json!(now);
        }
        execution["heartbeat_at"] = json!(now);
        execution["heartbeat_source"] = json!(source);
        // The run's heartbeat follows its provider's progress, as it does at
        // provider-execution start: otherwise a provider working for longer
        // than a stall bound looks silent to every `updated_at` reader. A
        // runner-backed run's heartbeat is owned by the runner.
        if !record.is_runner_backed() {
            record.updated_at = Some(now);
        }
        true
    })?;
    record.ok_or_else(|| {
        Error::validation_invalid_argument(
            "provider_execution",
            "cannot attach workspace activity to an inactive provider execution",
            Some(key),
            None,
        )
    })
}

/// [`has_active_provider_execution`] against explicitly injected durable
/// lifecycle roots.
pub fn has_active_provider_execution_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    let record = lifecycle_store.read_record(&sanitize_run_id(run_id))?;
    Ok(record.metadata["provider_executions"]
        .as_array()
        .is_some_and(|executions| {
            executions
                .iter()
                .any(|execution| execution["state"] == json!("running"))
        }))
}

pub fn record_provider_execution_cleanup_elapsed_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    task_id: &str,
    attempt: u32,
    elapsed_ms: u64,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let execution_key = format!("{task_id}:{attempt}");
    let mut found = false;
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let Some(execution) = record
            .ensure_metadata_object()
            .get_mut("provider_executions")
            .and_then(Value::as_array_mut)
            .and_then(|executions| {
                executions
                    .iter_mut()
                    .find(|execution| execution["key"] == execution_key)
            })
        else {
            return false;
        };
        found = true;
        execution["post_provider_cleanup_elapsed_ms"] = json!(elapsed_ms);
        execution["post_provider_cleanup_finished_at"] = json!(now_timestamp());
        true
    })?;
    if !found {
        return Err(Error::internal_unexpected(
            "provider cleanup completed without its durable attempt record",
        ));
    }
    record.ok_or_else(|| Error::internal_unexpected("provider cleanup timing was unchanged"))
}

/// Attach the spawned child's identity inside an explicitly rooted store.
/// Test fixture for a standalone `child_attached` step: production launches
/// publish child and supervisor together through
/// [`record_claimed_detached_cook_handoff_supervision_in_store`].
///
/// The cancellation state this write reads — the record's own run state and the
/// fence it carries forward — is read inside the mutation, from the same store
/// the mutation lands in. Ambient, another home's parent could decide whether
/// this child is recorded as pending or already cancelled, and the durable
/// identity cancellation later signals on could be attached to a record no
/// cancellation in this store would ever reach.
#[cfg(any(test, feature = "test-support"))]
pub fn record_detached_cook_handoff_child_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    pid: u32,
    start_identity: homeboy_core::process::ProcessStartIdentity,
) -> Result<AgentTaskRunRecord> {
    let cook_id = sanitize_run_id(cook_id);
    let record = lifecycle_store.mutate_record(&cook_id, |record| {
        // A concurrent observer may have already terminalized the handoff
        // before this attachment write acquired the record lock. Keep that
        // classification intact for the launcher to report.
        if record.state().is_terminal() {
            return false;
        }
        let mut handoff = DetachedHandoff::new(DetachedAdmission::ChildAttached);
        handoff.child = Some(ProcessOwner {
            pid,
            start_identity: Some(start_identity),
            boot_id: None,
        });
        handoff.deadline = Some(detached_admission_deadline());
        record.set_detached_handoff_for_test(Some(handoff));
        record.updated_at = Some(now_timestamp());
        true
    })?;
    Ok(record.unwrap_or(lifecycle_store.read_record(&cook_id)?))
}

/// Persist the supervising daemon job inside an explicitly rooted store
/// (test fixture; see [`record_detached_cook_handoff_child_in_store`]).
///
/// The ownership guard — that this record really is the named Cook's handoff
/// parent — sits inside the mutation closure, so it is read from the store the
/// write lands in. This is also the transition to `supervising`, the admission
/// state that makes a lease live indefinitely, so a supervisor recorded against
/// another home's parent would leave this store's admission to expire while a
/// daemon was in fact supervising it.
#[cfg(any(test, feature = "test-support"))]
pub fn record_detached_cook_supervisor_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    job_id: &str,
) -> Result<()> {
    let cook_id = sanitize_run_id(cook_id);
    let job_id = job_id.to_string();
    let _ = lifecycle_store.mutate_record(&cook_id, |record| {
        if record.detached_handoff().is_none() {
            return false;
        }
        let handoff = record.detached_handoff_for_test();
        handoff.supervisor_job_id = Some(job_id);
        handoff.admission = DetachedAdmission::Supervising;
        true
    })?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub fn rewrite_record_for_test<F>(run_id: &str, mut rewrite: F) -> Result<AgentTaskRunRecord>
where
    F: FnMut(&mut AgentTaskRunRecord),
{
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let mut record = lifecycle_store.read_record(&sanitize_run_id(run_id))?;
    rewrite(&mut record);
    lifecycle_store.write_record(&record)?;
    record.revision = lifecycle_store.read_record(&record.run_id)?.revision;
    Ok(record)
}

/// Inject raw observation metadata for a corruption-recovery fixture.
///
/// This intentionally bypasses typed record and Lab handoff validation. Normal
/// test rewrites must use `rewrite_record_for_test`.
#[cfg(any(test, feature = "test-support"))]
pub fn inject_raw_record_metadata_for_corruption_test(
    run_id: &str,
    inject: impl FnOnce(&mut Value),
) -> Result<()> {
    store::inject_raw_record_metadata_for_corruption_test(&sanitize_run_id(run_id), inject)
}

#[derive(Debug, Clone)]
pub(crate) enum LocalProviderOwnerDecision {
    StayRunning,
    NotApplicable,
    Interrupted {
        has_succeeded: bool,
        has_failed: bool,
        has_cancelled: bool,
        recovery_identity: Vec<Value>,
    },
}

/// Annotate persisted local-provider owner identity without terminalizing.
/// Terminalization must persist an aggregate first.
pub(crate) fn annotate_local_provider_ownership(
    record: &mut AgentTaskRunRecord,
) -> LocalProviderOwnerDecision {
    if record.state() != RunExecutionState::Running || record.is_runner_backed() {
        return LocalProviderOwnerDecision::NotApplicable;
    }
    let identity_state = record
        .run_owner(super::RunOwnerRole::Provider)
        .and_then(super::StoredRunOwner::process_owner)
        .map(ProcessOwner::observation);
    let runner_live = record.owner_process_is_running();
    let Some(executions) = record
        .metadata
        .get_mut("provider_executions")
        .and_then(Value::as_array_mut)
    else {
        return LocalProviderOwnerDecision::NotApplicable;
    };

    let mut has_reconcilable_execution = false;
    let mut has_succeeded = false;
    let mut has_failed = false;
    let mut has_cancelled = false;
    let mut recovery_identity = Vec::new();
    let owner_state = json!(match identity_state {
        Some(homeboy_core::process::ProcessIdentityState::Live) => "live",
        Some(homeboy_core::process::ProcessIdentityState::Dead) => "dead",
        Some(homeboy_core::process::ProcessIdentityState::IdentityMismatch) => "identity_mismatch",
        _ => "unverifiable",
    });
    for execution in executions.iter_mut() {
        match execution["state"].as_str() {
            // A cancelled provider is terminal authority too. Excluding it left
            // an interrupted foreground Cook projected as running forever.
            Some("running") | Some("succeeded") | Some("failed") | Some("cancelled") => {
                has_reconcilable_execution = true;
                has_succeeded |= execution["state"] == json!("succeeded");
                has_failed |= execution["state"] == json!("failed");
                has_cancelled |= execution["state"] == json!("cancelled");
                recovery_identity.push(execution["owner_identity"].clone());
                execution["owner_state"] = owner_state.clone();
            }
            _ => {}
        }
    }
    let has_live_owner = has_reconcilable_execution
        && matches!(
            identity_state,
            Some(homeboy_core::process::ProcessIdentityState::Live)
        );
    let has_unverifiable_owner = has_reconcilable_execution
        && !matches!(
            identity_state,
            Some(
                homeboy_core::process::ProcessIdentityState::Live
                    | homeboy_core::process::ProcessIdentityState::Dead
                    | homeboy_core::process::ProcessIdentityState::IdentityMismatch
            )
        );
    // Provider exit does not release the Cook worker's custody: it still
    // harvests the result and commits the aggregate after the subprocess exits.
    if runner_live || has_live_owner || (has_unverifiable_owner && !has_failed && !has_cancelled) {
        return LocalProviderOwnerDecision::StayRunning;
    }
    if !has_reconcilable_execution {
        return LocalProviderOwnerDecision::NotApplicable;
    }
    LocalProviderOwnerDecision::Interrupted {
        has_succeeded,
        has_failed,
        has_cancelled,
        recovery_identity,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentTaskQueuedRunSkip {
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

#[derive(Debug, Default)]
pub struct AgentTaskQueuedRunClaim {
    pub record: Option<AgentTaskRunRecord>,
    pub skipped: Vec<AgentTaskQueuedRunSkip>,
    pub inspected: usize,
    pub admission_limit_reached: bool,
}

/// A claim call makes bounded, observable admission progress even when old
/// durable records are malformed: it inspects at most this many queued records
/// and reports each one it skipped.
pub const MAX_QUEUE_ADMISSION_RECORDS: usize = 64;

/// Claim the oldest executable queued record from an explicitly rooted store.
pub fn claim_next_eligible_queued_run_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
) -> Result<AgentTaskQueuedRunClaim> {
    claim_next_eligible_queued_run_with_preflight_in_store(lifecycle_store, |_, _| Ok(()))
}

/// Preflighted admission against an explicitly rooted store. The preflight
/// closure is the caller's own, so it is passed through untouched.
pub fn claim_next_eligible_queued_run_with_preflight_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    preflight: impl Fn(&AgentTaskRunRecord, &mut AgentTaskPlan) -> Result<()>,
) -> Result<AgentTaskQueuedRunClaim> {
    claim_next_eligible_queued_run_with_preflight_and_filter_in_store(
        lifecycle_store,
        |_| true,
        preflight,
    )
}

/// Scoped, preflighted admission against an explicitly rooted store, using the
/// default admission budget.
pub fn claim_next_eligible_queued_run_with_preflight_and_filter_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    include: impl Fn(&AgentTaskRunRecord) -> bool,
    preflight: impl Fn(&AgentTaskRunRecord, &mut AgentTaskPlan) -> Result<()>,
) -> Result<AgentTaskQueuedRunClaim> {
    claim_next_eligible_queued_run_with_preflight_and_filter_and_limit_in_store(
        lifecycle_store,
        include,
        MAX_QUEUE_ADMISSION_RECORDS,
        preflight,
    )
}

/// The whole claim, taken through one explicitly injected store.
///
/// This is the single body of the claim chain; every other `claim_next_*`
/// entry point narrows its arguments and delegates here. Each step is rooted in
/// `lifecycle_store` rather than the process environment:
///
/// * the queue scan reads that store's own observation database, so a claim
///   never inspects one queue and then wins a run in another,
/// * the controller-runtime and durable-plan preflight read that store's own
///   record and run directory,
/// * the atomic Running transition takes that store's own lifecycle lock through
///   [`mark_running_in_store`].
///
/// The `include` and `preflight` closures belong to the caller and are passed
/// through unchanged; neither is given a store it did not already have.
pub fn claim_next_eligible_queued_run_with_preflight_and_filter_and_limit_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    include: impl Fn(&AgentTaskRunRecord) -> bool,
    limit: usize,
    preflight: impl Fn(&AgentTaskRunRecord, &mut AgentTaskPlan) -> Result<()>,
) -> Result<AgentTaskQueuedRunClaim> {
    let mut queued: Vec<AgentTaskRunRecord> = lifecycle_store
        .read_records()?
        .into_iter()
        .filter(|record| {
            record.state() == RunExecutionState::Queued
                && !is_transport_proxy(record)
                && !is_unmaterialized_cook_admission(record)
                && include(record)
        })
        .collect();
    queued.sort_by(|left, right| {
        left.submitted_at
            .cmp(&right.submitted_at)
            .then_with(|| left.run_id.cmp(&right.run_id))
    });

    let mut skipped = Vec::new();
    let mut inspected = 0;
    for record in queued {
        if inspected == limit {
            return Ok(AgentTaskQueuedRunClaim {
                record: None,
                skipped,
                inspected,
                admission_limit_reached: true,
            });
        }
        inspected += 1;
        let mut plan = match load_controller_plan_in_store(lifecycle_store, &record.run_id) {
            Ok(plan) => plan,
            Err(error) => {
                skipped.push(queue_skip(&record, None, &error));
                continue;
            }
        };
        if let Err(error) = preflight(&record, &mut plan) {
            skipped.push(queue_skip(&record, Some(&plan), &error));
            continue;
        }
        // Plan binding and the queued-to-running transition share one config
        // lock. Preflight is deliberately outside that lock, but its result is
        // never persisted unless this consumer still owns the queued record.
        match lifecycle_store.bind_controller_plan_and_claim_queued_run(&record.run_id, &plan)? {
            Some(claimed) => {
                return Ok(AgentTaskQueuedRunClaim {
                    record: Some(claimed),
                    skipped,
                    inspected,
                    admission_limit_reached: false,
                })
            }
            // A concurrent consumer or operator changed the record after
            // preflight. That normal CAS loss is not a skip.
            None => continue,
        }
    }

    Ok(AgentTaskQueuedRunClaim {
        record: None,
        skipped,
        inspected,
        admission_limit_reached: false,
    })
}

/// Exact outbox child claim: no fleet read, and authorization is repeated under
/// the same lock as the queued-to-running transition after preflight.
pub(crate) fn claim_exact_execution_intent_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    intent: &crate::agent_task_service::ExecutionStepIntent,
    preflight: impl FnOnce(&AgentTaskRunRecord, &mut AgentTaskPlan) -> Result<()>,
) -> Result<Option<AgentTaskRunRecord>> {
    let record = lifecycle_store.read_record(&intent.subject_id)?;
    if !intent.authorizes(&record) {
        return Ok(None);
    }
    let mut plan = load_controller_plan_in_store(lifecycle_store, &record.run_id)?;
    preflight(&record, &mut plan)?;
    lifecycle_store.bind_controller_plan_and_claim_queued_run_when(
        &record.run_id,
        &plan,
        |current| intent.authorizes(current),
    )
}

/// Claim the oldest executable queued record from an explicitly rooted store,
/// discarding the skip diagnostics exactly as the ambient pair does.
pub fn claim_next_queued_run_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
) -> Result<Option<AgentTaskRunRecord>> {
    Ok(claim_next_eligible_queued_run_in_store(lifecycle_store)?.record)
}

fn queue_skip(
    record: &AgentTaskRunRecord,
    plan: Option<&AgentTaskPlan>,
    error: &Error,
) -> AgentTaskQueuedRunSkip {
    let diagnostic = redacted_queue_diagnostic(plan, error);
    AgentTaskQueuedRunSkip {
        run_id: record.run_id.clone(),
        submitted_at: Some(record.submitted_at.clone()),
        age_seconds: DateTime::parse_from_rfc3339(&record.submitted_at)
            .ok()
            .map(|submitted| {
                (Utc::now() - submitted.with_timezone(&Utc))
                    .num_seconds()
                    .max(0)
            }),
        dispatcher_kind: plan
            .and_then(|plan| plan.metadata.pointer("/attempt_dispatch/kind"))
            .and_then(Value::as_str)
            .and_then(trusted_dispatcher_kind),
        category: diagnostic.category.to_string(),
        error_code: diagnostic.error_code,
        summary: diagnostic.summary.clone(),
        provider_id: diagnostic.provider_id.clone(),
        required_environment_variables: diagnostic.required_environment_variables.clone(),
        reason: diagnostic.summary,
        remediation: QUEUE_SKIP_REMEDIATION.to_string(),
    }
}

pub(crate) fn trusted_dispatcher_kind(kind: &str) -> Option<String> {
    matches!(kind, "local" | "lab" | "test-detached").then(|| kind.to_string())
}

const QUEUE_SKIP_REMEDIATION: &str =
    "inspect retained diagnostics with: homeboy agent-task diagnose <run-id> --full";

struct RedactedQueueDiagnostic {
    category: &'static str,
    error_code: String,
    summary: String,
    provider_id: Option<String>,
    required_environment_variables: Vec<String>,
}

fn redacted_queue_diagnostic(
    plan: Option<&AgentTaskPlan>,
    error: &Error,
) -> RedactedQueueDiagnostic {
    let provider_id = plan.and_then(trusted_plan_provider_id);
    let required_environment_variables = plan
        .map(trusted_plan_environment_variables)
        .unwrap_or_default();
    let (category, summary) = if required_environment_variables.is_empty() {
        (
            "queue_admission_preflight_failed",
            "queued run failed admission preflight",
        )
    } else {
        (
            "required_environment_preflight_failed",
            "required environment is unavailable for queued execution",
        )
    };
    RedactedQueueDiagnostic {
        category,
        error_code: error.code.as_str().to_string(),
        summary: summary.to_string(),
        provider_id,
        required_environment_variables,
    }
}

fn trusted_plan_provider_id(plan: &AgentTaskPlan) -> Option<String> {
    plan.tasks
        .first()
        .and_then(|task| {
            task.executor
                .selector
                .as_deref()
                .or(Some(&task.executor.backend))
        })
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
        .map(str::to_string)
}

fn trusted_plan_environment_variables(plan: &AgentTaskPlan) -> Vec<String> {
    let mut names = BTreeSet::new();
    for name in plan
        .tasks
        .iter()
        .flat_map(|task| task.executor.secret_env.iter())
        .chain(
            plan.services
                .iter()
                .flat_map(|service| service.secret_env.iter()),
        )
    {
        if name.len() <= 128
            && !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        {
            names.insert(name.clone());
        }
    }
    names.into_iter().take(16).collect()
}

/// Return the immutable receiver acceptance receipt for one dispatch intent.
pub fn dispatch_acceptance_receipt_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    operation_key: &str,
) -> Result<Option<Value>> {
    let run_id = require_literal_run_id(run_id)?;
    Ok(lifecycle_store
        .read_record(&run_id)?
        .metadata
        .get("cook_dispatch_acceptance_receipts")
        .and_then(Value::as_array)
        .and_then(|receipts| {
            receipts
                .iter()
                .find(|receipt| receipt["operation_key"] == operation_key)
        })
        .cloned())
}

fn require_literal_run_id(run_id: &str) -> Result<String> {
    let sanitized = sanitize_run_id(run_id);
    if sanitized != run_id {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "a literal exact durable run id is required",
            Some(run_id.to_string()),
            None,
        ));
    }
    Ok(sanitized)
}

pub fn record_run_aggregate(
    run_id: &str,
    plan: &AgentTaskPlan,
    aggregate: &AgentTaskAggregate,
) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    record_run_aggregate_in_store(&lifecycle_store, run_id, plan, aggregate)
}

pub fn record_run_aggregate_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    plan: &AgentTaskPlan,
    aggregate: &AgentTaskAggregate,
) -> Result<AgentTaskRunRecord> {
    let mut record = lifecycle_store.read_record(&sanitize_run_id(run_id))?;
    record_aggregate_in_store(lifecycle_store, &mut record, plan, aggregate)
}

/// Reproject terminal artifacts from controller-owned durable state. This is a
/// recovery path for historical runner results whose aggregate was persisted
/// before the controller finalized its artifact-byte projection.
pub fn reconcile_terminal_artifact_projection(run_id: &str) -> Result<bool> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let mut record = lifecycle_store.read_record(&sanitize_run_id(run_id))?;
    if !record.state().is_terminal() {
        return Ok(false);
    }

    // Require the controller-owned plan as part of the durable lifecycle
    // contract even though artifact projection derives its byte checks from the
    // aggregate. The runner staging plan is never a recovery input.
    let _plan = lifecycle_store.read_controller_plan(&record.run_id)?;
    let aggregate = lifecycle_store.read_aggregate(&record.run_id)?;
    record_terminal_artifact_projection_in_store(&lifecycle_store, &mut record, &aggregate)?;
    update_cook_candidate_after_completion_in_store(&lifecycle_store, &record, &aggregate, None)?;
    Ok(true)
}

/// Whether answering for this record can require reaching the runner at all.
///
/// A controller-local run — no runner id, no runner job id, and no Lab handoff —
/// is fully described by durable controller state. Answering for it must never
/// depend on a runner being reachable (#10418): the sharpest symptom of the
/// wedged-Lab outage was `agent-task status <id>` failing to return a *known
/// controller-local* run because the read path unconditionally entered runner
/// reconciliation.
pub fn is_controller_local(record: &AgentTaskRunRecord) -> bool {
    record.runner_id().is_none()
        && record.runner_job_id().is_none()
        && record.lab_handoff().is_none()
}

/// Whether explicit convergence ([`reconcile_status_with_options`]) may reach the
/// runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentTaskRunnerProbe {
    /// Reach the runner only when the record is genuinely runner-backed and
    /// still running. This is the historical behavior for Lab runs and the
    /// default.
    #[default]
    WhenRunnerBacked,
    /// Never reach the runner. The answer comes from durable controller state
    /// alone and is labelled as such.
    Never,
}

/// Options for [`reconcile_status_with_options`].
#[derive(Debug, Clone, Copy, Default)]
pub struct AgentTaskStatusOptions {
    pub runner_probe: AgentTaskRunnerProbe,
}

/// What the read path actually did about the runner, reported alongside the
/// record so a caller can tell a complete answer from a deliberately-local one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AgentTaskRunnerProbePlan {
    /// Whether runner reconciliation was performed for this read.
    pub performed: bool,
    /// Why the runner was not reached, when it was not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<&'static str>,
    /// Whether this record is answerable entirely from controller-local state.
    pub controller_local: bool,
}

/// Bounded runner-owned evidence for a diagnostic read. Unlike status
/// reconciliation, this never changes the durable lifecycle record.
#[derive(Debug, Clone, Serialize)]
pub struct AgentTaskRunnerDiagnosticProbe {
    pub performed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

const RUNNER_DIAGNOSTIC_EVENT_LIMIT: usize = 12;

/// Read bounded evidence from the runner that owns an active or abnormal
/// terminal run. Controller-local and healthy successful records remain fully
/// local reads.
pub fn runner_diagnostic_probe(record: &AgentTaskRunRecord) -> AgentTaskRunnerDiagnosticProbe {
    runner_diagnostic_probe_with_policy(record, true)
}

/// Controller-local diagnostic read; never contacts the execution owner.
pub fn runner_diagnostic_probe_recorded(
    record: &AgentTaskRunRecord,
) -> AgentTaskRunnerDiagnosticProbe {
    runner_diagnostic_probe_with_policy(record, false)
}

fn runner_diagnostic_probe_with_policy(
    record: &AgentTaskRunRecord,
    live: bool,
) -> AgentTaskRunnerDiagnosticProbe {
    let runner_id = record.runner_id().map(str::to_string);
    let runner_job_id = record.runner_job_id().map(str::to_string);
    let applicable = matches!(
        record.state(),
        RunExecutionState::Queued | RunExecutionState::Running
    ) || (record.state().is_terminal()
        && record.state() != RunExecutionState::Succeeded);
    let skipped_reason = if is_controller_local(record) {
        Some(RUNNER_PROBE_SKIPPED_CONTROLLER_LOCAL)
    } else if !applicable {
        Some("healthy_terminal_record")
    } else if runner_id.is_none() {
        Some("missing_runner_id")
    } else if runner_job_id.is_none() {
        Some("missing_runner_job_id")
    } else if !live {
        Some("recorded_evidence_only")
    } else {
        None
    };
    let mut probe = AgentTaskRunnerDiagnosticProbe {
        performed: false,
        skipped_reason,
        runner_id,
        runner_job_id,
        snapshot: None,
        error: None,
    };
    let (Some(runner_id), Some(runner_job_id)) =
        (probe.runner_id.as_deref(), probe.runner_job_id.as_deref())
    else {
        return probe;
    };
    if probe.skipped_reason.is_some() {
        return probe;
    }
    probe.performed = true;
    match super::runner_continuation::with_runner_continuation(|provider| {
        provider.runner_job_log_snapshot(runner_id, runner_job_id)
    }) {
        Ok(snapshot) => {
            let event_count = snapshot.events.len();
            probe.snapshot = Some(json!({
                "job": snapshot.job,
                "events": snapshot.events.into_iter().take(RUNNER_DIAGNOSTIC_EVENT_LIMIT).collect::<Vec<_>>(),
                "events_omitted": event_count.saturating_sub(RUNNER_DIAGNOSTIC_EVENT_LIMIT),
            }));
        }
        Err(error) => probe.error = Some(error.message),
    }
    probe
}

/// The record is fully controller-local; the runner is irrelevant to the answer.
pub const RUNNER_PROBE_SKIPPED_CONTROLLER_LOCAL: &str = "controller_local_record";
/// The caller explicitly asked for a local-only answer.
pub const RUNNER_PROBE_SKIPPED_CALLER_OPTED_OUT: &str = "caller_opted_out";
/// A terminal / non-running record has no live runner job to reconcile.
pub const RUNNER_PROBE_SKIPPED_NOT_RUNNING: &str = "run_is_not_running";

/// Decide whether this read touches the runner. Pure so the "controller-local
/// answers locally" contract is directly testable.
pub fn runner_probe_plan(
    record: &AgentTaskRunRecord,
    options: AgentTaskStatusOptions,
) -> AgentTaskRunnerProbePlan {
    let controller_local = is_controller_local(record);
    let skipped_reason = if controller_local {
        Some(RUNNER_PROBE_SKIPPED_CONTROLLER_LOCAL)
    } else if options.runner_probe == AgentTaskRunnerProbe::Never {
        Some(RUNNER_PROBE_SKIPPED_CALLER_OPTED_OUT)
    } else if record.state() != RunExecutionState::Running {
        Some(RUNNER_PROBE_SKIPPED_NOT_RUNNING)
    } else {
        None
    };
    AgentTaskRunnerProbePlan {
        performed: skipped_reason.is_none(),
        skipped_reason,
        controller_local,
    }
}

/// A durable run record plus the runner-probe decision that produced it.
#[derive(Debug, Clone)]
pub struct AgentTaskStatusOutcome {
    pub record: AgentTaskRunRecord,
    pub runner_probe: AgentTaskRunnerProbePlan,
}

/// Read the bounded controller-owned lifecycle record. Reads never mutate
/// (#13697); the transitions a record's durable evidence implies are owned by
/// [`reconcile_status`] (#15718).
pub fn status(run_id: &str) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    status_in_store(&lifecycle_store, run_id)
}

/// Explicitly converge one run: apply the deferred-candidate, runner/daemon,
/// liveness, candidate-adoption, artifact-projection, and Cook-continuation
/// transitions its durable evidence already implies, and return the converged
/// record.
///
/// This is an action, not a read. Its owners are `agent-task reconcile <run>
/// --apply`, the daemon's stale-run sweep (through the same reconcile path), the
/// runner terminal observer, and the mutating commands that must decide from a
/// converged record (promotion, finalization, retry, cancellation, Cook
/// supervision). Status reads use [`status`] and never call this (#15718).
pub fn reconcile_status(run_id: &str) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    Ok(reconcile_status_in_store(
        &lifecycle_store,
        run_id,
        AgentTaskStatusOptions::default(),
        false,
    )?
    .record)
}

/// [`reconcile_status`] with explicit control over whether convergence may reach
/// the runner.
///
/// A controller-local record is always answered locally, regardless of options.
pub fn reconcile_status_with_options(
    run_id: &str,
    options: AgentTaskStatusOptions,
) -> Result<AgentTaskStatusOutcome> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    reconcile_status_in_store(&lifecycle_store, run_id, options, false)
}

/// Resolve a `CandidateRecoverable` latch left behind by a completed
/// candidate adoption on a record whose own execution never reached a
/// provider (a genuine pre-execution failure, durably preserved as
/// authenticated adoption provenance by `record_pre_execution_failure`).
///
/// `record_promotion_in_store`'s #14315 override only ever *sets*
/// `CandidateRecoverable` for a verification-pending or gate-failed
/// checkpoint; nothing reverts it once the adoption that latched it
/// concludes, so it stays latched permanently even after the adoption's
/// terminal outcome is known (homeboy#15008).
///
/// Reverting eagerly the moment `finish_candidate_adoption_in_store` marks
/// the adoption attempt itself completed would erase this record's chance to
/// be picked up by the continuation-enqueue reconciliation below: a
/// candidate-adoption review can dispatch remediation to a *different*,
/// still-pending run (`candidate_adoption.remediation_run_id`) before this
/// record's own outcome is knowable, and `enqueue_terminal_continuation`
/// deliberately only ever queues a continuation for `Succeeded` or
/// `CandidateRecoverable` records. So this waits
/// until any dispatched remediation is itself terminal — meaning there is
/// nothing left to resume — before restoring this record's true terminal
/// fact.
fn candidate_adoption_terminal_state_is_known(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> bool {
    if !CookRunState::of(record).recoverable
        || record.metadata.get("pre_execution_failure").is_none()
    {
        return false;
    }
    let Some(adoption) = record.candidate_adoption.as_ref() else {
        return false;
    };
    if !matches!(adoption.state.as_str(), "completed" | "failed") {
        return false;
    }
    adoption
        .remediation_run_id
        .as_deref()
        .is_none_or(|remediation_run_id| {
            lifecycle_store
                .read_record_bounded(remediation_run_id)
                .is_ok_and(|remediation| remediation.state().is_terminal())
        })
}

/// Admit terminal provider results to the durable Cook continuation queue.
/// Called from the terminal Lab projection path so it does not depend on a
/// later status read or explicit resume command.
pub fn reconcile_terminal_cook_provider_result(run_id: &str) -> Result<AgentTaskRunRecord> {
    reconcile_terminal_cook_provider_result_with_scheduler(
        run_id,
        crate::agent_task_service::schedule_terminal_cook_continuation,
    )
}

pub(crate) fn reconcile_terminal_cook_provider_result_with_scheduler(
    run_id: &str,
    schedule: impl FnOnce(&Value) -> Result<WorkIntentReceipt>,
) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    reconcile_terminal_cook_provider_result_in_store(&lifecycle_store, run_id, schedule)
}

pub(crate) fn reconcile_terminal_cook_provider_result_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    schedule: impl FnOnce(&Value) -> Result<WorkIntentReceipt>,
) -> Result<AgentTaskRunRecord> {
    let record = lifecycle_store.read_record(run_id)?;
    if !record.state().is_terminal() {
        return Ok(record);
    }
    let recipe_store =
        crate::agent_task_service::CookRecipeStore::for_lifecycle_store(lifecycle_store);
    let recipe = match record
        .metadata
        .get("cook_id")
        .and_then(Value::as_str)
        .map(|cook_id| recipe_store.load_recipe(cook_id))
        .transpose()?
    {
        Some(recipe) => recipe,
        None => match recipe_store.load_recipe_for_attempt(run_id, None)? {
            Some(recipe) => recipe,
            // Terminal Lab runs are also used outside Cook. They have no
            // continuation to enqueue and must leave their normal projection
            // path untouched.
            None => return Ok(record),
        },
    };
    let cook_id = recipe.cook_id;
    recipe_store.enqueue_terminal_continuation(&cook_id, run_id)?;
    // A terminal provider result supersedes any earlier consumer job; the
    // submission below hands the pending work to a new one.
    let record = record_continuation_scheduler(lifecycle_store, run_id, None)?;
    if let Some(super::CookContinuationWork {
        stage: super::CookContinuationStage::Pending { .. },
        generation,
        ..
    }) = record.cook_continuation_work()
    {
        // Submit from the terminal event, not from a later status read. The
        // durable pending continuation remains available to the daemon's
        // recovery pass if submission fails after the lifecycle write.
        let request = json!({
            "schema": "homeboy/terminal-cook-continuation-request/v1",
            "cook_id": cook_id,
            "run_id": run_id,
            "generation": generation,
        });
        // One terminal continuation at a time owns the Cook's active
        // controller key, and it drives later attempts inline. While one is
        // claimed, this attempt's result stays pending for that owner (or the
        // daemon recovery pass); submitting would collide with the owner's
        // active idempotency key (#16054).
        let mut continuation_running = false;
        for attempt in &recipe.attempts {
            // An attempt without a record has no continuation to run.
            if let Ok(attempt_record) = recipe_store.lifecycle_store().read_record(&attempt.run_id)
            {
                continuation_running |=
                    super::cook_run_state::cook_settlement(&attempt_record, &cook_id)?.running();
            }
        }
        if continuation_running {
            return Ok(record);
        }
        let receipt = schedule(&request)?;
        if let Some(job_id) = receipt.job_id() {
            lifecycle_store.advance_cook_continuation(run_id, |record, continuation, write| {
                if !continuation.work.as_ref().is_some_and(|work| {
                    work.generation == *generation
                        && matches!(work.stage, super::CookContinuationStage::Pending { .. })
                }) {
                    return false;
                }
                record.hand_run_owner(
                    write,
                    super::StoredRunOwner::job(
                        super::RunOwnerRole::ContinuationScheduler,
                        super::DaemonJobOwner::new(job_id),
                    ),
                );
                true
            })?;
        }
    }
    lifecycle_store.read_record(run_id)
}

/// The shared, store-rooted body of [`reconcile_status`] and
/// [`reconcile_status_with_options`].
///
/// Every durable write below names the installation the caller injected; the
/// expiry path's `LabHandoffLock::lock_in_store` advisory lock is taken on this
/// store's own `run_dir` (#7505). The Cook recipe store is *derived* from
/// `lifecycle_store.data_root()` rather than injected: it carries nothing but
/// that root, so a second parameter could only add a way for the two to
/// disagree.
///
/// Terminal transitions go through the compare-and-swap API
/// (`commit_terminal_record`, `project_terminal_aggregate`,
/// `transition_when`), so a converge that decided from a stale snapshot cannot
/// replace a concurrent terminal decision (#15718). A Cook alias's adoption
/// view is a projection, not a transition: it is applied to the returned record
/// only and never persisted ([`project_cook_alias_view_in_store`]).
pub fn reconcile_status_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    options: AgentTaskStatusOptions,
    exact: bool,
) -> Result<AgentTaskStatusOutcome> {
    let requested_run_id = sanitize_run_id(run_id);
    let resolved_run_id = if exact {
        requested_run_id.clone()
    } else {
        resolve_run_id_in_store(lifecycle_store, run_id)?
    };
    // Every convergence write is fenced on the revision it decided from. A
    // concurrent writer (a runner, the daemon's staging worker) makes one fail
    // without writing; the pass is re-decided from the fresh record (#15718).
    let mut attempts = 0;
    let (mut record, runner_probe) = loop {
        attempts += 1;
        match converge_resolved_run_in_store(lifecycle_store, &resolved_run_id, options) {
            Err(error)
                if attempts < super::terminal_transition::TRANSITION_RETRY_ATTEMPTS
                    && super::terminal_transition::is_transition_conflict(&error) => {}
            converged => break converged?,
        }
    };
    project_cook_alias_view_in_store(lifecycle_store, &mut record, &requested_run_id, exact);
    Ok(AgentTaskStatusOutcome {
        record,
        runner_probe,
    })
}

/// A Cook alias's adoption view of its latest attempt. It is a projection of
/// the indexed attempts, not a transition, so it is applied to the returned
/// record and never persisted (#15718).
fn project_cook_alias_view_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    requested_run_id: &str,
    exact: bool,
) {
    if exact || requested_run_id == record.run_id {
        return;
    }
    let Ok(index) = lifecycle_store.read_cook_index(requested_run_id) else {
        return;
    };
    project_cook_alias_adoption_in_store(lifecycle_store, record, &index);
    let metadata = record.ensure_metadata_object();
    metadata.insert("cook_alias".to_string(), json!(requested_run_id));
    metadata.insert(
        "cook_index".to_string(),
        serde_json::to_value(index).unwrap_or(Value::Null),
    );
}

fn converge_resolved_run_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    resolved_run_id: &str,
    options: AgentTaskStatusOptions,
) -> Result<(AgentTaskRunRecord, AgentTaskRunnerProbePlan)> {
    // Each phase runs in its own stack frame: convergence is reached from
    // deep inside Cook execution, and the continuation write below re-enters
    // the lifecycle store.
    let (record, runner_probe) =
        reconcile_resolved_run_state_in_store(lifecycle_store, resolved_run_id, options)?;
    let record = signal_cook_continuation_in_store(lifecycle_store, record)?;
    Ok((record, runner_probe))
}

/// Converges a resolved run's durable state with its owners, runner, and
/// aggregate, and returns the runner probe it performed.
fn reconcile_resolved_run_state_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    resolved_run_id: &str,
    options: AgentTaskStatusOptions,
) -> Result<(AgentTaskRunRecord, AgentTaskRunnerProbePlan)> {
    // A candidate adoption whose owner process died is interrupted. Decided
    // from a fresh read under the store lock, not from a caller copy.
    lifecycle_store.advance_when(
        resolved_run_id,
        AgentTaskAdvance::CandidateAdoption,
        reconcile_candidate_adoption,
    )?;
    let mut record = lifecycle_store.read_record(resolved_run_id)?;
    if super::lifecycle_runner_projection::lost_observation_write(&record) {
        super::lab_handoff_reconciliation::observe_terminal_runner_record_in_store(
            lifecycle_store,
            &mut record,
            true,
        )?;
        record = lifecycle_store.read_record(resolved_run_id)?;
    }
    if recover_reserved_lab_runner_job_in_store(lifecycle_store, resolved_run_id)? {
        record = lifecycle_store.read_record(resolved_run_id)?;
    }
    if has_expired_pending_runner_submission_intent(&record, chrono::Utc::now()) {
        let _ = expire_unaccepted_lab_handoff_in_store(lifecycle_store, resolved_run_id)?;
        record = lifecycle_store.read_record(resolved_run_id)?;
    }
    // A queued Cook admission whose claiming step exited before anything
    // materialized is daemon work, not a stale owner (#18377).
    if has_orphaned_unmaterialized_cook_admission(&record)
        && requeue_orphaned_unmaterialized_cook_admission_in_store(
            lifecycle_store,
            resolved_run_id,
        )?
    {
        record = lifecycle_store.read_record(resolved_run_id)?;
    }
    // The remote daemon can evict a completed job before a restarted controller
    // projects it. Recover the aggregate and artifacts from the terminal result
    // retained on the run record before querying the live runner.
    if project_persisted_terminal_runner_events_in_store(lifecycle_store, &mut record)? {
        record = lifecycle_store.read_record(resolved_run_id)?;
    }
    super::cancellation::reconcile_controller_job_cancellation_in_store(
        lifecycle_store,
        &mut record,
    )?;
    if !record.state().is_terminal() {
        let controller_plan = lifecycle_store.read_controller_plan(&record.run_id)?;
        if let Ok(aggregate) = lifecycle_store.read_aggregate(&record.run_id) {
            let mut reconciled = record.clone();
            let projection_plan = aggregate_projection_plan(&controller_plan, &aggregate);
            apply_aggregate_to_record(&mut reconciled, &projection_plan, &aggregate);

            if reconciled != record {
                let committed = if reconciled.state().is_terminal() {
                    lifecycle_store
                        .project_terminal_aggregate(&reconciled, record.state(), &aggregate)
                        .map(|committed| reconciled = committed)
                } else if reconciled.state() != record.state() {
                    lifecycle_store.advance_record(
                        &mut reconciled,
                        AgentTaskAdvance::Start,
                        |_, _| Ok(()),
                    )
                } else {
                    lifecycle_store
                        .mutate_record(resolved_run_id, |stored| {
                            if stored.state() != record.state()
                                || stored.lab_handoff() != record.lab_handoff()
                            {
                                return RecordMutation::Skip;
                            }
                            apply_aggregate_to_record(stored, &projection_plan, &aggregate);
                            if stored.state() == record.state() {
                                RecordMutation::RenewWorkspace
                            } else {
                                RecordMutation::Skip
                            }
                        })
                        .map(|committed| reconciled = committed.unwrap_or(record.clone()))
                };
                if let Err(error) = committed {
                    reconciled
                        .ensure_metadata_object()
                        .insert("finalization_error".to_string(), json!(error.message));
                }

                record = reconciled;
            }
        }
    }
    if record.state() == RunExecutionState::Running && !record.is_runner_backed() {
        let mut interrupted = false;
        if let Some(committed) = lifecycle_store.mutate_record(resolved_run_id, |stored| {
            let decision = annotate_local_provider_ownership(stored);
            interrupted = matches!(decision, LocalProviderOwnerDecision::Interrupted { .. });
            if matches!(decision, LocalProviderOwnerDecision::StayRunning) {
                RecordMutation::RenewWorkspace
            } else {
                RecordMutation::Skip
            }
        })? {
            record = committed;
        } else if interrupted {
            record = record_interrupted_local_owner_in_store(lifecycle_store, resolved_run_id)?;
        }
    }
    // The only genuinely-remote step. Skipping it for a controller-local
    // record is what keeps this answerable while the Lab is wedged (#10418).
    let runner_probe = runner_probe_plan(&record, options);
    if runner_probe.performed {
        reconcile_runner_job_state_in_store(lifecycle_store, &mut record, true)?;
    }
    // A `CandidateRecoverable` latch whose adoption (and any dispatched
    // remediation) concluded resolves to the record's true terminal fact,
    // re-decided from the stored record under compare-and-swap.
    if candidate_adoption_terminal_state_is_known(lifecycle_store, &record) {
        if let Some(committed) = lifecycle_store.transition_when(&record.run_id, |stored, _| {
            candidate_adoption_terminal_state_is_known(lifecycle_store, stored).then(|| {
                AgentTaskTransition::Terminate {
                    outcome: RunExecutionState::Failed,
                    metadata: serde_json::Map::new(),
                }
            })
        })? {
            record = committed;
        }
    }
    if record.state().is_terminal() {
        if let Ok(aggregate) = lifecycle_store.read_aggregate(&record.run_id) {
            if !crate::agent_task_lifecycle::terminal_artifact_projection_is_verified_in_store(
                lifecycle_store,
                &record,
                &aggregate,
            )? {
                crate::agent_task_lifecycle::record_terminal_artifact_projection_in_store(
                    lifecycle_store,
                    &mut record,
                    &aggregate,
                )?;
            }
        }
    }
    Ok((record, runner_probe))
}

/// Writes the durable Cook continuation signal for a converged run.
fn signal_cook_continuation_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    mut record: AgentTaskRunRecord,
) -> Result<AgentTaskRunRecord> {
    let recipe_store =
        crate::agent_task_service::CookRecipeStore::for_lifecycle_store(lifecycle_store);
    // Convergence only writes the durable continuation signal. The separate
    // consumer owns execution and cannot inherit a local closure.
    let state = CookRunState::of(&record);
    if state.recoverable || state.phase == CookRunPhase::Succeeded {
        let recipe_by_cook_id = record
            .metadata
            .get("cook_id")
            .and_then(Value::as_str)
            .map(|cook_id| recipe_store.load_recipe(cook_id))
            .transpose();
        let recipe = match recipe_by_cook_id {
            Ok(Some(recipe)) => Ok(Some(recipe)),
            Ok(None) => recipe_store.load_recipe_for_attempt(&record.run_id, Some(&record)),
            Err(error) => Err(error),
        };
        match recipe {
            Ok(Some(recipe)) => {
                let cook_id = recipe.cook_id.clone();
                // The recipe half comes from the derived recipe store; the
                // controller plan this validates against is lifecycle state and
                // comes from the injected lifecycle store. `validate_recipe_attempt_record`
                // reads that plan ambiently, which is why the
                // `_with_controller_plan` form is used here instead.
                let attempt_validation = load_controller_plan_in_store(
                    lifecycle_store,
                    &record.run_id,
                )
                .and_then(|controller_plan| {
                    crate::agent_task_service::validate_recipe_attempt_record_with_controller_plan(
                        &recipe,
                        &record.run_id,
                        &record,
                        &controller_plan,
                    )
                });
                match attempt_validation {
                    Ok(()) => {
                        if let Some(reason) =
                            crate::agent_task_lifecycle::terminal_artifact_projection_readiness_in_store(
                                lifecycle_store,
                                &record.run_id,
                            )?
                        {
                            record = record_continuation_scheduler(
                                lifecycle_store,
                                &record.run_id,
                                Some(super::CookContinuationScheduler::AwaitingArtifactProjection {
                                    reason,
                                }),
                            )?;
                            return Ok(record);
                        }
                        // The enqueue writes continuation state onto the
                        // durable record, so the record is re-read after it.
                        match recipe_store.enqueue_terminal_continuation(&cook_id, &record.run_id) {
                            Ok(_) => record = lifecycle_store.read_record(&record.run_id)?,
                            Err(error) => {
                                record = record_continuation_scheduling_failure(
                                    lifecycle_store,
                                    &record.run_id,
                                    &error,
                                )?;
                            }
                        }
                    }
                    Err(error) => {
                        record = record_continuation_scheduling_failure(
                            lifecycle_store,
                            &record.run_id,
                            &error,
                        )?;
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                record = record_continuation_scheduling_failure(
                    lifecycle_store,
                    &record.run_id,
                    &error,
                )?;
            }
        }
    }
    Ok(record)
}

/// Record how the consumer of a terminal attempt's continuation was
/// scheduled, and return the committed record.
fn record_continuation_scheduler(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    scheduler: Option<super::CookContinuationScheduler>,
) -> Result<AgentTaskRunRecord> {
    let role = super::RunOwnerRole::ContinuationScheduler;
    lifecycle_store.advance_cook_continuation(run_id, |record, continuation, write| {
        if continuation.scheduler == scheduler && record.run_owner(role).is_none() {
            return false;
        }
        record.release_run_owner(write, role);
        continuation.scheduler.clone_from(&scheduler);
        true
    })?;
    lifecycle_store.read_record(run_id)
}

fn record_continuation_scheduling_failure(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    error: &homeboy_core::Error,
) -> Result<AgentTaskRunRecord> {
    record_continuation_scheduler(
        lifecycle_store,
        run_id,
        Some(super::CookContinuationScheduler::Failed {
            error_code: error.code.as_str().to_string(),
            message: error.message.clone(),
        }),
    )
}

/// [`status`] against explicitly injected durable lifecycle roots.
pub fn status_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskRunRecord> {
    let resolved_run_id = resolve_run_id_in_store(lifecycle_store, run_id)?;
    lifecycle_store.read_record_bounded(&resolved_run_id)
}

/// A sorted durable snapshot; explicit reconciliation owns all lifecycle repair.
pub fn list_records_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
) -> Result<Vec<AgentTaskRunRecord>> {
    Ok(list_records_with_health_in_store(lifecycle_store)?.0)
}

/// [`list_records_with_health`] against explicitly injected durable lifecycle
/// roots.
///
/// The health summary and records are one non-reconciling durable snapshot from
/// the same installation.
pub fn list_records_with_health_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
) -> Result<(Vec<AgentTaskRunRecord>, AgentTaskRecordHealthSummary)> {
    let (mut records, health) = lifecycle_store.read_all_records_with_health()?;
    sort_records_newest_first(&mut records);
    Ok((records, health))
}

/// Read every durable registry record without runner reconciliation.
///
/// Exact-match discovery uses this path so filtering happens before a result is
/// selected rather than against the ordinary bounded display snapshot.
#[cfg(test)]
pub(crate) fn read_all_records_with_health(
) -> Result<(Vec<AgentTaskRunRecord>, AgentTaskRecordHealthSummary)> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let (mut records, health) = lifecycle_store.read_all_records_with_health()?;
    sort_records_newest_first(&mut records);
    Ok((records, health))
}

pub(crate) fn sort_records_newest_first(records: &mut [AgentTaskRunRecord]) {
    records.sort_by(|left, right| {
        right
            .updated_at
            .as_ref()
            .unwrap_or(&right.submitted_at)
            .cmp(left.updated_at.as_ref().unwrap_or(&left.submitted_at))
            .then_with(|| right.submitted_at.cmp(&left.submitted_at))
            .then_with(|| right.run_id.cmp(&left.run_id))
    });
}

pub fn run_record_exists(run_id: &str) -> Result<bool> {
    store::record_exists(&sanitize_run_id(run_id))
}

/// [`run_record_exists`] against explicitly injected durable lifecycle roots.
pub fn run_record_exists_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    lifecycle_store.record_exists(&sanitize_run_id(run_id))
}

/// Non-initializing durable existence check for read-only diagnostics.
pub fn run_record_exists_readonly(run_id: &str) -> Result<bool> {
    store::record_exists_readonly(&sanitize_run_id(run_id))
}

/// [`run_record_exists_readonly`] against explicitly injected durable lifecycle
/// roots.
pub fn run_record_exists_readonly_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    lifecycle_store.record_exists_readonly(&sanitize_run_id(run_id))
}

/// Non-initializing resolved existence check against explicitly injected
/// durable lifecycle roots. Routing must not run startup migration while
/// deciding which machine owns a read-only command.
pub fn run_record_exists_resolved_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    let exact = sanitize_run_id(run_id);
    // A Cook root can already be durable while its latest alias names an
    // attempt the daemon has yet to materialize. The alias does not transfer
    // the root's ownership to another placement.
    if lifecycle_store.record_exists_readonly(&exact)? {
        return Ok(true);
    }
    let resolved = resolve_run_id_in_store(lifecycle_store, &exact)?;
    if resolved == exact {
        return Ok(false);
    }
    lifecycle_store.record_exists_readonly(&resolved)
}

/// Stamp the resume request and re-enter Running inside an explicitly rooted
/// store.
///
/// The resume stamp and guarded state transition use the same store.
pub(crate) fn mark_resuming_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskRunRecord> {
    let mut refused = None;
    lifecycle_store.mutate_record(&sanitize_run_id(run_id), |record| {
        if matches!(
            record.state(),
            RunExecutionState::Succeeded
                | RunExecutionState::PartialFailure
                | RunExecutionState::Failed
                | RunExecutionState::Cancelled
        ) {
            refused = Some(Error::validation_invalid_argument(
                "run_id",
                format!(
                    "agent-task run '{}' is already terminal with state {:?}",
                    record.run_id,
                    record.state()
                ),
                Some(record.run_id.clone()),
                None,
            ));
            return RecordMutation::Skip;
        }
        record
            .ensure_metadata_object()
            .insert("resume_requested_at".to_string(), json!(now_timestamp()));
        RecordMutation::RenewWorkspace
    })?;
    if let Some(error) = refused {
        return Err(error);
    }
    mark_running_in_store(lifecycle_store, run_id)
}

/// Retry a run through the reserved lifecycle path. Generic Lab replay requires
/// controller workspace preflight and cannot use this entry point.
pub fn retry(run_id: &str, requested_run_id: Option<&str>) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let source_run_id = resolve_run_id_in_store(&lifecycle_store, run_id)?;
    let plan = load_controller_plan_in_store(&lifecycle_store, &source_run_id)?;
    if plan.metadata.get("generic_lab_command_replay").is_some() {
        return Err(Error::validation_invalid_argument(
            "generic_lab_command_replay",
            "generic Lab replay requires controller workspace preflight",
            Some(source_run_id),
            None,
        ));
    }
    let source = lifecycle_store.read_record(&source_run_id)?;
    if let Some(cook_id) = source.metadata["cook_id"].as_str() {
        if crate::agent_task_service::CookRecipeStore::for_lifecycle_store(&lifecycle_store)
            .recipe_exists(cook_id)
        {
            return crate::agent_task_service::retry(
                &source_run_id,
                crate::agent_task_service::AgentTaskRetryOptions {
                    new_run_id: requested_run_id,
                    ..Default::default()
                },
            )
            .map(|retry| retry.record);
        }
    }
    retry_with_force_in_store(&lifecycle_store, run_id, requested_run_id, false)
}

/// Refuse retries that have no executable plan or admission owner. A Cook
/// with recorded admission inputs is relaunched by `recover`, not `retry`.
pub fn unmaterialized_cook_retry_error(source: &AgentTaskRunRecord) -> Error {
    let message = if unmaterialized_cook_admission_inputs(source).is_some() {
        format!(
            "Cook '{id}' has no replayable materialization identity; relaunch it from its recorded admission inputs with: homeboy agent-task recover {id}",
            id = source.run_id
        )
    } else {
        unmaterialized_cook_relaunch_guidance(source)
    };
    Error::validation_invalid_argument("retry", message, Some(source.run_id.clone()), None)
}

/// The recorded admission inputs of an unmaterialized Cook, when present.
pub fn unmaterialized_cook_admission_inputs(source: &AgentTaskRunRecord) -> Option<&Value> {
    source
        .unmaterialized_admission()
        .and_then(UnmaterializedAdmission::inputs)
}

/// Admit a fresh Cook from the recorded admission inputs of an unmaterialized
/// source Cook through the same unmaterialized admission path `cook` uses.
///
/// The relaunch gets a fresh run id; the source records it as `recovered_by`
/// and the relaunch records `recovered_from`. A replay returns the existing
/// relaunch (`true`). Missing or changed inputs are refused with the relaunch
/// guidance.
pub fn relaunch_unmaterialized_cook_in_store(
    store: &AgentTaskLifecycleStore,
    source_id: &str,
) -> Result<(AgentTaskRunRecord, bool)> {
    let source_id = sanitize_run_id(source_id);
    store.with_store_lock(|| {
        let source = store.read_record(&source_id)?;
        if let Some(existing) = source.metadata["recovered_by"]["run_id"].as_str() {
            if let Ok(existing) = store.read_record(existing) {
                return Ok((existing, true));
            }
        }
        let refuse = |message: String| {
            Error::validation_invalid_argument(
                "recover",
                format!(
                    "{message}. {}",
                    unmaterialized_cook_relaunch_guidance(&source)
                ),
                Some(source.run_id.clone()),
                None,
            )
        };
        let Some(binding) = source
            .unmaterialized_admission()
            .filter(|admission| admission.inputs().is_some())
            .map(|admission| &admission.binding)
        else {
            return Err(refuse("the Cook has no recorded admission inputs".into()));
        };
        crate::agent_task_service::prepare_admission_arguments(binding, &source.run_id)
            .map_err(|error| refuse(error.message))?;
        let relaunch_id = format!("agent-task-{}", uuid::Uuid::new_v4());
        let mut relaunch_binding = binding.clone();
        let inputs = &mut relaunch_binding["admission_inputs"];
        inputs["cook_id"] = json!(relaunch_id);
        if let Some(argv) = inputs["argv"].as_array_mut() {
            let mut replace_next = false;
            for argument in argv.iter_mut() {
                if replace_next {
                    *argument = json!(relaunch_id);
                    replace_next = false;
                } else if argument == "--run-id" {
                    replace_next = true;
                } else if argument
                    .as_str()
                    .is_some_and(|value| value.starts_with("--run-id="))
                {
                    *argument = json!(format!("--run-id={relaunch_id}"));
                }
            }
        }
        // The relaunch reads the source's published, hash-verified inputs; it
        // has no staging directory of its own to publish.
        if let Some(object) = relaunch_binding.as_object_mut() {
            object.remove("input_publication");
        }
        crate::agent_task_service::prepare_admission_arguments(&relaunch_binding, &relaunch_id)
            .map_err(|error| refuse(error.message))?;
        let recovered_at = chrono::Utc::now().to_rfc3339();
        let mut metadata = serde_json::Map::new();
        metadata.insert(
            "recovered_from".to_string(),
            json!({ "run_id": source.run_id, "recovered_at": recovered_at }),
        );
        let relaunch = record_unmaterialized_cook_admission_locked(
            store,
            &relaunch_id,
            relaunch_binding,
            "queued",
            &format!("relaunched from Cook {}", source.run_id),
            metadata,
        )?;
        store.mutate_record(&source.run_id, |record| {
            record.metadata["recovered_by"] =
                json!({ "run_id": relaunch.run_id, "recovered_at": recovered_at });
            true
        })?;
        Ok((relaunch, false))
    })
}

/// Why an unmaterialized Cook cannot be retried, and the runnable `cook`
/// command that re-launches it from its durable admission inputs.
pub fn unmaterialized_cook_relaunch_guidance(source: &AgentTaskRunRecord) -> String {
    let guidance = cook_admission_replay_argv(source).map_or_else(
        |_| "re-run the original homeboy agent-task cook command with a fresh --run-id".to_string(),
        |argv| {
            format!(
                "re-launch with: {}",
                homeboy_core::engine::shell::quote_args(&argv)
            )
        },
    );
    format!(
        "Cook '{}' has no replayable materialization identity; {guidance}",
        source.run_id
    )
}

/// The `homeboy agent-task cook ...` command a past Cook was admitted with,
/// rebuilt from its recorded admission argv so it runs as-is.
///
/// The binary path, controller-only flags (`--wait`, `--run-id`) and the
/// notification transport/route are dropped. Each admission token resolves to
/// a value `cook` accepts: the snapshotted prompt as `@<path>` (the only
/// admission input `cook` reads through `@`), other recorded values inline.
/// File inputs (`--verify-file`, `--provider-config`, ...) were recorded as
/// their snapshot paths and are kept. `Err` names why there is no replay.
pub fn cook_admission_replay_argv(
    source: &AgentTaskRunRecord,
) -> std::result::Result<Vec<String>, String> {
    let inputs = unmaterialized_cook_admission_inputs(source)
        .ok_or("the Cook has no recorded admission argv (it predates admission input recording or was not admitted through the detached Cook queue)")?;
    let recorded = inputs["argv"]
        .as_array()
        .ok_or("the Cook's admission inputs carry no argv")?;
    let mut tokens = Vec::new();
    for reference in inputs["input_refs"].as_array().into_iter().flatten() {
        let (Some(token), Some(path)) =
            (reference["argv_token"].as_str(), reference["path"].as_str())
        else {
            continue;
        };
        let value = if reference["kind"] == "prompt" {
            format!("@{path}")
        } else {
            std::fs::read_to_string(path).map_err(|error| {
                format!("the admission input snapshot {path} is unavailable: {error}")
            })?
        };
        tokens.push((token, value));
    }
    let resolve = |argument: &str| {
        for (token, value) in &tokens {
            if argument == *token {
                return value.clone();
            }
            if let Some(flag) = argument
                .strip_suffix(token)
                .filter(|flag| flag.ends_with('='))
            {
                return format!("{flag}{value}");
            }
        }
        argument.to_string()
    };
    let mut arguments = recorded.iter().filter_map(Value::as_str).peekable();
    // Admission argv may include the binary path; drop it.
    if arguments
        .peek()
        .is_some_and(|first| *first != "agent-task" && !first.starts_with('-'))
    {
        arguments.next();
    }
    let mut command = vec!["homeboy".to_string()];
    let mut forwarded = false;
    let mut skip_value = false;
    for argument in arguments {
        forwarded |= argument == "--";
        if forwarded {
            command.push(argument.to_string());
            continue;
        }
        if std::mem::take(&mut skip_value) {
            continue;
        }
        let flag = argument.split('=').next().unwrap_or(argument);
        match flag {
            "--wait" => {}
            "--run-id" | "--notification-transport" | "--notification-route" => {
                skip_value = !argument.contains('=');
            }
            _ => command.push(resolve(argument)),
        }
    }
    if command.len() > 1 {
        Ok(command)
    } else {
        Err("the Cook's admission argv is empty".to_string())
    }
}

/// Whether a persisted plan contains enough source identity to offer a retry
/// that can be materialized without consulting the caller's current directory.
pub fn plan_has_retry_materialization_identity(plan: &AgentTaskPlan) -> bool {
    if plan.tasks.iter().any(|task| {
        task.workspace
            .root
            .as_deref()
            .or_else(|| {
                task.executor
                    .config
                    .get("workspace_root")
                    .and_then(Value::as_str)
            })
            .or_else(|| {
                task.metadata
                    .get("workspace")
                    .and_then(|workspace| workspace.get("root"))
                    .and_then(Value::as_str)
            })
            .is_some_and(|root| !root.trim().is_empty())
    }) {
        return true;
    }

    let Some(replay) = plan.metadata.get("generic_lab_command_replay") else {
        return false;
    };
    replay.get("schema").and_then(Value::as_str) == Some("homeboy/generic-lab-command-replay/v1")
        && replay
            .get("normalized_args")
            .and_then(Value::as_array)
            .is_some_and(|args| !args.is_empty())
        && replay
            .pointer("/materialization/canonical_root")
            .and_then(Value::as_str)
            .is_some_and(|root| !root.trim().is_empty())
        && replay
            .pointer("/materialization/content_identity")
            .and_then(Value::as_str)
            .is_some_and(|identity| !identity.trim().is_empty())
}

/// Reserve one successor for the complete retry lineage inside an explicitly
/// rooted store. The advisory lock is taken beside that store's own run
/// directory, so two roots reserve independently instead of contending for the
/// ambient lineage.
pub(crate) fn retry_with_force_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    requested_run_id: Option<&str>,
    force: bool,
) -> Result<AgentTaskRunRecord> {
    retry_with_force_inner_in_store(
        lifecycle_store,
        run_id,
        requested_run_id,
        force,
        true,
        None,
        None,
    )
}

/// A recipe-owned retry's reservation: the successor's submission metadata and
/// the preparation frozen against its source attempt.
pub(crate) struct RetryReservation {
    pub metadata: serde_json::Map<String, Value>,
    pub preparation: crate::agent_task_service::RetryPreparation,
}

/// Reserve a retry after revalidating the action while the lineage lock is held.
pub(crate) fn retry_with_force_and_metadata_and_preflight_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    requested_run_id: Option<&str>,
    force: bool,
    reservation: RetryReservation,
    preflight: &dyn Fn(&AgentTaskPlan) -> Result<()>,
) -> Result<AgentTaskRunRecord> {
    retry_with_force_inner_in_store(
        lifecycle_store,
        run_id,
        requested_run_id,
        force,
        true,
        Some(reservation),
        Some(preflight),
    )
}

pub(crate) fn retry_with_force_and_preflight_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    requested_run_id: Option<&str>,
    force: bool,
    preflight: &dyn Fn(&AgentTaskPlan) -> Result<()>,
) -> Result<AgentTaskRunRecord> {
    retry_with_force_inner_in_store(
        lifecycle_store,
        run_id,
        requested_run_id,
        force,
        true,
        None,
        Some(preflight),
    )
}

fn retry_with_force_inner_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    requested_run_id: Option<&str>,
    force: bool,
    enforce_lineage_reservation: bool,
    reservation: Option<RetryReservation>,
    preflight: Option<&dyn Fn(&AgentTaskPlan) -> Result<()>>,
) -> Result<AgentTaskRunRecord> {
    retry_with_runtime_admission_with_metadata_in_store(
        lifecycle_store,
        run_id,
        requested_run_id,
        force,
        enforce_lineage_reservation,
        reservation,
        preflight,
        None,
        |_| Ok(homeboy_core::controller_runtime::current()),
    )
}

/// Admit one retry successor into an explicitly rooted store.
///
/// This is the whole re-entry decision, and every input to it follows the
/// injected root. The source record and the Cook alias that resolves it come
/// from this store, so a Cook id cannot resolve against another home's index and
/// mint a successor over a live Cook here. The lineage walk that finds the root
/// of the `retry_of` chain reads this store's records, the lineage reservation
/// lock is taken beside this store's own run directory, and the successor scan
/// that decides "is a retry already active?" reads this store's observation
/// database — a scan that answered ambiently would refuse a legitimate retry
/// because another home holds an active successor, or, far worse, admit a second
/// live successor because the active one it should have seen was recorded here.
/// The plan, the acceptance-repair lineage write, and the retry lineage stamped
/// back onto the source and root records all follow the same store.
///
/// The controller-runtime admission and its queue projection are deliberately
/// left as parameters, exactly as `submit_plan_with_runtime_admission_in_store`
/// leaves them. Admission itself is machine-global by design — it writes under
/// `paths::controller_runtimes_store()` and takes a cross-process lock — but the
/// cancellation check inside it reads *lifecycle* state, and that read is rooted
/// by the caller that owns the store.
#[cfg(test)]
pub(crate) fn retry_with_runtime_admission_in_store<F>(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    requested_run_id: Option<&str>,
    force: bool,
    enforce_lineage_reservation: bool,
    admission_status: Option<&dyn Fn(&str) -> Option<Value>>,
    admit_runtime: F,
) -> Result<AgentTaskRunRecord>
where
    F: FnOnce(&str) -> Result<Value>,
{
    retry_with_runtime_admission_with_metadata_in_store(
        lifecycle_store,
        run_id,
        requested_run_id,
        force,
        enforce_lineage_reservation,
        None,
        None,
        admission_status,
        admit_runtime,
    )
}

fn retry_with_runtime_admission_with_metadata_in_store<F>(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    requested_run_id: Option<&str>,
    force: bool,
    enforce_lineage_reservation: bool,
    reservation: Option<RetryReservation>,
    preflight: Option<&dyn Fn(&AgentTaskPlan) -> Result<()>>,
    admission_status: Option<&dyn Fn(&str) -> Option<Value>>,
    admit_runtime: F,
) -> Result<AgentTaskRunRecord>
where
    F: FnOnce(&str) -> Result<Value>,
{
    let source = lifecycle_store.read_record(&resolve_run_id_in_store(lifecycle_store, run_id)?)?;
    if let Some(cook_id) = source.metadata["cook_id"].as_str() {
        let recipes =
            crate::agent_task_service::CookRecipeStore::for_lifecycle_store(lifecycle_store);
        if recipes.recipe_exists(cook_id) && reservation.is_none() {
            let command = format!("homeboy agent-task recover {cook_id}");
            return Err(Error::validation_invalid_argument(
                "retry_preparation",
                format!("recipe-owned Cook retries require complete agents execution preparation before reservation; run `{command}`"),
                Some(source.run_id.clone()),
                Some(vec![command]),
            ));
        }
    }
    if source.acceptance.as_ref().is_some_and(|acceptance| {
        acceptance.repair_attempts > 1
            || (acceptance.repair_attempts > 0
                && acceptance.verdict != AgentTaskAcceptanceVerdict::Rejected)
    }) {
        return Err(Error::validation_invalid_argument(
            "acceptance",
            "acceptance rejection repair budget is exhausted for this lineage",
            Some(source.run_id.clone()),
            None,
        ));
    }
    let root_run_id = retry_root_run_id_in_store(lifecycle_store, &source)?;
    let _reservation = enforce_lineage_reservation
        .then(|| RetryLineageLock::lock_in_store(lifecycle_store, &root_run_id))
        .transpose()?;
    let mut requested_run_id = requested_run_id;
    if enforce_lineage_reservation {
        let records = lifecycle_store.read_records()?;
        let mut successors = records
            .into_iter()
            .filter(|record| record.run_id != root_run_id)
            .filter(|record| {
                retry_root_run_id_in_store(lifecycle_store, record)
                    .ok()
                    .as_deref()
                    == Some(&root_run_id)
            })
            .collect::<Vec<_>>();
        successors.sort_by(|left, right| left.run_id.cmp(&right.run_id));
        if let Some(active) = successors
            .iter()
            .find(|record| !record.state().is_terminal())
        {
            if !force {
                // A caller can lose the response after the first durable write.
                // Replaying its exact requested successor is an idempotent read,
                // not an attempt to allocate beside the active reservation.
                if requested_run_id == Some(active.run_id.as_str()) {
                    return Ok(active.clone());
                }
                return Err(active_retry_successor_error(active));
            }
            if requested_run_id == Some(active.run_id.as_str()) {
                requested_run_id = None;
            }
        }
        let chain = retry_chain_in_store(lifecycle_store, &source)?;
        if successors
            .iter()
            .any(|record| !chain.contains(&record.run_id) && successor_requires_force(record))
            && !force
        {
            return Err(terminal_retry_successor_error(&source.run_id, &root_run_id));
        }
    }
    let (reservation_metadata, retry_preparation) = reservation
        .map(|reservation| (reservation.metadata, reservation.preparation))
        .unzip();
    let frozen_preparation = retry_preparation.as_ref();
    let mut plan = match frozen_preparation {
        Some(preparation) => preparation.plan.clone(),
        None => load_controller_plan_in_store(lifecycle_store, &source.run_id)?,
    };
    // Both restorations below are filesystem work on the plan value rather than
    // lifecycle-store work: they re-point task workspace roots at durable
    // checkouts, and both are no-ops for a plan carrying no Cook candidate
    // evidence. The initial one reads only the workspace it is restoring. The
    // follow-up one materializes a whole checkout under an artifact root, which
    // is why it takes this store's own — see its doc comment for the one reach
    // that remains ambient there.
    if frozen_preparation.is_none() {
        restore_retry_plan_workspace_in_store(lifecycle_store, &mut plan)?;
    }
    if frozen_preparation.is_none()
        && source
            .acceptance
            .as_ref()
            .is_some_and(|acceptance| acceptance.verdict == AgentTaskAcceptanceVerdict::Rejected)
    {
        if let Some(feedback) = source.metadata["acceptance_repair"]["feedback"].as_str() {
            for task in &mut plan.tasks {
                task.instructions.push_str(&format!(
                    "\n\nAddress this reviewer remediation feedback, then preserve the Cook's normal verification and review-form contract:\n{feedback}"
                ));
                task.inputs["cook_loop"]["reviewer_remediation"] = json!({
                    "source_run_id": source.run_id,
                    "feedback": feedback,
                    "max_attempts": 1,
                });
            }
        }
    }
    if let Some(preflight) = preflight {
        // The first check may have raced with workspace mutation. Revalidate
        // while this lineage is locked, immediately before the successor write.
        preflight(&plan)?;
    }
    let mut metadata = serde_json::Map::new();
    if let Some(route) =
        homeboy_core::notification_route::NotificationRoute::from_metadata(&source.metadata)
    {
        // Retries are new durable runs, but retain the initiating route. Resume
        // operates on the same record and therefore needs no copy.
        metadata.insert(
            homeboy_core::notification_route::NOTIFICATION_ROUTE_METADATA_KEY.to_string(),
            serde_json::to_value(route).expect("notification route is serializable"),
        );
    }
    let mut retry_origin = ["remote_command", "pre_execution_failure"]
        .into_iter()
        .filter_map(|key| {
            source
                .metadata
                .get(key)
                .map(|value| (key.to_string(), value.clone()))
        })
        .chain(source.runner_job_terminal().map(|terminal| {
            (
                super::runner_job_terminal::RUNNER_JOB_TERMINAL_KEY.to_string(),
                serde_json::to_value(terminal).expect("runner job terminal serializes"),
            )
        }))
        .collect::<serde_json::Map<_, _>>();
    for (key, value) in [
        ("runner_id", source.runner_id()),
        ("runner_job_id", source.runner_job_id()),
        ("remote_workspace", source.remote_workspace()),
    ] {
        if let Some(value) = value {
            retry_origin.insert(key.to_owned(), json!(value));
        }
    }
    if let Some(execution) = source.runner_execution() {
        retry_origin.insert("runner_execution_record".to_owned(), json!(execution));
    }
    // The source attempt (identified by retry_of) owns the runner observation.
    if let Some(details) = retry_origin
        .get_mut("pre_execution_failure")
        .and_then(|failure| failure.get_mut("details"))
        .and_then(Value::as_object_mut)
    {
        details.remove("runner_status");
    }
    if !retry_origin.is_empty() {
        metadata.insert("retry_origin".to_string(), Value::Object(retry_origin));
    }
    metadata.insert("retry_of".to_string(), json!(source.run_id));
    if enforce_lineage_reservation {
        metadata.insert("retried_from".to_string(), json!(source.run_id));
        metadata.insert("retry_root".to_string(), json!(root_run_id));
    }
    metadata.insert("retry_requested_at".to_string(), json!(now_timestamp()));
    if let Some(reservation_metadata) = reservation_metadata {
        metadata.extend(reservation_metadata);
    }
    // A Cook retry inherits its mission's routed decision (#19181).
    let mission_placement = source.metadata["cook_id"]
        .as_str()
        .and_then(|cook_id| {
            crate::agent_task_service::CookRecipeStore::for_lifecycle_store(lifecycle_store)
                .load_recipe(cook_id)
                .ok()
        })
        .as_ref()
        .and_then(crate::agent_task_service::cook_pre_execution::recipe_attempt_dispatch_placement);
    let mut record = submit_plan_with_runtime_admission_in_store_optional(
        lifecycle_store,
        &plan,
        requested_run_id,
        execution_runner_id(),
        Some(metadata),
        mission_placement.as_ref(),
        admission_status,
        Some(admit_runtime),
        None,
        retry_preparation,
    )?;
    if let Some(mut acceptance) = source.acceptance.clone() {
        // A repair is a new candidate, but it retains the rejected verdict and
        // evidence as lineage instead of erasing the reviewer decision.
        acceptance.archive();
        acceptance.verdict = AgentTaskAcceptanceVerdict::Pending;
        acceptance.candidate = empty_acceptance_candidate();
        acceptance.base_sha.clear();
        acceptance.actor = None;
        acceptance.recorded_at = None;
        acceptance.provider_ref = None;
        acceptance.verifier = None;
        acceptance.evidence_refs.clear();
        acceptance.repair_attempts = source
            .acceptance
            .as_ref()
            .map(|acceptance| acceptance.repair_attempts)
            .unwrap_or_default();
        if let Some(updated) = lifecycle_store.mutate_record(&record.run_id, |child| {
            child.acceptance = Some(acceptance.clone());
            child.ensure_metadata_object().insert(
                "acceptance_repair_lineage".to_string(),
                json!({ "source_run_id": source.run_id, "count": acceptance.repair_attempts, "max": 1 }),
            );
            true
        })? {
            record = updated;
        }
    }
    if enforce_lineage_reservation {
        persist_retry_lineage_in_store(
            lifecycle_store,
            &source.run_id,
            &root_run_id,
            &record.run_id,
        )?;
    }
    Ok(record)
}

/// Restore durable Cook workspace inputs before freezing a retry request. Both
/// the generic retry writer and Cook plan preparation use the same operation.
pub(crate) fn restore_retry_plan_workspace_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    plan: &mut AgentTaskPlan,
) -> Result<()> {
    super::cook_workspace_restore::restore_initial_cook_candidate_workspace(plan)?;
    super::cook_workspace_restore::restore_follow_up_cook_candidate_workspace_in_root(
        plan,
        &lifecycle_store.artifact_root(),
    )
}

const RETRY_LINEAGE_LIMIT: usize = 16;

struct RetryLineageLock {
    _file: File,
}

impl RetryLineageLock {
    /// Reserve a lineage beside the injected store's own run directory.
    ///
    /// This lock is the whole reservation: it is what makes "does an active
    /// successor already exist?" a decision one process at a time. Taken at
    /// `paths::homeboy_data()` while the scan and the successor write went to an
    /// injected root, two concurrent retries in two roots would serialize
    /// against each other for no reason, and — the direction that actually
    /// loses — two retries in the *same* injected root reached from processes
    /// with different ambient homes would not serialize at all, so both would
    /// scan, both would see no active successor, and both would allocate one.
    fn lock_in_store(lifecycle_store: &AgentTaskLifecycleStore, root_run_id: &str) -> Result<Self> {
        let path = lifecycle_store
            .data_root()
            .join("agent-task-runs")
            .join("retry-lineages")
            .join(format!("{}.lock", sanitize_run_id(root_run_id)));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| Error::internal_io(error.to_string(), None))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(path.display().to_string()))
            })?;
        #[cfg(unix)]
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) } != 0 {
            return Err(Error::internal_io(
                std::io::Error::last_os_error().to_string(),
                Some(format!("lock retry lineage {root_run_id}")),
            ));
        }
        Ok(Self { _file: file })
    }
}

/// Walk the `retry_of` chain to the lineage root inside an explicitly rooted
/// store. The walk decides which lineage lock is taken and which successors
/// count as this run's own, so a parent read from another home would reserve and
/// scan a lineage that does not exist here.
pub(crate) fn retry_root_run_id_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Result<String> {
    let mut current = record.clone();
    for _ in 0..RETRY_LINEAGE_LIMIT {
        let Some(parent) = current.metadata.get("retry_of").and_then(Value::as_str) else {
            return Ok(current.run_id);
        };
        current = lifecycle_store.read_record(&sanitize_run_id(parent))?;
    }
    Err(Error::validation_invalid_argument(
        "retry_of",
        "retry lineage exceeds the supported depth",
        Some(record.run_id.clone()),
        None,
    ))
}

/// The run being retried and the retries it descends from. Retrying it
/// continues that chain, so they never compete with the new retry; only a
/// successor on another branch does.
fn retry_chain_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Result<std::collections::HashSet<String>> {
    let mut chain = std::collections::HashSet::new();
    let mut current = record.clone();
    for _ in 0..RETRY_LINEAGE_LIMIT {
        chain.insert(current.run_id.clone());
        let Some(parent) = current.metadata.get("retry_of").and_then(Value::as_str) else {
            return Ok(chain);
        };
        current = lifecycle_store.read_record(&sanitize_run_id(parent))?;
    }
    Err(Error::validation_invalid_argument(
        "retry_of",
        "retry lineage exceeds the supported depth",
        Some(record.run_id.clone()),
        None,
    ))
}

/// Whether an existing successor makes another retry of its lineage need
/// `--force`. A failed Cook successor that never reached provider work is
/// evidence rather than a competing attempt, so it does not (#17650).
fn successor_requires_force(record: &AgentTaskRunRecord) -> bool {
    if !record.state().is_terminal()
        || record.state() == RunExecutionState::Succeeded
        || record.metadata["cook_id"].as_str().is_none()
    {
        return true;
    }
    record.provider_executions_consumed() != 0
}

/// `recover` reaches this refusal too, and it takes no `--force`, so the
/// message names the one command that creates another retry.
fn terminal_retry_successor_error(source_run_id: &str, root_run_id: &str) -> Error {
    let command = format!("homeboy agent-task retry {source_run_id} --force");
    Error::validation_invalid_argument(
        "force",
        format!(
            "retry lineage rooted at '{root_run_id}' already has terminal successor(s); create another retry with `{command}`"
        ),
        Some(root_run_id.to_string()),
        Some(vec![command]),
    )
}

fn active_retry_successor_error(record: &AgentTaskRunRecord) -> Error {
    Error::validation_invalid_argument(
        "run_id",
        format!(
            "active retry successor '{}' is {:?}; inspect it with `homeboy agent-task status {}`",
            record.run_id,
            record.state(),
            record.run_id
        ),
        Some(record.run_id.clone()),
        Some(vec![format!("homeboy agent-task status {}", record.run_id)]),
    )
}

/// Stamp the successor onto the source and root records inside an explicitly
/// rooted store. This is the durable evidence the next lineage scan reads, so
/// writing it ambiently would leave the injected root's own lineage empty and
/// let the following retry allocate beside a successor it cannot see.
fn persist_retry_lineage_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    source_run_id: &str,
    root_run_id: &str,
    child_run_id: &str,
) -> Result<()> {
    let mut targets = vec![sanitize_run_id(source_run_id)];
    let root_run_id = sanitize_run_id(root_run_id);
    if !targets.contains(&root_run_id) {
        targets.push(root_run_id.clone());
    }
    for run_id in targets {
        lifecycle_store.mutate_record(&run_id, |record| {
            let metadata = record.ensure_metadata_object();
            let lineage = metadata
                .entry("retries".to_string())
                .or_insert_with(|| json!([]));
            if !lineage.is_array() {
                *lineage = json!([]);
            }
            let retries = lineage.as_array_mut().expect("retry lineage is an array");
            if !retries.iter().any(|entry| entry == child_run_id) {
                retries.push(json!(child_run_id));
                if retries.len() > RETRY_LINEAGE_LIMIT {
                    retries.drain(..retries.len() - RETRY_LINEAGE_LIMIT);
                }
            }
            metadata.insert("retry_root".to_string(), json!(root_run_id));
            record.updated_at = Some(now_timestamp());
            true
        })?;
    }
    Ok(())
}

/// Find the one lifecycle-first Cook retry reservation that can be bound to an
/// unbound recipe attempt, inside an explicitly rooted store.
///
/// The `retry_of` lookup is backed by the observation metadata index; the plan
/// and attempt-shaped run id prevent adoption of an unrelated retry from the
/// same source.
///
/// The caller treats `None` as authority to create a reservation, so this read
/// has to come from the store the reservation was made in. Answered ambiently it
/// fails in both directions: a successor reserved here reads back as absent and
/// a second one is minted over it, or an unrelated home's successor is adopted
/// and this Cook attempt is bound to a run that does not exist in its own root.
pub(crate) fn find_unbound_cook_retry_successor_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    source_run_id: &str,
    cook_id: &str,
    attempt: u32,
    plan: &AgentTaskPlan,
) -> Result<Option<AgentTaskRunRecord>> {
    let prefix = format!("{}-attempt-{attempt}-", sanitize_run_id(cook_id));
    let mut matches = lifecycle_store
        .read_retry_successors(&sanitize_run_id(source_run_id))?
        .into_iter()
        .filter(|record| record.run_id.starts_with(&prefix))
        .filter(|record| record.plan_id == plan.plan_id)
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.run_id.cmp(&right.run_id));
    match matches.as_slice() {
        [] => Ok(None),
        [record] => Ok(Some(record.clone())),
        _ => Err(Error::validation_invalid_argument(
            "cook_recipe.attempts",
            "multiple lifecycle retry reservations match this Cook attempt",
            Some(source_run_id.to_string()),
            None,
        )),
    }
}

/// Rebuild a gate-failed Cook candidate from its controller-owned promotion
/// before retrying. A persisted follow-up plan names a temporary checkout, not
/// authority to reuse whatever happens to exist at that path.
pub fn artifacts(run_id: &str) -> Result<AgentTaskRunArtifacts> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    artifacts_in_store(&lifecycle_store, run_id)
}

/// [`artifacts`] against explicitly injected durable lifecycle roots.
pub fn artifacts_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskRunArtifacts> {
    let run_id = resolve_run_id_in_store(lifecycle_store, run_id)?;
    let snapshot = durable_local_read_record_in_store(lifecycle_store, &run_id)?;
    let record = snapshot.record;
    let run_id = record.run_id.clone();
    let aggregate = snapshot.aggregate;
    let latest_executor_evidence = record.latest_executor_evidence.as_ref();
    let mut evidence_refs = aggregate_evidence_refs(aggregate.as_ref(), latest_executor_evidence);
    if aggregate.is_none()
        && (record.metadata.get("kind").and_then(Value::as_str)
            == Some("lab_offload_pre_dispatch_failure")
            || record
                .tasks
                .iter()
                .any(|task| task.task_id == "agent-task-predispatch"))
    {
        evidence_refs.insert(
            0,
            AgentTaskEvidenceRef {
                kind: "lab-offload-pre-dispatch-failure".to_string(),
                uri: format!("homeboy://agent-task/run/{run_id}/logs"),
                label: Some("Lab offload pre-dispatch failure".to_string()),
            },
        );
        dedup_evidence_refs(&mut evidence_refs);
    }
    Ok(AgentTaskRunArtifacts {
        schema: schemas::RUN_ARTIFACTS.to_string(),
        run_id,
        artifacts: aggregate
            .as_ref()
            .map(crate::agent_task_artifacts::reviewer_facing_aggregate)
            .map(|aggregate| aggregate_artifacts(Some(&aggregate)))
            .unwrap_or_default(),
        evidence_refs,
    })
}

/// A bounded controller-local view used by read-only aggregate consumers.
///
/// It intentionally never calls [`status`], which can reconcile a live runner.
/// The observation-store record read uses its read-only 750ms SQLite busy bound;
/// aggregate absence is represented in `unavailable_sources` so callers can
/// still render the durable identity and phase they did obtain.
#[derive(Debug, Clone)]
pub struct AgentTaskDurableLocalRead {
    pub record: AgentTaskRunRecord,
    pub aggregate: Option<AgentTaskAggregate>,
    pub unavailable_sources: Vec<AgentTaskDurableReadUnavailable>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentTaskDurableReadUnavailable {
    pub source: &'static str,
    pub reason_code: &'static str,
    pub detail: String,
}

/// Read the durable controller record and its local aggregate within the
/// read-only store budget, without runner liveness reconciliation.
pub fn durable_local_read(run_id: &str) -> Result<AgentTaskDurableLocalRead> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let run_id = resolve_run_id_in_store(&lifecycle_store, run_id)?;
    durable_local_read_record_in_store(&lifecycle_store, &run_id)
}

/// Read one concrete durable record without resolving a Cook ID through its
/// latest attempt, from an explicitly injected durable lifecycle root. This is
/// the inspection counterpart to [`exact_record`].
pub fn exact_durable_local_read_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskDurableLocalRead> {
    durable_local_read_record_in_store(lifecycle_store, &sanitize_run_id(run_id))
}

fn durable_local_read_record_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskDurableLocalRead> {
    let (record, mirrored_aggregate) =
        lifecycle_store.read_record_with_aggregate_bounded(run_id)?;
    if let Some(mut aggregate) = mirrored_aggregate {
        render_pre_execution_failure_evidence(&record, &mut aggregate);
        return Ok(AgentTaskDurableLocalRead {
            record,
            aggregate: Some(aggregate),
            unavailable_sources: Vec::new(),
        });
    }
    Ok(AgentTaskDurableLocalRead {
        record,
        aggregate: None,
        unavailable_sources: vec![AgentTaskDurableReadUnavailable {
            source: "aggregate",
            reason_code: "durable_read.authoritative_aggregate_absent",
            detail: "The authoritative SQLite observation has no aggregate for this record."
                .to_string(),
        }],
    })
}

/// Read the aggregate after a transport reconciliation completed it without
/// scheduling the controller-side synthetic handoff task.
pub(crate) fn read_aggregate(run_id: &str) -> Result<AgentTaskAggregate> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    read_aggregate_in_store(&lifecycle_store, run_id)
}

/// [`read_aggregate`] against explicitly injected durable lifecycle roots.
pub fn read_aggregate_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskAggregate> {
    let run_id = resolve_run_id_in_store(lifecycle_store, run_id)?;
    lifecycle_store.read_aggregate(&run_id)
}

/// Read an immutable attempt directly; unlike `read_aggregate`, this never
/// treats a Cook ID as an alias for its latest attempt.
pub(crate) fn read_attempt_aggregate(run_id: &str) -> Result<AgentTaskAggregate> {
    store::read_aggregate(&sanitize_run_id(run_id))
}

/// Read the aggregate source against explicitly injected durable lifecycle roots.
///
/// This reads like an accessor and is not one. Candidate selection consults the
/// Cook index, and the `reconcile_status_in_store` below it is the full reconciliation —
/// two advisory locks and roughly twenty durable write sites. Selecting an
/// attempt from one home's Cook index, reconciling it into another, and then
/// serializing a third home's aggregate would answer with bytes no single
/// installation ever held, without failing while it did (#7505).
pub fn aggregate_source_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<String> {
    let selected_run_id = match cook_index_in_store(lifecycle_store, run_id)
        .and_then(|_| select_cook_candidate_in_store(lifecycle_store, run_id))
    {
        Ok(selection) if selection.incomplete => {
            return Err(Error::validation_invalid_argument(
                "cook_id",
                "candidate selection is incomplete after its bounded recovery window",
                Some(run_id.to_string()),
                None,
            ));
        }
        Ok(selection) if !selection.run_id.is_empty() => selection.run_id,
        _ => run_id.to_string(),
    };
    let record = reconcile_status_in_store(
        lifecycle_store,
        &selected_run_id,
        AgentTaskStatusOptions::default(),
        false,
    )?
    .record;
    // `record.run_id` is already resolved, so this is the store's own exact
    // read rather than the alias-resolving wrapper.
    lifecycle_store.aggregate_source(&record.run_id)
}

pub fn record_cook_attempt_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    attempt: u32,
    run_id: &str,
) -> Result<AgentTaskCookIndex> {
    let registration = lifecycle_store.with_store_lock(|| {
        let previous_latest = lifecycle_store
            .read_cook_index(cook_id)
            .ok()
            .map(|index| index.latest_run_id);
        let registration =
            record_cook_attempt_locked_in_store(lifecycle_store, cook_id, attempt, run_id)?;
        // The index is the handoff's ownership proof. Redirect its placeholder
        // while the index writer lock is held so an exit observer cannot fail
        // the parent between index publication and this transition.
        complete_detached_cook_handoff_parent_in_store(lifecycle_store, cook_id, run_id)?;
        inherit_cook_notification_route_locked_in_store(lifecycle_store, cook_id, run_id)?;
        let cook_id = sanitize_run_id(cook_id);
        let latest = &registration.index.latest_run_id;
        if latest != &cook_id
            && previous_latest.as_ref() != Some(latest)
            && lifecycle_store.record_exists(&cook_id)?
        {
            lifecycle_store.mutate_record(&cook_id, |root| {
                if !root.state().is_terminal() || root.state() == RunExecutionState::Cancelled {
                    return false;
                }
                root.updated_at = Some(now_timestamp());
                set_run_state(root, RunExecutionState::Queued);
                root.lifecycle.execution.finished_at = None;
                true
            })?;
        }
        Ok(registration)
    })?;
    let index = registration.project_terminal_after_unlock_in_store(lifecycle_store)?;
    Ok(index)
}

/// An attempt carries its Cook's notification route (#16179).
///
/// A Cook persists `--notification-route` on its own record, but its attempts
/// are created wherever the Cook executes, and that process does not always
/// hold the route. Terminal announcements resolve the route from the attempt,
/// so an attempt without one fell back to the default transport. Retries
/// already copy the route onto the new run; this is the same rule for every
/// attempt the Cook registers. An attempt's own route is left as is.
fn inherit_cook_notification_route_locked_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    run_id: &str,
) -> Result<()> {
    use homeboy_core::notification_route::{
        NotificationRoute, NOTIFICATION_RESOLUTION_METADATA_KEY,
    };
    let cook_id = sanitize_run_id(cook_id);
    let run_id = sanitize_run_id(run_id);
    if cook_id == run_id {
        return Ok(());
    }
    let Ok(cook) = lifecycle_store.read_record(&cook_id) else {
        return Ok(());
    };
    let Some(route) = NotificationRoute::from_metadata(&cook.metadata) else {
        return Ok(());
    };
    let resolution = cook
        .metadata
        .get(NOTIFICATION_RESOLUTION_METADATA_KEY)
        .cloned();
    lifecycle_store.mutate_record(&run_id, |attempt| {
        if NotificationRoute::from_metadata(&attempt.metadata).is_some() {
            return false;
        }
        route.insert_into_metadata(&mut attempt.metadata);
        if let Some(resolution) = resolution {
            attempt.metadata[NOTIFICATION_RESOLUTION_METADATA_KEY] = resolution;
        }
        true
    })?;
    Ok(())
}

pub(crate) fn record_cook_attempt_locked_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    attempt: u32,
    run_id: &str,
) -> Result<CookAttemptRegistration> {
    let cook_id = sanitize_run_id(cook_id);
    let run_id = sanitize_run_id(run_id);
    if let Ok(parent) = lifecycle_store.read_record(&cook_id) {
        let handoff = parent.detached_handoff();
        let reserved_child = handoff
            .and_then(|handoff| handoff.materializing_attempt_run_id.as_deref())
            == Some(run_id.as_str());
        let admission = parent.detached_admission();
        // An existing index proves this is later-attempt materialization; a
        // terminal first-handoff placeholder no longer owns that boundary.
        if !lifecycle_store.cook_index_exists(&cook_id)
            && handoff.is_some()
            && (((parent.state().is_terminal()
                && admission != Some(&DetachedAdmission::Materialized))
                || parent.state() == RunExecutionState::Cancelled)
                && !reserved_child
                || matches!(admission, Some(DetachedAdmission::Failed { .. })))
        {
            return Err(Error::validation_invalid_argument(
                "cook_id",
                "detached Cook handoff was cancelled or terminal before its attempt could materialize",
                Some(cook_id),
                None,
            ));
        }
    }
    // Validate both durable ownership projections before changing either one.
    lifecycle_store.validate_cook_index_attempt(&cook_id, attempt, &run_id)?;
    let mut record = lifecycle_store.read_record(&run_id)?;
    let recorded_cook_id = record.metadata.get("cook_id").and_then(Value::as_str);
    let recorded_attempt = record.metadata.get("cook_attempt").and_then(Value::as_u64);
    if recorded_cook_id.is_some_and(|value| value != cook_id)
        || recorded_attempt.is_some_and(|value| value != u64::from(attempt))
    {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "durable lifecycle run is already owned by a different Cook attempt",
            Some(run_id),
            None,
        ));
    }
    let recorded_at = now_timestamp();
    if lifecycle_store
        .read_cook_index(&cook_id)
        .ok()
        .is_some_and(|index| index.cancellation_fence.is_some())
    {
        return Err(Error::validation_invalid_argument(
            "cook_id",
            "Cook mission was cancelled before this attempt could materialize",
            Some(cook_id),
            None,
        ));
    }
    if attempt == 1 && !lifecycle_store.cook_index_exists(&cook_id) {
        crate::agent_task_service::carry_admission_input(lifecycle_store, &cook_id, &run_id)?;
    }
    // The attempt carries what its Cook declared, read from the recipe this
    // lifecycle store owns (#20062).
    let declaration =
        crate::agent_task_service::cook_declaration_in_store(lifecycle_store, &cook_id)
            .or_else(|| record.cook_declaration());
    let annotate = |record: &mut AgentTaskRunRecord| {
        let metadata = record.ensure_metadata_object();
        metadata.insert("cook_id".to_string(), json!(&cook_id));
        metadata.insert("cook_attempt".to_string(), json!(attempt));
        record.set_cook_declaration(declaration);
        true
    };
    let inherited_job = if record.execution_supervisor().is_none() {
        lifecycle_store
            .read_record(&cook_id)
            .ok()
            .and_then(|parent| parent.detached_handoff()?.supervisor_job_id.clone())
    } else {
        None
    };
    if let Some(job_id) = inherited_job {
        annotate(&mut record);
        lifecycle_store.advance_record(
            &mut record,
            AgentTaskAdvance::InheritExecutionSupervisor,
            |record, write| {
                record.execution_custody_mut(write).supervisor =
                    Some(ExecutionSupervisor::Inherited { job_id });
                Ok(())
            },
        )?;
    } else {
        lifecycle_store.mutate_record(&run_id, annotate)?;
    }
    // Completion can precede Cook registration during handoff recovery. Re-read
    // its persisted aggregate after the Cook identity is durable, then commit the
    // attempt and substantive pointer in the same index write.
    let candidate = lifecycle_store
        .read_aggregate(&run_id)
        .ok()
        .and_then(|aggregate| {
            substantive_candidate_from_aggregate(&run_id, attempt, &aggregate, None)
        });
    let index = lifecycle_store.write_cook_index_attempt_locked(
        &cook_id,
        attempt,
        &run_id,
        recorded_at,
        candidate,
    )?;
    Ok(CookAttemptRegistration { index, run_id })
}

pub(crate) struct CookAttemptRegistration {
    index: AgentTaskCookIndex,
    run_id: String,
}

impl CookAttemptRegistration {
    pub(crate) fn project_terminal_after_unlock_in_store(
        self,
        lifecycle_store: &AgentTaskLifecycleStore,
    ) -> Result<AgentTaskCookIndex> {
        lifecycle_store.project_terminal_record_after_unlock(&self.run_id)?;
        Ok(self.index)
    }
}

pub fn cook_index(cook_id: &str) -> Result<AgentTaskCookIndex> {
    store::read_cook_index(&sanitize_run_id(cook_id))
}

/// [`cook_index`] against explicitly injected durable lifecycle roots.
pub fn cook_index_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<AgentTaskCookIndex> {
    lifecycle_store.read_cook_index(&sanitize_run_id(cook_id))
}

/// Check for a Cook index against explicitly injected durable lifecycle roots.
pub fn cook_index_exists_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<bool> {
    Ok(lifecycle_store.cook_index_exists(&sanitize_run_id(cook_id)))
}

/// The durable child identity reserved by a detached Cook handoff before its
/// Cook index is published. The parent remains the cancellation and reattach
/// identity; this is read-side authority only while the handoff is pending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedCookMaterializingAttempt {
    pub cook_id: String,
    pub run_id: String,
}

/// [`resolve_detached_cook_materializing_attempt`] against explicitly injected
/// durable lifecycle roots.
pub fn resolve_detached_cook_materializing_attempt_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<Option<DetachedCookMaterializingAttempt>> {
    let cook_id = sanitize_run_id(cook_id);
    if lifecycle_store.cook_index_exists(&cook_id) {
        return Ok(None);
    }
    let Ok(parent) = lifecycle_store.read_record(&cook_id) else {
        return Ok(None);
    };
    if !has_pending_detached_cook_handoff(&parent) {
        return Ok(None);
    }
    let Some(run_id) = parent
        .detached_handoff()
        .and_then(|handoff| handoff.materializing_attempt_run_id.as_deref())
    else {
        return Ok(None);
    };
    let run_id = sanitize_run_id(run_id);
    if lifecycle_store.read_record(&run_id).is_err() {
        return Ok(None);
    }
    Ok(Some(DetachedCookMaterializingAttempt { cook_id, run_id }))
}

#[cfg(test)]
pub(crate) fn replace_cook_index_for_test(index: &AgentTaskCookIndex) -> Result<()> {
    store::write_cook_index_for_test(index)
}

/// The bounded controller-owned answer to which Cook attempt still owns a
/// candidate. The mutable latest-attempt alias is chronological history, not
/// candidate authority: a later metadata-only attempt must not erase a patch.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookCandidateSelection {
    pub schema: String,
    pub cook_id: String,
    pub run_id: String,
    pub attempt: u32,
    pub latest_attempt_run_id: String,
    pub reason: String,
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_candidate_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_newer_attempts: Vec<AgentTaskCookCandidateSkippedAttempt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_newer_run_ids: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AgentTaskCookCandidateSkippedAttempt {
    pub run_id: String,
    pub reason: String,
}

/// Select the durable candidate, or the latest attempt when none is recorded.
pub fn select_cook_candidate(cook_id: &str) -> Result<AgentTaskCookCandidateSelection> {
    let index = cook_index(cook_id)?;
    select_cook_candidate_from_index(cook_id, index, None)
}

pub fn select_cook_candidate_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Result<AgentTaskCookCandidateSelection> {
    let index = lifecycle_store.read_cook_index(&sanitize_run_id(cook_id))?;
    select_cook_candidate_from_index(cook_id, index, Some(lifecycle_store))
}

fn select_cook_candidate_from_index(
    cook_id: &str,
    index: AgentTaskCookIndex,
    lifecycle_store: Option<&AgentTaskLifecycleStore>,
) -> Result<AgentTaskCookCandidateSelection> {
    if let Some(candidate) = index.latest_substantive_candidate.as_ref() {
        if substantive_candidate_in_store(&candidate.run_id, lifecycle_store).as_ref()
            == Some(&(
                candidate.task_id.clone(),
                candidate.candidate.candidate_sha.clone(),
            ))
        {
            return Ok(AgentTaskCookCandidateSelection {
                schema: "homeboy/agent-task-cook-candidate-selection/v1".to_string(),
                cook_id: index.cook_id,
                run_id: candidate.run_id.clone(),
                attempt: candidate.attempt,
                latest_attempt_run_id: index.latest_run_id,
                reason: "latest_substantive_candidate_pointer".to_string(),
                incomplete: false,
                selected_task_id: Some(candidate.task_id.clone()),
                selected_candidate_sha: Some(candidate.candidate.candidate_sha.clone()),
                skipped_newer_attempts: Vec::new(),
                skipped_newer_run_ids: Vec::new(),
            });
        }
    }
    let latest_attempt_run_id = index.latest_run_id.clone();
    let latest = index.attempts.last().ok_or_else(|| {
        Error::validation_invalid_argument(
            "cook_id",
            "durable Cook index has no attempts",
            Some(cook_id.to_string()),
            None,
        )
    })?;
    Ok(AgentTaskCookCandidateSelection {
        schema: "homeboy/agent-task-cook-candidate-selection/v1".to_string(),
        cook_id: index.cook_id,
        run_id: latest.run_id.clone(),
        attempt: latest.attempt,
        latest_attempt_run_id,
        reason: "no_substantive_candidate_evidence".to_string(),
        incomplete: false,
        selected_task_id: None,
        selected_candidate_sha: None,
        skipped_newer_attempts: Vec::new(),
        skipped_newer_run_ids: Vec::new(),
    })
}

pub(crate) fn update_cook_candidate_after_completion_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    aggregate: &AgentTaskAggregate,
    promotion: Option<Value>,
) -> Result<()> {
    let Some(cook_id) = record.metadata.get("cook_id").and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(attempt) = record.metadata.get("cook_attempt").and_then(Value::as_u64) else {
        return Ok(());
    };
    let Some(candidate) =
        substantive_candidate_from_aggregate(&record.run_id, attempt as u32, aggregate, promotion)
    else {
        return Ok(());
    };
    lifecycle_store.update_cook_index(cook_id, |index| {
        index.cancellation_fence.is_none() && replace_latest_substantive_candidate(index, candidate)
    })?;
    Ok(())
}

fn replace_latest_substantive_candidate(
    index: &mut AgentTaskCookIndex,
    candidate: AgentTaskCookLatestSubstantiveCandidate,
) -> bool {
    let replace = index
        .latest_substantive_candidate
        .as_ref()
        .is_none_or(|current| {
            candidate.attempt > current.attempt
                || (candidate.attempt == current.attempt && candidate.run_id >= current.run_id)
        });
    if replace {
        index.latest_substantive_candidate = Some(candidate);
    }
    replace
}

fn substantive_candidate_from_aggregate(
    run_id: &str,
    attempt: u32,
    aggregate: &AgentTaskAggregate,
    promotion: Option<Value>,
) -> Option<AgentTaskCookLatestSubstantiveCandidate> {
    let (task_id, _) = substantive_candidate_in_aggregate(aggregate)?;
    let outcome = aggregate
        .outcomes
        .iter()
        .find(|outcome| outcome.task_id == task_id)?;
    let candidate = outcome.candidate.clone()?;
    let promotion_provenance = promotion
        .as_ref()
        .and_then(|value| value.get("provenance").cloned());
    let destination_provenance = promotion.as_ref().map(|value| {
        json!({
            "to_worktree": value.get("to_worktree"),
            "target": value.get("target"),
        })
    });
    Some(AgentTaskCookLatestSubstantiveCandidate {
        schema: "homeboy/agent-task-cook-latest-substantive-candidate/v1".to_string(),
        run_id: run_id.to_string(),
        attempt,
        task_id,
        candidate,
        integrity: json!({"immutable_commit": true}),
        promotion_provenance,
        destination_provenance,
        recorded_at: now_timestamp(),
    })
}

fn substantive_candidate_in_store(
    run_id: &str,
    lifecycle_store: Option<&AgentTaskLifecycleStore>,
) -> Option<(String, String)> {
    // Candidate recovery is a bounded scan. Avoid the aggregate reader's
    // reconciliation path or record-projection backfill when this controller
    // record never projected one.
    let record = match lifecycle_store {
        Some(store) => store.read_record_bounded(run_id).ok()?,
        None => store::read_record_bounded(&sanitize_run_id(run_id)).ok()?,
    };
    if record.superseded_by_run_id().is_some() {
        return None;
    }
    record.totals.as_ref()?;
    // Candidate substantiveness is projection-time eligibility input
    // (#14914): an initializing aggregate read here re-enters projection and
    // recurses until the stack overflows. `read_aggregate` opens the
    // observation store read-only, matching the bounded record read above.
    let aggregate = match lifecycle_store {
        Some(store) => store.read_aggregate(run_id),
        None => store::read_aggregate(run_id),
    };
    let Ok(aggregate) = aggregate else {
        return None;
    };
    substantive_candidate_in_aggregate(&aggregate)
}

fn substantive_candidate_in_aggregate(aggregate: &AgentTaskAggregate) -> Option<(String, String)> {
    let outcome = aggregate.selected_outcome().or_else(|| {
        (aggregate.outcomes.len() == 1)
            .then(|| aggregate.outcomes.first())
            .flatten()
    });
    let outcome = outcome?;
    let candidate = outcome.candidate.as_ref()?;
    Some((outcome.task_id.clone(), candidate.candidate_sha.clone()))
}

/// Read one durable attempt without resolving a cook ID through its latest
/// index entry. Recovery must inspect historical source attempts directly.
pub fn exact_record(run_id: &str) -> Result<AgentTaskRunRecord> {
    store::read_record(&sanitize_run_id(run_id))
}

/// [`exact_record`] against explicitly injected durable lifecycle roots.
pub fn exact_record_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskRunRecord> {
    lifecycle_store.read_record(&sanitize_run_id(run_id))
}

/// Read one exact durable run identity without initializing, migrating, or
/// backfilling resource projections.
///
/// Projection-time callers — resource-projection and eligibility building —
/// must use this rather than [`exact_record_in_store`]: an initializing read
/// backfills the projection being built and recurses until the stack
/// overflows (#14914).
pub fn exact_record_bounded_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskRunRecord> {
    lifecycle_store.read_record_bounded(&sanitize_run_id(run_id))
}

/// [`reconcile_scope_run_ids`] against explicitly injected durable lifecycle
/// roots.
pub fn reconcile_scope_run_ids_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Vec<String>> {
    let requested = sanitize_run_id(run_id);
    let mut run_ids = vec![requested.clone()];

    if let Ok(parent) = lifecycle_store.read_record(&requested) {
        if let Some(attempt_run_id) = parent
            .detached_handoff()
            .and_then(|handoff| handoff.attempt_run_id.as_deref())
        {
            let attempt_run_id = sanitize_run_id(attempt_run_id);
            // A recipe or handoff pointer is not a lifecycle record. Reconcile
            // the root itself when there is no child to include in the scope.
            if !lifecycle_store.record_exists(&attempt_run_id)? {
                return Ok(run_ids);
            }
            let attempt = lifecycle_store.read_record(&attempt_run_id)?;
            let attempt_cook_id = attempt.metadata.get("cook_id").and_then(Value::as_str);
            if attempt_cook_id != Some(requested.as_str()) {
                return Err(Error::validation_invalid_argument(
                    "detached_handoff.attempt_run_id",
                    "detached Cook handoff attempt does not belong to its parent Cook",
                    Some(attempt_run_id),
                    None,
                ));
            }
            let index = lifecycle_store.read_cook_index(&requested).map_err(|_| {
                Error::validation_invalid_argument(
                    "detached_handoff.attempt_run_id",
                    "detached Cook handoff attempt has no Cook index authority",
                    Some(attempt.run_id.clone()),
                    None,
                )
            })?;
            if !index
                .attempts
                .iter()
                .any(|entry| entry.run_id == attempt.run_id)
            {
                return Err(Error::validation_invalid_argument(
                    "detached_handoff.attempt_run_id",
                    "detached Cook handoff attempt is absent from its Cook index",
                    Some(attempt.run_id),
                    None,
                ));
            }
            // The handoff binds this repair to its accepted child. A later
            // index retry is a separate attempt and remains out of scope.
            run_ids.push(attempt.run_id);
        } else if let Ok(index) = lifecycle_store.read_cook_index(&requested) {
            run_ids.push(index.latest_run_id);
        }
    } else if let Ok(index) = lifecycle_store.read_cook_index(&requested) {
        run_ids[0] = index.latest_run_id;
    }

    run_ids.sort();
    run_ids.dedup();
    Ok(run_ids)
}

/// Resolve a caller-supplied identifier to the durable run it addresses.
///
/// A Cook id is an alias, not a record: attempts are stored under
/// `{cook_id}-attempt-{n}-{suffix}`, so `exact_record(cook_id)` always misses.
/// This maps the alias through the durable Cook index and returns the id
/// unchanged when it is not an alias.
///
/// This is a **pure read**: `store::read_cook_index` resolves the Cook alias
/// through the read-only `control_plane_resources` projection and writes
/// nothing. Read models that must not mutate persisted state may use it;
/// reconciliation may not.
pub(crate) fn resolve_run_id(run_id: &str) -> Result<String> {
    let run_id = sanitize_run_id(run_id);
    match store::read_cook_index(&run_id) {
        Ok(index) => Ok(index.latest_run_id),
        Err(_) => Ok(run_id),
    }
}

/// The store-rooted counterpart of [`resolve_run_id`], consulting the injected
/// store's own Cook index.
///
/// This is deliberately a sibling rather than a delegation target for the
/// ambient function. [`resolve_run_id`] swallows every index read failure and
/// therefore cannot fail; routing it through a store constructor would let an
/// unresolvable environment turn a total function into a fallible one.
pub(crate) fn resolve_run_id_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<String> {
    let run_id = sanitize_run_id(run_id);
    match lifecycle_store.read_cook_index(&run_id) {
        Ok(index) => Ok(index.latest_run_id),
        // A busy store is not "no Cook alias": falling through would spend a
        // second read-only busy budget on the record read that follows, so a
        // contended durable read took twice its bound (#14832).
        Err(error) if error.code == ErrorCode::ObservationStoreBusy => Err(error),
        Err(_) => Ok(run_id),
    }
}

/// How many durable ids an operator-typed prefix is matched against.
const RUN_ID_PREFIX_SCAN_LIMIT: i64 = 256;

/// Resolve an operator-typed run or Cook ID, accepting an unambiguous prefix
/// of one: operator messages abbreviate `agent-task-<uuid>` to its first
/// segment (#19676). An exact durable run or Cook ID is returned unchanged,
/// and so is an input no durable id starts with, so the caller's own
/// not-found answer stands. A prefix of several runs or Cooks is refused
/// with the candidates it matched.
pub fn resolve_run_id_prefix(requested: &str) -> Result<String> {
    resolve_run_id_prefix_in_store(&AgentTaskLifecycleStore::from_environment()?, requested)
}

/// [`resolve_run_id_prefix`] against explicitly injected durable lifecycle
/// roots. A pure read: it opens the observation store read-only.
pub fn resolve_run_id_prefix_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    requested: &str,
) -> Result<String> {
    let known = |id: &str| {
        lifecycle_store.cook_index_exists(id)
            || lifecycle_store.record_exists_readonly(id).unwrap_or(false)
    };
    if requested.trim().is_empty() || known(requested) {
        return Ok(requested.to_string());
    }
    let Ok(observation) = lifecycle_store.open_observation_readonly() else {
        return Ok(requested.to_string());
    };
    let mut candidates = std::collections::BTreeSet::new();
    for id in observation.run_ids_with_prefix(requested, RUN_ID_PREFIX_SCAN_LIMIT)? {
        // An attempt of a Cook resolves to the Cook the prefix names.
        let cook = homeboy_control_plane_contract::resolve(
            homeboy_control_plane_contract::IdentityKind::RunId,
            &id,
        )
        .ok()
        .and_then(|resolved| resolved.mission)
        .map(|mission| mission.as_str().to_string())
        .filter(|cook| cook.starts_with(requested) && known(cook));
        match cook {
            Some(cook) => {
                candidates.insert(cook);
            }
            None if known(&id) => {
                candidates.insert(id);
            }
            None => {}
        }
    }
    let mut candidates = candidates.into_iter();
    match (candidates.next(), candidates.next()) {
        (None, _) => Ok(requested.to_string()),
        (Some(only), None) => Ok(only),
        (Some(first), Some(second)) => {
            let mut matched = vec![first, second];
            matched.extend(candidates.take(3));
            Err(Error::validation_invalid_argument(
                "run_id",
                format!(
                    "run ID prefix `{requested}` is ambiguous; it matches {}",
                    matched.join(", ")
                ),
                Some(requested.to_string()),
                Some(vec![
                    "Pass more of the run or Cook ID so exactly one matches.".to_string(),
                ]),
            ))
        }
    }
}

/// Resolve a Cook ID to its latest owned attempt, or its replayable candidate
/// when no live work takes precedence.
///
/// For a settled Cook, an indexed substantive attempt can still supply exact
/// candidate or gate evidence when no aggregate exists. An unowned submit-only
/// attempt must not hide that candidate.
pub fn resolve_cook_reader_run_id_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<String> {
    Ok(resolve_cook_reader_target_in_store(lifecycle_store, run_id)?.run_id)
}

/// One candidate selection supplies both the concrete reader identity and its
/// context. Callers must not reselect a mutable Cook alias to describe that row.
#[derive(Debug, Clone)]
pub struct AgentTaskCookReaderTarget {
    pub run_id: String,
    pub selection: Option<AgentTaskCookCandidateSelection>,
}

pub fn resolve_cook_reader_target_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<AgentTaskCookReaderTarget> {
    let requested = sanitize_run_id(run_id);
    if !lifecycle_store.cook_index_exists(&requested) {
        return Ok(AgentTaskCookReaderTarget {
            run_id: resolve_detached_cook_materializing_attempt_in_store(
                lifecycle_store,
                &requested,
            )?
            .map(|materializing| materializing.run_id)
            .unwrap_or(requested),
            selection: None,
        });
    }
    let index = lifecycle_store.read_cook_index(&requested)?;
    // Candidate arbitration is a settled read, not a live-work selector.
    // An owned retry may not have an aggregate yet.
    if lifecycle_store
        .read_record_bounded(&index.latest_run_id)
        .is_ok_and(|record| CookRunState::is_live_attempt_in_store(lifecycle_store, &record))
    {
        return Ok(AgentTaskCookReaderTarget {
            run_id: index.latest_run_id,
            selection: None,
        });
    }
    let mut selection =
        select_cook_candidate_from_index(&requested, index.clone(), Some(lifecycle_store))?;
    if selection.incomplete || selection.run_id.is_empty() {
        return Err(Error::validation_invalid_argument(
            "cook_id",
            "candidate selection is incomplete after its bounded recovery window",
            Some(requested),
            None,
        ));
    }
    if selection.reason.starts_with("no_substantive_candidate") {
        if let Some((run_id, attempt)) = preserved_candidate_attempt(lifecycle_store, &index) {
            selection.run_id = run_id;
            selection.attempt = attempt;
            selection.reason = "preserved_candidate_or_gate_evidence".to_string();
            if let Some(position) = selection
                .skipped_newer_run_ids
                .iter()
                .position(|run_id| *run_id == selection.run_id)
            {
                selection.skipped_newer_run_ids.truncate(position);
                selection.skipped_newer_attempts.truncate(position);
            }
        }
    }
    Ok(AgentTaskCookReaderTarget {
        run_id: selection.run_id.clone(),
        selection: Some(selection),
    })
}

fn preserved_candidate_attempt(
    lifecycle_store: &AgentTaskLifecycleStore,
    index: &AgentTaskCookIndex,
) -> Option<(String, u32)> {
    if let Some(candidate) = index.latest_substantive_candidate.as_ref() {
        if attempt_preserves_candidate_or_gate(lifecycle_store, &candidate.run_id) {
            return Some((candidate.run_id.clone(), candidate.attempt));
        }
    }
    index.attempts.iter().rev().find_map(|attempt| {
        attempt_preserves_candidate_or_gate(lifecycle_store, &attempt.run_id)
            .then(|| (attempt.run_id.clone(), attempt.attempt))
    })
}

pub(crate) fn attempt_preserves_candidate_or_gate(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> bool {
    let Ok(record) = lifecycle_store.read_record_bounded(run_id) else {
        return false;
    };
    if record.candidate.is_some() {
        return true;
    }
    if let Some(evidence) = &record.latest_executor_evidence {
        let setup_failure = lifecycle_store
            .read_aggregate(run_id)
            .is_ok_and(|aggregate| {
                aggregate.outcomes.iter().any(|outcome| {
                    outcome.task_id == evidence.task_id
                        && (outcome.metadata["environment_setup_failure"] == true
                            || outcome.evidence_refs.iter().any(|reference| {
                                reference.uri == "homeboy://agent-task/committed-harvest-preflight"
                            }))
                })
            });
        if !setup_failure {
            return true;
        }
    }
    use crate::agent_task_promotion::AgentTaskPromotionStatus as Status;
    let Some(delivery) =
        crate::agent_task_service::CookDelivery::from_run_metadata(&record.metadata)
    else {
        return false;
    };
    if !delivery.gates.is_empty() {
        return true;
    }
    let Some(candidate) = delivery.candidate.as_ref() else {
        return false;
    };
    matches!(
        candidate.promotion,
        Status::Gate(GateVerdict::GateFailed)
            | Status::Gate(GateVerdict::NoChangesGateFailed)
            | Status::VerificationPending
            | Status::Applied
    ) || candidate.candidate.is_some()
}

fn acceptance_candidate(
    promotion: &Value,
) -> Option<crate::agent_task_promotion::AgentTaskCandidateFingerprint> {
    promotion
        .pointer("/provenance/candidate/fingerprint")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .filter(candidate_is_complete)
}

fn candidate_is_complete(
    candidate: &crate::agent_task_promotion::AgentTaskCandidateFingerprint,
) -> bool {
    !candidate.schema.trim().is_empty()
        && !candidate.target_path.trim().is_empty()
        && !candidate.head.trim().is_empty()
        && !candidate.tree.trim().is_empty()
}

fn empty_acceptance_candidate() -> crate::agent_task_promotion::AgentTaskCandidateFingerprint {
    crate::agent_task_promotion::AgentTaskCandidateFingerprint {
        schema: String::new(),
        target_path: String::new(),
        head: String::new(),
        changed_files: Vec::new(),
        tree: String::new(),
    }
}

pub fn record_promotion(run_id: &str, promotion: Value) -> Result<AgentTaskRunRecord> {
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    record_promotion_in_store(&lifecycle_store, run_id, promotion)
}

/// Retain a bounded, ordered replay of runner-delivered promotion frames. This
/// is observer evidence only; promotion checkpoints remain the recovery authority.
pub fn record_promotion_progress_frames(
    run_id: &str,
    runner_job_id: &str,
    frames: impl IntoIterator<Item = (u64, Value)>,
) -> Result<()> {
    const MAX_FRAMES: usize = 64;

    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let run_id = sanitize_run_id(run_id);
    let frames: Vec<_> = frames.into_iter().collect();
    let runner_job_id = homeboy_core::redaction::redact_string(runner_job_id);
    lifecycle_store.advance_when(
        &run_id,
        AgentTaskAdvance::PromotionProgress,
        |record, write| {
            let events = record.promotion_progress_frames_mut(write);
            let mut changed = false;
            for (sequence, frame) in &frames {
                if events.iter().any(|event| {
                    event.runner_job_id == runner_job_id && event.sequence == *sequence
                }) {
                    continue;
                }
                events.push(PromotionProgressFrame {
                    runner_job_id: runner_job_id.clone(),
                    sequence: *sequence,
                    frame: homeboy_core::redaction::redact_json(frame),
                    recorded_at: now_timestamp(),
                });
                changed = true;
            }
            if events.len() > MAX_FRAMES {
                let excess = events.len() - MAX_FRAMES;
                events.drain(..excess);
                changed = true;
            }
            changed
        },
    )?;
    Ok(())
}

pub fn record_promotion_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    mut promotion: Value,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let owner = lifecycle_store.read_record(&run_id)?;
    if let Some(cook_id) = owner.metadata.get("cook_id").and_then(Value::as_str) {
        let title =
            crate::agent_task_service::candidate_publication_title(lifecycle_store, &run_id).ok();
        crate::agent_task_promotion::pin_applied_candidate(
            cook_id,
            &mut promotion,
            title.as_deref(),
        )?;
    }
    super::gate_logs::retain(lifecycle_store, &run_id, &mut promotion)?;
    // The run state follows the delivery this promotion produces (see
    // `CookDelivery::lifecycle`): a candidate that has not completed
    // controller-owned verification is recoverable evidence, not a successful
    // completed run (#14315), and a verified one releases a latch its own
    // pending or deferred verification set (homeboy#15008).
    let record = record_cook_delivery(lifecycle_store, &run_id, |record, draft| {
        let artifacts = &mut draft.artifacts;
        // The history appends each new report once.
        if artifacts.promotion.as_ref() == Some(&promotion) {
            return None;
        }
        // The first post-apply checkpoint is immutable recovery authority. Later
        // gate/finalization reports advance the latest promotion without
        // obscuring the exact candidate that may be resumed after a coordinator
        // loss.
        if promotion.get("status").and_then(Value::as_str) == Some("verification_pending") {
            artifacts
                .source_checkpoint
                .get_or_insert_with(|| {
                    // Recovery replays the full report from promotion history. This
                    // checkpoint only binds the delivery's proof of application.
                    json!({
                        "candidate": promotion["candidate"],
                        "target": {
                            "worktree": promotion.pointer("/target/worktree"),
                            "path": promotion.pointer("/target/path"),
                        },
                        "to_worktree": promotion["to_worktree"],
                        "verified_base": { "sha": promotion.pointer("/verified_base/sha") },
                        "provenance": {
                            "post_apply": promotion.pointer("/provenance/post_apply"),
                            "resumed_post_apply_promotion": promotion.pointer("/provenance/resumed_post_apply_promotion"),
                            "candidate": promotion.pointer("/provenance/candidate").map(|candidate| !candidate.is_null()).filter(|present| *present),
                        },
                    })
                });
        }
        artifacts.promotions.push(promotion.clone());
        artifacts.promotion = Some(promotion.clone());
        if let Some(acceptance) = record.acceptance.as_mut() {
            let candidate = acceptance_candidate(&promotion);
            let base_sha = promotion
                .pointer("/verified_base/sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if candidate
                .as_ref()
                .is_none_or(|candidate| !acceptance.matches_candidate(candidate, &base_sha))
            {
                acceptance.archive();
                acceptance.verdict = AgentTaskAcceptanceVerdict::Pending;
                acceptance.candidate = candidate.unwrap_or_else(empty_acceptance_candidate);
                acceptance.base_sha = base_sha;
                acceptance.actor = None;
                acceptance.recorded_at = None;
                acceptance.provider_ref = None;
                acceptance.verifier = None;
                acceptance.attestation = None;
                acceptance.signature = None;
                acceptance.key_id = None;
                acceptance.evidence_refs.clear();
                acceptance.repair_attempts = 0;
            }
        }
        if record.acceptance.is_none()
            && promotion.get("status").and_then(Value::as_str) == Some("applied")
        {
            let requirement = record
                .metadata
                .get("acceptance_requirement")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok());
            let candidate = acceptance_candidate(&promotion);
            let base_sha = promotion
                .pointer("/verified_base/sha")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty());
            if let (Some(requirement), Some(candidate), Some(base_sha)) =
                (requirement, candidate, base_sha)
            {
                record.acceptance = Some(AgentTaskAcceptanceRecord::pending(
                    requirement,
                    candidate,
                    base_sha.to_string(),
                ));
            }
        }
        Some(CookDeliveryCommit::FollowDelivery)
    })?;
    if let Ok(aggregate) = lifecycle_store.read_aggregate(&run_id) {
        update_cook_candidate_after_completion_in_store(
            lifecycle_store,
            &record,
            &aggregate,
            Some(promotion),
        )?;
    }
    Ok(record)
}

/// Record a verdict against an explicitly rooted store. The thin delegation to
/// the feedback-bearing sibling mirrors the ambient pair exactly.
pub fn record_acceptance_verdict_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    verdict: AgentTaskAcceptanceVerdict,
    evidence_refs: Vec<String>,
    token: String,
) -> Result<AgentTaskRunRecord> {
    record_acceptance_verdict_with_feedback_in_store(
        lifecycle_store,
        run_id,
        verdict,
        evidence_refs,
        token,
        None,
    )
}

/// Record an authority verdict inside an explicitly rooted store.
///
/// The pre-verification binding read, the drift comparison made again under the
/// record mutation, and the durable verdict write are one compare-and-swap and
/// all three follow the injected root. Read ambiently, the binding this call
/// sends to the authority would describe another home's applied promotion,
/// while the verdict it produced landed here — a signed attestation bound to a
/// candidate this store never promoted, with the drift guard that exists to
/// catch exactly that comparing the wrong two records.
///
/// The bounded validation guards are repeated here rather than moved behind the
/// ambient entry point: a blank token, an empty evidence list, oversized
/// feedback, and feedback on a non-rejection are refused before any store is
/// touched, exactly as they are today.
///
/// The acceptance verifier registry is deliberately left process-global. It is
/// configured trust material and a subprocess contract, not durable lifecycle
/// state, so it is not one of this store's roots.
pub fn record_acceptance_verdict_with_feedback_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    verdict: AgentTaskAcceptanceVerdict,
    evidence_refs: Vec<String>,
    token: String,
    feedback: Option<String>,
) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    if token.trim().is_empty() || evidence_refs.is_empty() {
        return Err(Error::validation_invalid_argument(
            "acceptance",
            "acceptance requires an authority token and at least one evidence reference",
            None,
            None,
        ));
    }
    let feedback = feedback
        .map(|feedback| feedback.trim().to_string())
        .filter(|feedback| !feedback.is_empty());
    if feedback
        .as_ref()
        .is_some_and(|feedback| feedback.len() > 2000)
    {
        return Err(Error::validation_invalid_argument(
            "feedback",
            "reviewer remediation feedback must be at most 2000 bytes",
            None,
            None,
        ));
    }
    if feedback.is_some() && verdict != AgentTaskAcceptanceVerdict::Rejected {
        return Err(Error::validation_invalid_argument(
            "feedback",
            "reviewer remediation feedback is only valid with a rejected verdict",
            None,
            None,
        ));
    }
    let existing = lifecycle_store.read_record(&run_id)?;
    let acceptance = existing.acceptance.as_ref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "acceptance",
            "acceptance is not required for this run",
            None,
            None,
        )
    })?;
    validate_acceptance_requirement(&acceptance.requirement)?;
    if acceptance.verdict == AgentTaskAcceptanceVerdict::Pending
        && (!candidate_is_complete(&acceptance.candidate) || acceptance.base_sha.trim().is_empty())
    {
        return Err(Error::validation_invalid_argument(
            "acceptance",
            "acceptance is unavailable until an applied promotion records the candidate and verified base",
            None,
            None,
        ));
    }
    if !promotion_is_applied(&existing.metadata) {
        return Err(Error::validation_invalid_argument(
            "acceptance",
            "acceptance requires an applied promotion with green deterministic gates",
            None,
            None,
        ));
    }
    // Keep the pre-verification binding and compare it again under the durable
    // record mutation. An authority result cannot be applied to a promotion
    // that advanced while the authority was deciding.
    let expected_requirement = acceptance.requirement.clone();
    let expected_candidate = acceptance.candidate.clone();
    let expected_base_sha = acceptance.base_sha.clone();
    let request = AgentTaskAcceptanceVerificationRequest {
        requirement: expected_requirement.clone(),
        verdict,
        candidate: expected_candidate.clone(),
        base_sha: expected_base_sha.clone(),
        evidence_refs: evidence_refs.clone(),
        token,
    };
    let (attestation, verifier) = with_acceptance_verifier(|verifier| {
        (verifier.verify_acceptance(&request), verifier.provenance())
    });
    let attestation = attestation?;
    validate_attestation(&acceptance.requirement, &attestation)?;
    if verifier.verifier.trim().is_empty() || verifier.configuration.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "acceptance",
            "authority verifier has incomplete configured provenance",
            None,
            None,
        ));
    }
    if acceptance.verdict == verdict
        && acceptance.actor.as_deref() == Some(attestation.actor.as_str())
        && acceptance.evidence_refs == evidence_refs
    {
        return Ok(existing);
    }
    let mut promotion_drifted = false;
    let record = lifecycle_store.mutate_record(&run_id, |record| {
        let Some(acceptance) = record.acceptance.as_mut() else {
            promotion_drifted = true;
            return false;
        };
        if acceptance.requirement != expected_requirement
            || acceptance.candidate != expected_candidate
            || acceptance.base_sha != expected_base_sha
            || !promotion_is_applied(&record.metadata)
        {
            promotion_drifted = true;
            return false;
        }
        if matches!(verdict, AgentTaskAcceptanceVerdict::Pending) {
            return false;
        }
        if acceptance.verdict == verdict
            && acceptance.actor.as_deref() == Some(attestation.actor.as_str())
            && acceptance.evidence_refs == evidence_refs
        {
            return false;
        }
        acceptance.archive();
        acceptance.verdict = verdict;
        acceptance.actor = Some(attestation.actor.clone());
        acceptance.recorded_at = Some(attestation.issued_at.clone());
        acceptance.provider_ref = Some(attestation.provider_ref.clone());
        acceptance.verifier = Some(verifier.clone());
        acceptance.attestation = Some(attestation.clone());
        acceptance.signature = Some(attestation.signature.clone());
        acceptance.key_id = Some(attestation.key_id.clone());
        acceptance.evidence_refs = evidence_refs.clone();
        let repair = if verdict == AgentTaskAcceptanceVerdict::Rejected {
            acceptance.repair_attempts = acceptance.repair_attempts.saturating_add(1);
            Some(json!({
                "status": if acceptance.repair_attempts == 1 { "repair_available" } else { "repair_exhausted" },
                "candidate": acceptance.candidate,
                "base_sha": acceptance.base_sha,
                "attempts": acceptance.repair_attempts,
                "max_attempts": 1,
                "evidence_refs": acceptance.evidence_refs,
                "feedback": feedback,
            }))
        } else {
            None
        };
        if let Some(repair) = repair {
            record
                .ensure_metadata_object()
                .insert("acceptance_repair".to_string(), repair);
        }
        record.updated_at = Some(now_timestamp());
        true
    })?;
    if promotion_drifted {
        return Err(Error::validation_invalid_argument(
            "acceptance",
            "acceptance candidate changed while the authority verdict was being recorded; rerun acceptance for the current applied promotion",
            None,
            None,
        ));
    }
    record.ok_or_else(|| Error::validation_invalid_argument("acceptance", "acceptance is not required for this run, does not match the declared authority/policy, or the identical verdict is already durable", None, None))
}

/// Acceptance binds to an applied promotion: its candidate's gates are green.
fn promotion_is_applied(metadata: &Value) -> bool {
    crate::agent_task_service::CookDelivery::from_run_metadata(metadata).is_some_and(|delivery| {
        delivery.promotion() == Some(crate::agent_task_promotion::AgentTaskPromotionStatus::Applied)
    })
}

/// Persist the controller publication result separately from promotion so a
/// resumed cook can prove finalization already completed before it publishes.

pub fn record_cook_finalization_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    mut finalization: Value,
) -> Result<AgentTaskRunRecord> {
    crate::agent_task_finalization::store_finalization_report(&mut finalization);
    let record = record_cook_delivery(lifecycle_store, run_id, |_, draft| {
        draft.artifacts.finalization = Some(finalization.clone());
        Some(CookDeliveryCommit::FollowDelivery)
    })?;
    // Feedback this attempt received was returned to pending when its
    // candidate settled unpublished (#19693); publishing that candidate
    // delivers it.
    let published = crate::agent_task_service::CookDelivery::from_run_metadata(&record.metadata)
        .is_some_and(|delivery| delivery.published());
    if let Some(cook_id) = record.metadata["cook_id"].as_str().filter(|_| published) {
        crate::agent_task_feedback::CookFeedbackStore::new(lifecycle_store.data_root())
            .acknowledge_carried(cook_id, run_id)?;
    }
    Ok(record)
}

pub fn record_cook_force_with_lease_receipt_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    receipt: Value,
) -> Result<AgentTaskRunRecord> {
    record_cook_delivery(lifecycle_store, run_id, |_, draft| {
        draft.artifacts.force_with_lease = Some(receipt.clone());
        Some(CookDeliveryCommit::FollowDelivery)
    })
}

/// Enrich the same legacy blocker without replacing a newer delivery decision.
pub(crate) fn retain_recovered_target_move_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    expected: &crate::agent_task_service::CookDeliveryBlocker,
    verdict: &crate::agent_task_finalization::TargetMoveRefusal,
) -> Result<AgentTaskRunRecord> {
    record_cook_delivery(lifecycle_store, run_id, |_, draft| {
        let blocker = draft.recorded.as_mut()?.blocker.as_mut()?;
        if blocker != expected || blocker.target_move.is_some() {
            return None;
        }
        blocker.target_move = Some(verdict.clone());
        Some(CookDeliveryCommit::FollowDelivery)
    })
}

/// Record why delivery stopped at a step that leaves no receipt of its own,
/// e.g. a refused publication. The
/// blocker binds to the candidate it blocked: a later promotion of a different
/// candidate, or a publication, supersedes it.
pub(crate) fn record_cook_delivery_blocker_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    blocker: crate::agent_task_service::CookDeliveryBlocker,
) -> Result<AgentTaskRunRecord> {
    record_cook_delivery(lifecycle_store, run_id, |_, draft| {
        let mut delivery = crate::agent_task_service::CookDelivery::project(
            &draft.artifacts,
            draft.recorded.as_ref(),
        )
        .or_else(|| crate::agent_task_service::CookDelivery::before_promotion(&blocker))?;
        delivery.state = crate::agent_task_service::CookDeliveryState::Blocked;
        delivery.blocker = Some(blocker.clone());
        draft.recorded = Some(delivery);
        Some(CookDeliveryCommit::FollowDelivery)
    })
}
