use super::*;

const ALREADY_TERMINAL_FIELD: &str = "already_terminal";

enum CancelResolvedOutcome {
    Cancelled(AgentTaskRunRecord),
    AlreadyTerminal(AgentTaskRunRecord),
    /// The record was not terminal when this cancellation began, but became
    /// terminal *during* it — a runner daemon or controller job publishing its
    /// terminal result while cancellation was in flight. This is a race the
    /// cancellation request legitimately loses, not evidence the request
    /// targeted an already-finished run; every entry point reports it as
    /// success and returns the now-terminal projection (carrying the request
    /// as `cancellation_request` evidence) rather than the `already_terminal`
    /// error reserved for a request that never had anything left to cancel.
    RaceWonByTerminalRunnerResult(AgentTaskRunRecord),
}

#[cfg(test)]
thread_local! {
    static AFTER_INITIAL_CANCELLATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_RESOLVED_CANCELLATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static RESOLVED_CANCEL_ERROR: std::cell::RefCell<Option<Error>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn install_after_initial_cancellation_for_test(hook: impl FnOnce() + 'static) {
    AFTER_INITIAL_CANCELLATION.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
pub(crate) fn install_before_resolved_cancellation_for_test(hook: impl FnOnce() + 'static) {
    BEFORE_RESOLVED_CANCELLATION.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
pub(crate) fn install_resolved_cancel_error_for_test(error: Error) {
    RESOLVED_CANCEL_ERROR.with(|slot| *slot.borrow_mut() = Some(error));
}

pub(crate) fn is_already_terminal_cancel_error(error: &Error) -> bool {
    error.code == ErrorCode::ValidationInvalidArgument
        && error
            .details
            .get("field")
            .and_then(serde_json::Value::as_str)
            == Some(ALREADY_TERMINAL_FIELD)
}

fn already_terminal_error(record: &AgentTaskRunRecord) -> Error {
    Error::validation_invalid_argument(
        ALREADY_TERMINAL_FIELD,
        format!(
            "agent-task run '{}' is already terminal with state {:?}",
            record.run_id,
            record.state()
        ),
        Some(record.run_id.clone()),
        None,
    )
}

/// The run's retained `run.cancelled` receipt. Its payload is exempt from the
/// bounded event-payload pruning, so it is found however many newer events the
/// run has accumulated (#15718).
fn retained_cancellation_receipt(
    observation: &homeboy_core::observation::ObservationStore,
    run_id: &str,
) -> Result<Option<homeboy_control_plane_contract::ControlPlaneEvent>> {
    let run = homeboy_control_plane_contract::RunId::new(run_id).map_err(|error| {
        Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(run_id.to_string()),
            None,
        )
    })?;
    observation.durable_control_plane_event(&run, "run.cancelled")
}

/// Cancellation is a write invariant (#15718): a record carries
/// `cancellation_provenance` only in the commit that makes it `Cancelled`.
///
/// The provenance is what emits the run's immutable `run.cancelled` receipt,
/// so a live run carrying it would mint a cancellation that `runs.status`, the
/// active-run SQL and the lifecycle read all disagree about. Checked once, by
/// the single lifecycle write path, so no commit kind can bypass it.
pub(crate) fn validate_cancellation_invariant(record: &AgentTaskRunRecord) -> Result<()> {
    if record.state() == RunExecutionState::Cancelled
        || record.cancellation().is_none_or(|c| c.provenance.is_none())
    {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        "cancellation_provenance",
        format!(
            "agent-task run '{}' cannot record cancellation provenance in state {:?}; \
             provenance is committed only with the transition to Cancelled",
            record.run_id,
            record.state()
        ),
        Some(record.run_id.clone()),
        None,
    ))
}

/// The event ledger can outlive the cancellation it records: a runner's late
/// acceptance supersedes the synthetic cancellation of an expired Lab handoff
/// and drops its provenance, but the receipt stays. Reuse that first immutable
/// cancellation payload when an operator later cancels the run; writing a
/// different payload under the same event key would roll back the record
/// mutation with an idempotency collision.
fn canonical_cancellation_provenance_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<Option<Value>> {
    retained_cancellation_receipt(&lifecycle_store.open_observation_readonly()?, run_id)?
        .map(|event| {
            event
                .data
                .get("provenance")
                .filter(|provenance| provenance.is_object())
                .cloned()
                .ok_or_else(|| {
                    Error::internal_unexpected(format!(
                        "canonical cancellation event for '{run_id}' has no provenance"
                    ))
                })
        })
        .transpose()
}

fn run_after_initial_cancellation_for_test() {
    #[cfg(test)]
    AFTER_INITIAL_CANCELLATION.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

fn run_before_resolved_cancellation_for_test() {
    #[cfg(test)]
    BEFORE_RESOLVED_CANCELLATION.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

pub fn cancel_run(run_id: &str, reason: Option<&str>) -> Result<AgentTaskRunRecord> {
    cancel_run_in_store(
        &AgentTaskLifecycleStore::from_environment()?,
        run_id,
        reason,
    )
}

/// Apply a cancellation annotation to the record read under the lifecycle lock
/// rather than to the caller's copy, which a process signal, a service
/// reconciliation or a runner call may have left stale (#15718). Only the
/// annotation is applied; anything committed in between is kept.
fn annotate_stored_record(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    annotate: impl FnOnce(&mut AgentTaskRunRecord),
) -> Result<AgentTaskRunRecord> {
    lifecycle_store
        .mutate_record(run_id, |stored| {
            annotate(stored);
            true
        })?
        .ok_or_else(|| Error::internal_unexpected("cancellation annotation was not applied"))
}

/// Close a Cook mission to every later attempt, retry and follow-up.
///
/// The fence lives on the Cook index, which only a Cook alias owns; any other
/// id is a no-op. Returns whether this call wrote the fence.
///
/// The fence stops future work only. Candidates that already exist keep their
/// state and stay reachable through `recover --regate` and publication; see
/// [`preserved_cook_candidates_in_store`].
pub(crate) fn persist_cook_cancellation_fence(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    actor: &str,
    reason: Option<&str>,
) -> Result<bool> {
    let cook_id = sanitize_run_id(cook_id);
    lifecycle_store.with_store_lock(|| {
        let mut fenced = false;
        lifecycle_store.update_cook_index(&cook_id, |index| {
            if index.cancellation_fence.is_some() {
                return false;
            }
            index.cancellation_fence = Some(json!({
                "state": "cancelled",
                "actor": actor,
                "cancelled_at": now_timestamp(),
                "reason": reason.unwrap_or("cancel requested"),
            }));
            fenced = true;
            true
        })?;
        Ok(fenced)
    })
}

/// A cancelled Cook stops running (#19810, #19829). Every continuation worker
/// is terminated and its claim settled, and every settled run that still
/// names a live runner or execution-step process has that process tree
/// terminated (SIGTERM, then SIGKILL after the bounded grace). Non-terminal
/// runs are left to the cancellation pipeline, which records their own
/// termination evidence.
pub(crate) fn stop_cook_processes_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> std::collections::BTreeMap<String, Error> {
    cook_member_ids_in_store(store, cook_id)
        .into_iter()
        .filter_map(|run_id| {
            store.read_record(&run_id).ok()?;
            let stopped = stop_run_processes_in_store(store, &run_id);
            stopped.err().map(|error| (run_id, error))
        })
        .collect()
}

/// Stop one Cook member's continuation and, once the member is settled, every
/// process it still names.
pub(crate) fn stop_run_processes_in_store(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<()> {
    let record = store.read_record(run_id)?;
    if !record.state().is_terminal() {
        request_cook_continuation_cancel(store, run_id)?;
        return Ok(());
    }
    stop_cook_continuation(store, run_id)?;
    for (pid, _) in super::run_owner::surviving_run_processes(&record) {
        let termination = homeboy_core::process::terminate_process_tree(
            pid,
            homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
        )?;
        store.advance_when(
            run_id,
            AgentTaskAdvance::RequestCancellation,
            |stored, write| {
                stored.cancellation_mut(write).live = Some(termination_evidence(&termination));
                true
            },
        )?;
    }
    // Cancellation can leave orphans even when the agent result was already terminal.
    super::run_processes::release(run_id);
    // Replay the terminal projection to release the workspace lease.
    store.project_terminal_record_after_unlock(run_id)?;
    Ok(())
}

fn termination_evidence(termination: &homeboy_core::process::ProcessTreeTermination) -> Value {
    json!({
        (crate::agent_task_lifecycle::run_owner::OWNER_PID_DETAIL): termination.owner_pid,
        "descendant_pids": termination.descendant_pids,
        "signalled_pids": termination.signalled_pids,
        "signal": termination.signal,
        "killed_pids": termination.killed_pids,
        "surviving_pids": termination.surviving_pids,
        "recovery_commands": termination.recovery_commands,
    })
}

/// Cancel the continuation, not the attempt's retained candidate.
///
/// A live claim held by another verifiable process is terminated (SIGTERM,
/// then SIGKILL after the bounded grace) and its work settles cancelled in the
/// same call, releasing the claim (#19829). A claim this process holds, or one
/// without exact start evidence, is only asked to stop: its owner still owns
/// cleanup of its gate and must settle before recovery can replace it.
pub(crate) fn request_cook_continuation_cancel(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    let (accepted, settled) = stop_cook_continuation(store, run_id)?;
    if settled {
        super::run_processes::release(run_id);
    }
    Ok(accepted)
}

/// Stop or request a stop, leaving process release to the enclosing cancel
/// boundary (which may still need to stop the other owners of the run).
fn stop_cook_continuation(store: &AgentTaskLifecycleStore, run_id: &str) -> Result<(bool, bool)> {
    let requested = store.advance_cook_continuation(run_id, |_, continuation, _| {
        if let Some(CookContinuationStage::Claimed {
            cancel_requested, ..
        }) = continuation.work.as_mut().map(|work| &mut work.stage)
        {
            return !std::mem::replace(cancel_requested, true);
        }
        false
    })?;
    let claimant = store
        .read_record(run_id)?
        .cook_continuation_work()
        .and_then(|work| match &work.stage {
            CookContinuationStage::Claimed {
                claim_identity,
                owner_pid,
                owner_start_identity: Some(identity),
                owner_boot_id,
                ..
            } => super::run_owner::signallable(super::run_owner::ProcessOwner {
                pid: *owner_pid,
                start_identity: Some(identity.clone()),
                boot_id: owner_boot_id.clone(),
            })
            .map(|(pid, _)| (pid, claim_identity.clone())),
            _ => None,
        });
    let terminated = match claimant {
        Some((pid, claim_identity)) => {
            let termination = homeboy_core::process::terminate_process_tree(
                pid,
                homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
            )?;
            Some((claim_identity, termination))
        }
        None => None,
    };
    let mut accepted = requested.is_some() || terminated.is_some();
    let mut settled = false;
    store.advance_cook_continuation(run_id, |_, continuation, _| {
        let Some(work) = continuation.work.as_mut() else {
            return false;
        };
        let killed = match (&work.stage, &terminated) {
            (
                CookContinuationStage::Claimed { claim_identity, .. },
                Some((terminated_claim, termination)),
            ) if claim_identity == terminated_claim => Some(termination),
            _ => None,
        };
        settled = false;
        let live = killed.is_none() && work.live_claim();
        match &mut work.stage {
            CookContinuationStage::Claimed {
                cancel_requested, ..
            } if live => {
                accepted = true;
                !std::mem::replace(cancel_requested, true)
            }
            CookContinuationStage::Claimed { .. } | CookContinuationStage::Pending { .. } => {
                accepted = true;
                settled = matches!(work.stage, CookContinuationStage::Claimed { .. });
                work.stage = CookContinuationStage::Cancelled {
                    stopped_worker: killed.map(|termination| CookContinuationStoppedWorker {
                        pid: termination.owner_pid,
                        signal: termination.signal.into(),
                    }),
                };
                true
            }
            _ => false,
        }
    })?;
    Ok((accepted, settled))
}

/// The candidates a fenced Cook mission keeps reachable, each with the command
/// that regates or publishes it. Admission is the fenced run state's own
/// `Recover` verdict, so this list and `recover --regate` cannot disagree.
pub fn preserved_cook_candidates_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Vec<homeboy_control_plane_contract::ControlPlanePreservedCandidate> {
    let Ok(index) = lifecycle_store.read_cook_index(cook_id) else {
        return Vec::new();
    };
    index
        .attempts
        .iter()
        .filter_map(|attempt| lifecycle_store.read_record(&attempt.run_id).ok())
        .filter(|record| {
            let state = CookRunState::of(record).with_cook_index_fence(true);
            state.allows(homeboy_control_plane_contract::ControlPlaneAction::Recover)
                && !super::cook_run_state::delivery_published(record)
        })
        .map(
            |record| homeboy_control_plane_contract::ControlPlanePreservedCandidate {
                recover_command: format!("homeboy agent-task recover {} --regate", record.run_id),
                retire_command: (record.state() == RunExecutionState::CandidateRecoverable)
                    .then(|| format!("homeboy agent-task cancel {}", record.run_id)),
                state: serde_json::to_value(record.state())
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                run_id: record.run_id,
            },
        )
        .collect()
}

/// The only fence reader: the Cook index named by the record's `cook_id` (else
/// its run id) owns the mission fence (#18827).
pub fn cook_cancellation_fence(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Option<Value> {
    let cook_id = record.cook_id().unwrap_or(&record.run_id);
    store
        .read_cook_index(cook_id)
        .ok()
        .and_then(|index| index.cancellation_fence)
}

/// A retired candidate is just a `Cancelled` record; the reason lives on the
/// cancellation request, so nothing else is written. Only an exact cancel of
/// the candidate's own attempt retires it; a mission cancel never does.
fn retire_candidate_in_store(store: &AgentTaskLifecycleStore, run_id: &str) -> Result<bool> {
    Ok(store
        .transition_when(run_id, |current, _| {
            if current.state() != RunExecutionState::CandidateRecoverable {
                return None;
            }
            Some(AgentTaskTransition::Terminate {
                outcome: RunExecutionState::Cancelled,
                metadata: Default::default(),
            })
        })?
        .is_some())
}

pub(crate) fn cook_member_ids_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
) -> Vec<String> {
    let Ok(index) = store.read_cook_index(cook_id) else {
        return Vec::new();
    };
    let mut ids = vec![cook_id.to_string()];
    ids.extend(index.attempts.into_iter().map(|attempt| attempt.run_id));
    if let Ok(parent) = store.read_record(cook_id) {
        if let Some(child) = parent
            .detached_handoff()
            .and_then(DetachedHandoff::child_attempt_run_id)
        {
            ids.push(child.to_owned());
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// The store-rooted counterpart of [`cancel_run`].
///
/// Alias resolution and cancellation are one loop: this re-resolves the Cook
/// alias after each pass and cancels whatever became authoritative. Resolving
/// the alias in one installation and cancelling in another would follow an
/// index that names attempts the cancelled store has never heard of — and would
/// terminate the loop on an equality between two different homes' answers
/// (#7505).
pub fn cancel_run_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    reason: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    let requested_run_id = sanitize_run_id(run_id);
    // The Cook index is the authority every later attempt registration shares.
    // Fence it before resolving the current alias so a retry cannot become the
    // new mission outcome between cancellation passes.
    persist_cook_cancellation_fence(lifecycle_store, &requested_run_id, "controller", reason)?;
    let current = resolve_run_id_in_store(lifecycle_store, &requested_run_id)?;
    let mut member_errors = stop_cook_processes_in_store(lifecycle_store, &requested_run_id);
    member_errors.extend(cancel_other_cook_members_in_store(
        lifecycle_store,
        &requested_run_id,
        &current,
        reason,
    ));
    let record = cancel_current_run_in_store(lifecycle_store, &requested_run_id, &current, reason)?;
    match member_errors.into_values().next() {
        Some(error) => Err(error),
        None => Ok(record),
    }
}

pub(crate) fn cancel_other_cook_members_in_store(
    store: &AgentTaskLifecycleStore,
    cook_id: &str,
    current: &str,
    reason: Option<&str>,
) -> std::collections::BTreeMap<String, Error> {
    cook_member_ids_in_store(store, cook_id)
        .into_iter()
        .filter(|id| {
            id != current
                && store
                    .read_record(id)
                    .is_ok_and(|run| !run.state().is_terminal())
        })
        .filter_map(|id| {
            cancel_resolved_run_in_store(store, &id, reason, None)
                .err()
                .map(|error| (id, error))
        })
        .collect()
}

fn cancel_current_run_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    requested_run_id: &str,
    current: &str,
    reason: Option<&str>,
) -> Result<AgentTaskRunRecord> {
    if lifecycle_store.read_record(current).is_ok()
        && request_cook_continuation_cancel(lifecycle_store, current)?
    {
        return lifecycle_store.read_record(current);
    }
    // A Cook alias need not have a literal run record.
    let retired = if lifecycle_store.read_cook_index(requested_run_id).is_ok() {
        false
    } else {
        lifecycle_store
            .with_store_lock(|| retire_candidate_in_store(lifecycle_store, requested_run_id))?
    };
    if retired {
        return lifecycle_store.read_record(requested_run_id);
    }
    let mut resolved_run_id = resolve_run_id_in_store(lifecycle_store, requested_run_id)?;
    // Index publication is independent from parent cancellation. Re-resolve
    // after each mutation until the Cook alias is stable, so every attempt that
    // became authoritative during this operation receives cancellation too.
    for pass in 0..3 {
        // Cancellation by Cook ID is idempotent once its indexed attempt has
        // finished. Keep exact-run cancellation strict: an operator targeting
        // that literal terminal attempt still receives the terminal-state error.
        if resolved_run_id != requested_run_id {
            let resolved_record = lifecycle_store.read_record(&resolved_run_id)?;
            if resolved_record.state().is_terminal() {
                return Ok(resolved_record);
            }
        }
        run_before_resolved_cancellation_for_test();
        let record =
            match cancel_resolved_run_in_store(lifecycle_store, &resolved_run_id, reason, None)? {
                CancelResolvedOutcome::Cancelled(record) => record,
                CancelResolvedOutcome::RaceWonByTerminalRunnerResult(record) => record,
                CancelResolvedOutcome::AlreadyTerminal(record)
                    if resolved_run_id != requested_run_id =>
                {
                    record
                }
                CancelResolvedOutcome::AlreadyTerminal(record) => {
                    return Err(already_terminal_error(&record));
                }
            };
        // A first child can have been submitted after reservation but before
        // index publication. Cancel it through the reservation link so it
        // cannot remain an unindexed queued record.
        cancel_reserved_detached_cook_handoff_attempt_if_cancelled_in_store(
            lifecycle_store,
            requested_run_id,
        )?;
        if pass == 0 {
            run_after_initial_cancellation_for_test();
        }
        let resolved_after_cancellation =
            resolve_run_id_in_store(lifecycle_store, requested_run_id)?;
        if resolved_after_cancellation == resolved_run_id {
            super::cook_baselines::release_terminal_baselines(
                lifecycle_store,
                requested_run_id,
                &record.run_id,
            );
            return Ok(record);
        }
        resolved_run_id = resolved_after_cancellation;
    }
    Err(Error::internal_unexpected(format!(
        "Cook alias '{}' changed repeatedly while cancellation was in progress",
        requested_run_id
    )))
}

/// Cancel an initial detached Cook only when the requesting controller job owns
/// the launch generation still recorded on the handoff parent.
pub fn cancel_claimed_detached_cook_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    cook_id: &str,
    launcher_id: &str,
    reason: Option<&str>,
) -> Result<Option<AgentTaskRunRecord>> {
    let cook_id = sanitize_run_id(cook_id);
    // The parent's `Cancelled` state is the handoff fence: the pipeline below
    // kills an attached child and every later attach or materialization
    // refuses a terminal parent.
    let parent = lifecycle_store.read_record(&cook_id)?;
    if parent
        .detached_handoff()
        .and_then(DetachedHandoff::launcher_id)
        != Some(launcher_id)
    {
        return Ok(None);
    }
    cancel_run_in_store(lifecycle_store, &cook_id, reason).map(Some)
}

/// Cancel one literal run through an explicitly selected lifecycle store.
///
/// This is the same cancellation pipeline as [`cancel_run_in_store`] without
/// Cook alias resolution: reserved handoff reconciliation and the stale-run
/// reconciler need exact-record semantics, and must not cross into another
/// root merely because two roots use the same run ID.
///
/// `provenance` is written as the run's `cancellation_provenance` (and so its
/// immutable `run.cancelled` receipt) instead of the operator default. A
/// reconciler records itself and the evidence it acted on, so the receipt never
/// claims an operator requested a cancellation nobody asked for. An already
/// retained canonical receipt still wins: its event key is immutable.
pub(crate) fn cancel_exact_run_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    reason: Option<&str>,
    provenance: Option<Value>,
) -> Result<AgentTaskRunRecord> {
    match cancel_resolved_run_in_store(
        lifecycle_store,
        &sanitize_run_id(run_id),
        reason,
        provenance,
    )? {
        CancelResolvedOutcome::Cancelled(record)
        | CancelResolvedOutcome::RaceWonByTerminalRunnerResult(record) => Ok(record),
        CancelResolvedOutcome::AlreadyTerminal(record) => Err(already_terminal_error(&record)),
    }
}

pub(super) fn ensure_rooted_exact_cancellation_supported(
    record: &AgentTaskRunRecord,
) -> Result<()> {
    if record.state().is_terminal() && !CookRunState::of(record).live_owner {
        return Err(Error::validation_invalid_argument(
            "run_id",
            format!(
                "agent-task run '{}' is already terminal with state {:?}",
                record.run_id,
                record.state()
            ),
            Some(record.run_id.clone()),
            None,
        ));
    }
    // Candidate adoption and runner-owned managed services still have no
    // lifecycle-rooted owner transport for the action-eligibility projection.
    if record.candidate_adoption().is_some_and(|attempt| {
        attempt.is_active()
            || attempt.state == "cancel_requested"
            || attempt.phase == "gate_orphaned"
    }) {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "rooted exact cancellation cannot reconcile candidate adoption without an explicit lifecycle-store transport",
            Some(record.run_id.clone()),
            None,
        ));
    }
    if record.materialization().service_supervisor.is_some() {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "rooted exact cancellation cannot reconcile runner-owned managed services without an explicit lifecycle-store transport",
            Some(record.run_id.clone()),
            None,
        ));
    }
    Ok(())
}

/// Settle a live handoff parent whose cancellation was requested before its
/// child was stopped, or `None` when no cancellation is pending.
pub(super) fn settle_requested_handoff_cancellation(
    record: &AgentTaskRunRecord,
) -> Option<AgentTaskTransition> {
    let mut settled = record.cancellation()?.clone();
    let request = settled.request.clone()?;
    let cancelled_at = now_timestamp();
    let mut prepared = Box::new(record.clone());
    prepared.updated_at = Some(cancelled_at.clone());
    settle_run(
        &mut prepared,
        RunExecutionState::Cancelled,
        ControlPlaneState::Cancelled,
    );
    settled.requested_at = Some(request.requested_at);
    settled.cancelled_at = Some(cancelled_at);
    settled.reason = Some(request.reason);
    settled.provenance = request.provenance;
    Some(AgentTaskTransition::SettleCancellation {
        prepared,
        cancellation: Box::new(settled),
        aggregate: None,
        record_transition: false,
    })
}

fn deferred_cancellation(reason: Option<&str>) -> CancellationRequest {
    CancellationRequest {
        requested_at: now_timestamp(),
        reason: reason.unwrap_or("cancel requested").to_string(),
        recovery_action: None,
    }
}

fn successful_provider_execution_is_pending_import(record: &AgentTaskRunRecord) -> bool {
    record.state() == RunExecutionState::Running
        && !record.is_runner_backed()
        && record.has_provider_execution_in(ProviderExecutionState::Succeeded)
}

/// The one agent-task cancellation pipeline: cancel one already-resolved
/// durable run inside an explicitly rooted store.
///
/// It owns the whole sequence — handoff lock, classify, submission fence,
/// controller job, process termination, terminal commit. Alias resolution
/// ([`cancel_run_in_store`]) and non-operator provenance
/// ([`cancel_exact_run_in_store`]) are inputs to it, never separate copies.
///
/// When the runner or controller job reaches a terminal state on its own
/// before cancellation commits, that terminal result is imported as the run
/// outcome and the cancellation request is recorded alongside it as evidence
/// ([`CancelResolvedOutcome::RaceWonByTerminalRunnerResult`]); finished work
/// is never overwritten and the race is not an error.
///
/// Cancellation is destructive and it is not one write: it terminalizes the
/// record, reaps the run's managed services, cancels a controller staging job,
/// projects a runner-job cancellation, finalizes controller scratch, and
/// releases the controller-runtime admission. Every one of those is keyed on
/// the run and every one of them was ambient. A cancel that read state from one
/// home and wrote its terminal record to another is the worst shape in this
/// bug class — it would leave the *observed* run running with its services and
/// admission intact while reporting success (#7505).
///
/// There is no ambient wrapper: both entry points ([`cancel_run_in_store`] and
/// [`cancel_exact_run_in_store`]) resolve exactly one store for the whole
/// operation.
fn cancel_resolved_run_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    reason: Option<&str>,
    provenance: Option<Value>,
) -> Result<CancelResolvedOutcome> {
    #[cfg(test)]
    if let Some(error) = RESOLVED_CANCEL_ERROR.with(|slot| slot.borrow_mut().take()) {
        return Err(error);
    }
    // Cook IDs are stable aliases. Match status and logs by following an
    // materialized attempt once one exists; before then the handoff parent is
    // the direct record and remains cancellable.
    let mut record = lifecycle_store.read_record(&sanitize_run_id(run_id))?;
    // Do not use the pre-lock submission state: admission may resolve the
    // preparing intent while cancellation is queued here.
    let mut pending_handoff_lock = Some(LabHandoffLock::lock_in_store(
        lifecycle_store,
        &record.run_id,
    )?);
    record = lifecycle_store.read_record(&record.run_id)?;
    let submission_handoff_open = record.runner_submission_open();
    if submission_handoff_open && !record.state().is_terminal() {
        lifecycle_store.advance_when(
            &record.run_id,
            AgentTaskAdvance::RequestCancellation,
            |record, write| {
                if record.state().is_terminal() {
                    return false;
                }
                let recovery_action = format!("homeboy agent-task cancel {}", record.run_id);
                record.cancellation_mut(write).runner_submission = Some(CancellationRequest {
                    recovery_action: Some(recovery_action),
                    ..deferred_cancellation(reason)
                });
                true
            },
        )?;
        record = lifecycle_store.read_record(&record.run_id)?;
    }
    let detached_child = record
        .detached_handoff()
        .filter(|_| has_pending_detached_cook_handoff(&record))
        .and_then(|handoff| handoff.child.as_ref());
    if let Some(child) = detached_child {
        let pid = child.pid;
        if child.start_identity.is_none() {
            return Err(Error::validation_invalid_argument(
                "detached_handoff.child.start_identity",
                "detached Cook child has no verifiable start identity",
                Some(record.run_id.clone()),
                None,
            ));
        }
        match child.observation() {
            homeboy_core::process::ProcessIdentityState::Live => {
                // The daemon may deliver the stopped step's exit before the
                // commit below. The request makes that exit settle the handoff
                // as cancelled instead of failed (#21148).
                lifecycle_store.advance_when(
                    &record.run_id,
                    AgentTaskAdvance::RequestCancellation,
                    |stored, write| {
                        if stored.state().is_terminal() {
                            return false;
                        }
                        stored.cancellation_mut(write).request = Some(SupersededCancellation {
                            requested_at: now_timestamp(),
                            reason: reason.unwrap_or("cancel requested").to_string(),
                            provenance: provenance.clone(),
                        });
                        true
                    },
                )?;
                let termination = homeboy_core::process::terminate_process_tree(
                    pid,
                    homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
                )?;
                let evidence = super::DetachedHandoffCancellation {
                    child_pid: pid,
                    signal: termination.signal.to_string(),
                    signalled_pids: termination.signalled_pids,
                    killed_pids: termination.killed_pids,
                    surviving_pids: termination.surviving_pids,
                };
                record = lifecycle_store
                    .advance_when(
                        &record.run_id,
                        AgentTaskAdvance::RequestCancellation,
                        |stored, write| {
                            stored
                                .terminal_evidence_mut(write)
                                .detached_handoff_cancellation = Some(evidence.clone());
                            true
                        },
                    )?
                    .expect("detached child termination always prepares a transition");
            }
            homeboy_core::process::ProcessIdentityState::Dead => {}
            homeboy_core::process::ProcessIdentityState::IdentityMismatch
            | homeboy_core::process::ProcessIdentityState::Unverifiable => {
                return Err(Error::validation_invalid_argument(
                    "detached_handoff.child.start_identity",
                    "refusing to signal a detached Cook child without an exact process identity match",
                    Some(record.run_id.clone()),
                    None,
                ));
            }
        }
    }
    // Service ownership is independent of the scheduler process. Reconcile the
    // durable ledger before terminalizing so an interrupted controller cannot
    // leave a runner-local preview alive after its run is cancelled.
    let service_cleanup =
        crate::agent_task_scheduler::managed_services::reconcile_run_services_on_owner_at(
            &lifecycle_store.data_root(),
            &record.run_id,
            record.materialization().service_supervisor.as_ref(),
            reason.unwrap_or("cancelled"),
        )
        .map_err(Error::internal_unexpected)?;
    if service_cleanup != serde_json::json!({ "transport": "local", "services": [] }) {
        record = annotate_stored_record(lifecycle_store, &record.run_id, |stored| {
            stored.annotate(RunAnnotation::ManagedServiceCleanup, service_cleanup);
        })?;
    }
    if record
        .candidate_adoption()
        .filter(|attempt| {
            attempt.is_active()
                || attempt.state == "cancel_requested"
                || attempt.phase == "gate_orphaned"
        })
        .is_some()
    {
        let process_group = record
            .candidate_adoption()
            .and_then(|attempt| attempt.gate_process_group);
        let reason = reason.unwrap_or("cancel requested").to_string();
        let now = now_timestamp();
        let kind = AgentTaskAdvance::CandidateAdoption;
        let request = lifecycle_store.advance_when(&record.run_id, kind, |stored, write| {
            if let Some(attempt) = stored.candidate_adoption_mut(write).as_mut() {
                attempt.state = "cancel_requested".to_string();
                attempt.phase = "cancelling_gate".to_string();
                attempt.terminal_error = Some(reason.clone());
                attempt.updated_at = now.clone();
                attempt.heartbeat_at = now.clone();
                attempt.cancel_requested_at = Some(now.clone());
            }
            stored.updated_at = Some(now.clone());
            true
        })?;
        record = request.expect("an adoption cancellation request always prepares a transition");

        if let Some(process_group) = process_group {
            if homeboy_engine_primitives::command::process_group_is_running(process_group).map_err(
                |error| {
                    Error::internal_unexpected(format!(
                        "inspect adoption gate process group: {error}"
                    ))
                },
            )? {
                homeboy_core::process::terminate_isolated_process_group(
                    process_group,
                    homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
                )
                .map_err(|error| {
                    Error::internal_unexpected(format!(
                        "terminate adoption gate process group {process_group}: {}",
                        error.message
                    ))
                })?;
            }
        }
        let now = now_timestamp();
        record = lifecycle_store
            .advance_when(&record.run_id, kind, |stored, write| {
                if let Some(attempt) = stored.candidate_adoption_mut(write).as_mut() {
                    attempt.state = "cancelled".to_string();
                    attempt.phase = "terminal".to_string();
                    attempt.terminal_error = Some(reason.clone());
                    attempt.completed_at = Some(now.clone());
                    attempt.updated_at = now.clone();
                    attempt.heartbeat_at = now.clone();
                }
                stored.release_run_owner(write, super::RunOwnerRole::CandidateAdoption);
                stored.updated_at = Some(now.clone());
                true
            })?
            .expect("adoption cancellation always prepares a transition");
        return Ok(CancelResolvedOutcome::Cancelled(record));
    }
    if record.state() == RunExecutionState::Cancelled {
        let cancelled_at = record
            .cancellation()
            .and_then(|c| c.cancelled_at.as_deref())
            .unwrap_or_else(|| record.updated_at.as_deref().unwrap_or("unknown"))
            .to_string();
        let kind = AgentTaskAdvance::ProviderExecution;
        if let Some(settled) =
            lifecycle_store.advance_when(&record.run_id, kind, |stored, write| {
                stored.finish_running_provider_executions(
                    write,
                    ProviderExecutionState::Cancelled,
                    &cancelled_at,
                )
            })?
        {
            record = settled;
        }
        crate::controller_scratch::finalize_run_at_explicit_roots(
            &lifecycle_store.data_root(),
            &lifecycle_store.artifact_root(),
            &record.run_id,
        )?;
        return Ok(CancelResolvedOutcome::Cancelled(record));
    }

    if record.state().is_terminal() {
        return Ok(CancelResolvedOutcome::AlreadyTerminal(record));
    }

    // A provider can return in the narrow window before its scheduler persists
    // the aggregate. Its terminal reservation is durable proof that cancelling
    // now would overwrite completed work; leave the run joinable so the late
    // aggregate import is authoritative.
    if successful_provider_execution_is_pending_import(&record) {
        if let Some(deferred) = lifecycle_store.advance_when(
            &record.run_id,
            AgentTaskAdvance::RequestCancellation,
            |stored, write| {
                if !successful_provider_execution_is_pending_import(stored) {
                    return false;
                }
                stored
                    .cancellation_mut(write)
                    .deferred_for_terminal_provider = Some(deferred_cancellation(reason));
                true
            },
        )? {
            return Ok(CancelResolvedOutcome::Cancelled(deferred));
        }
        return settled_during_cancellation(
            lifecycle_store,
            &record.run_id,
            reason,
            provenance.as_ref(),
        );
    }

    // Staging is controller-local work, not a runner child. Persist the request
    // and its owner before asking the daemon to stop it; provider shutdown can
    // take arbitrarily long after the observing CLI has gone away.
    let controller_cancelled = if let Some(controller_job_id) =
        record.lab_staging_controller_job_id().map(str::to_string)
    {
        // The durable fence prevents any later runner submission. Release this
        // per-run lock before the controller can synchronously ask its worker to
        // cancel/reconcile the same run.
        drop(pending_handoff_lock.take());
        let cancellation_reason = reason.unwrap_or("agent-task cancellation requested");
        let request = deferred_cancellation(Some(cancellation_reason));
        let marked = lifecycle_store.advance_when(
            &record.run_id,
            AgentTaskAdvance::RequestCancellation,
            |record, write| {
                if record.state().is_terminal() {
                    return false;
                }
                record.cancellation_mut(write).controller_job = Some(ControllerJobCancellation {
                    controller_job_id: controller_job_id.clone(),
                    phase: ControllerCancellationPhase::Requesting,
                    status: None,
                    request: request.clone(),
                    last_checked_at: None,
                });
                true
            },
        )?;
        let Some(marked) = marked else {
            return settled_during_cancellation(
                lifecycle_store,
                &record.run_id,
                reason,
                provenance.as_ref(),
            );
        };
        record = marked;
        // The controller owns every child admitted during staging, including the
        // final runner job. Never bypass it merely because that child identity
        // was already projected onto the parent.
        let controller_job =
            homeboy_core::daemon::LocalControllerJobClient::connect_existing_job_in_root(
                &controller_job_id,
                lifecycle_store.roots().config(),
            )?
            .cancel(&controller_job_id, cancellation_reason)?;
        let recovery_action = format!("homeboy agent-task cancel {}", record.run_id);
        let controller_job_id = controller_job.id.to_string();
        let controller_job_status = controller_job.status;
        let updated = lifecycle_store.advance_when(
            &record.run_id,
            AgentTaskAdvance::RequestCancellation,
            |record, write| {
                if record.state().is_terminal() {
                    return false;
                }
                let state = record.cancellation_mut(write);
                state.controller_status_error = None;
                state.controller_job = Some(ControllerJobCancellation {
                    controller_job_id: controller_job_id.clone(),
                    phase: if controller_job_status == homeboy_core::api_jobs::JobStatus::Cancelled
                    {
                        ControllerCancellationPhase::Cancelled
                    } else if controller_job_status.is_terminal() {
                        ControllerCancellationPhase::Settled
                    } else {
                        ControllerCancellationPhase::Requested
                    },
                    status: Some(controller_job_status),
                    request: CancellationRequest {
                        recovery_action: Some(recovery_action.clone()),
                        ..request.clone()
                    },
                    last_checked_at: None,
                });
                true
            },
        )?;
        let Some(updated) = updated else {
            return settled_during_cancellation(
                lifecycle_store,
                &record.run_id,
                reason,
                provenance.as_ref(),
            );
        };
        record = updated;
        if !controller_job_status.is_terminal() {
            return Ok(CancelResolvedOutcome::Cancelled(record));
        }
        // A cancelled job stopped everything it owned. A job that settled on its
        // own before handing off to a runner left nothing running either, so the
        // run is settled here; one that handed off defers to that runner job.
        controller_job_status == homeboy_core::api_jobs::JobStatus::Cancelled
            || record.runner_job_id().is_none()
    } else {
        false
    };

    // A queued pre-provider run can already have a local execution-step owner
    // or an accepted runner job. Cancel that owner before settling the record.
    let cancellation = if controller_cancelled {
        LiveCancellationOutcome::NotRunning
    } else if record.state() == RunExecutionState::Running
        || (record.state() == RunExecutionState::Queued
            && (!record.is_runner_backed()
                || (record.runner_id().is_some() && record.runner_job_id().is_some())))
    {
        classify_live_cancellation(lifecycle_store, &record, reason, provenance.as_ref())?
    } else {
        LiveCancellationOutcome::NotRunning
    };
    // A runner cancellation can race with the daemon publishing its terminal
    // result. The daemon outcome is authoritative: project it rather than
    // overwriting completed work with a controller-only cancellation.
    if let LiveCancellationOutcome::RunnerJobCancelled { job, events } = &cancellation {
        if job.status.is_terminal() && job.status != homeboy_core::api_jobs::JobStatus::Cancelled {
            reconcile_runner_job_snapshot_in_store(
                lifecycle_store,
                &mut record,
                &homeboy_core::api_jobs::RunnerJobLogSnapshot {
                    job: *job.clone(),
                    events: events.clone(),
                },
            )?;
            return settled_during_cancellation(
                lifecycle_store,
                &record.run_id,
                reason,
                provenance.as_ref(),
            );
        }
        if !job.status.is_terminal() {
            if let Some(pending) = lifecycle_store.advance_when(
                &record.run_id,
                AgentTaskAdvance::RequestCancellation,
                |stored, write| {
                    if stored.state().is_terminal() {
                        return false;
                    }
                    retain_pending_runner_cancellation(stored, write, job, events, reason);
                    true
                },
            )? {
                return Ok(CancelResolvedOutcome::Cancelled(pending));
            }
            return settled_during_cancellation(
                lifecycle_store,
                &record.run_id,
                reason,
                provenance.as_ref(),
            );
        }
    }
    let runner_id = record.runner_id().map(str::to_string);
    let runner_job_id = record.runner_job_id().map(str::to_string);

    #[cfg(test)]
    AFTER_LIVE_CANCELLATION.with(|slot| {
        if let Some(hook) = slot.take() {
            hook();
        }
    });
    #[cfg(feature = "test-support")]
    homeboy_core::test_support::wait_at_file_gate("HOMEBOY_TEST_CANCEL_COMMIT_GATE")?;
    // The provider can publish its terminal reservation after the initial read
    // above. Make the final decision under the record mutation lock so a late
    // success is either observed here or cancellation wins before it can be
    // imported; never overwrite an already durable success.
    let canonical_provenance =
        canonical_cancellation_provenance_in_store(lifecycle_store, &record.run_id)?;
    let record = lifecycle_store
        .transition_when(&record.run_id, |current, write| {
            // An aggregate or runner projection may have finished after the live
            // cancellation transport returned. Its terminal state is authoritative.
            if current.state().is_terminal() {
                return None;
            }
            let mut prepared = Box::new(current.clone());
            let record = &mut *prepared;
            if successful_provider_execution_is_pending_import(record) {
                record.cancellation_mut(write).deferred_for_terminal_provider = Some(deferred_cancellation(reason));
                return Some(AgentTaskTransition::Advance { kind: AgentTaskAdvance::RequestCancellation, prepared });
            }

            // Only settlement (never a request-only response) can classify a
            // never-launched provider as lost. Operator cancellation keeps its
            // existing semantics.
            let provider_launch_lost = provenance
                .as_ref()
                .is_some_and(|value| value["cause"] == "reconcile")
                && record.state() == RunExecutionState::Queued
                && record.provider_handles().is_empty()
                && record.provider_execution().state == Some(ProviderState::Pending);
            let reason = if provider_launch_lost {
                Some("provider_launch_lost")
            } else {
                reason
            };
            let cancelled_at = now_timestamp();
            let was_stale_running = record.state() == RunExecutionState::Running;
            record.updated_at = Some(cancelled_at.clone());
            settle_run(
                record,
                RunExecutionState::Cancelled,
                ControlPlaneState::Cancelled,
            );

            if provider_launch_lost {
                let phase = record.runner_phase_mut(write);
                phase.retryable = Some(true);
                phase.reconciliation.get_or_insert_with(|| json!({}))["reason"] =
                    json!("provider_launch_lost");
            }
            if was_stale_running {
                record.terminal_evidence_mut(write).cancelled_stale_running = true;
            }
            record.finish_running_provider_executions(
                write,
                ProviderExecutionState::Cancelled,
                &cancelled_at,
            );
            let mut settled = current.cancellation().cloned().unwrap_or_default();
            settled.cancelled_at = Some(cancelled_at.clone());
            settled.reason = Some(reason.unwrap_or("cancel requested").to_string());
            settled.provenance = canonical_provenance.clone().or_else(|| Some(
                cancellation_provenance(reason.unwrap_or("cancel requested"), &cancelled_at, provenance.as_ref())
            ));
            settled.live = None;
            settled.live_unsupported = None;
            match &cancellation {
                LiveCancellationOutcome::Terminated(termination) => {
                    settled.live = Some(termination_evidence(termination));
                }
                LiveCancellationOutcome::RunnerJobCancelled { job, events } => {
                    settled.live = Some(json!({
                            "runner_id": runner_id,
                            "runner_job_id": runner_job_id,
                            "runner_job_status": job.status,
                            (super::runner_job_terminal::RUNNER_JOB_TERMINAL_KEY): RunnerJobTerminal::compact_from_events(events),
                            "cancellation": "runner_job_cancel",
                        }));
                }
                LiveCancellationOutcome::Unsupported(unsupported) => {
                    settled.live_unsupported = Some(json!({
                            "reason": unsupported.reason,
                            (crate::agent_task_lifecycle::run_owner::OWNER_PID_DETAIL): unsupported.owner_pid,
                            "runner_id": unsupported.runner_id,
                            "runner_job_id": unsupported.runner_job_id,
                            "recovery_commands": unsupported.recovery_commands,
                        }));
                }
                LiveCancellationOutcome::RunnerJobNotRunning { evidence } => {
                    settled.live = Some(evidence.clone());
                }
                LiveCancellationOutcome::NotRunning => {}
            }
            Some(AgentTaskTransition::SettleCancellation {
                prepared,
                cancellation: Box::new(settled),
                aggregate: None,
                record_transition: false,
            })
        })?
        .unwrap_or(lifecycle_store.read_record(&record.run_id)?);
    if record.state() == RunExecutionState::Cancelled {
        // Scratch finalization needs both the data and artifact roots of this
        // one store.
        crate::controller_scratch::finalize_run_at_explicit_roots(
            &lifecycle_store.data_root(),
            &lifecycle_store.artifact_root(),
            &record.run_id,
        )?;
        return Ok(CancelResolvedOutcome::Cancelled(record));
    }
    if record.state().is_terminal() {
        // The run was live when this cancellation began; its own terminal
        // result landed before the commit above.
        return settled_during_cancellation(
            lifecycle_store,
            &record.run_id,
            reason,
            provenance.as_ref(),
        );
    }
    Ok(CancelResolvedOutcome::Cancelled(record))
}

pub(super) fn cancellation_provenance(
    reason: &str,
    cancelled_at: &str,
    provenance: Option<&Value>,
) -> Value {
    if let Some(mut provenance) = provenance.cloned() {
        if let Some(object) = provenance.as_object_mut() {
            object
                .entry("timestamp".to_string())
                .or_insert_with(|| json!(cancelled_at));
        }
        return provenance;
    }
    json!({
        "actor": "controller",
        "cause": "operator_requested",
        "reason": reason,
        "timestamp": cancelled_at,
        "recovery_action": "inspect retained diagnostics with: homeboy runs logs <run-id>",
    })
}

/// Classify a run that a runner, controller job or aggregate import settled
/// while cancellation was in flight. A result other than cancellation is the
/// run outcome; the cancellation request is kept beside it as evidence rather
/// than overwriting it or failing the request.
fn settled_during_cancellation(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    reason: Option<&str>,
    provenance: Option<&Value>,
) -> Result<CancelResolvedOutcome> {
    let record = lifecycle_store.read_record(run_id)?;
    if !record.state().is_terminal() || record.state() == RunExecutionState::Cancelled {
        return Ok(CancelResolvedOutcome::Cancelled(record));
    }
    let updated = lifecycle_store.advance_when(
        run_id,
        AgentTaskAdvance::RequestCancellation,
        |stored, write| {
            if !stored.state().is_terminal() || stored.state() == RunExecutionState::Cancelled {
                return false;
            }
            stored
                .cancellation_mut(write)
                .request
                .get_or_insert_with(|| SupersededCancellation {
                    requested_at: now_timestamp(),
                    reason: reason.unwrap_or("cancel requested").to_string(),
                    provenance: provenance.cloned(),
                });
            true
        },
    )?;
    let Some(record) = updated else {
        return Ok(CancelResolvedOutcome::Cancelled(
            lifecycle_store.read_record(run_id)?,
        ));
    };
    Ok(CancelResolvedOutcome::RaceWonByTerminalRunnerResult(record))
}

fn retain_pending_runner_cancellation(
    record: &mut AgentTaskRunRecord,
    write: &SealedWrite,
    job: &homeboy_core::api_jobs::Job,
    events: &[homeboy_core::api_jobs::JobEvent],
    reason: Option<&str>,
) {
    let runner_id = record.runner_id().unwrap_or_default().to_string();
    let runner_job_id = record.runner_job_id().unwrap_or_default().to_string();
    let recovery_action = format!("homeboy runner job cancel {runner_id} {runner_job_id}");
    let now = now_timestamp();
    let state = record.cancellation_mut(write);
    state.runner_pending = Some(RunnerCancellationPending {
        runner_id: runner_id.clone(),
        runner_job_id: runner_job_id.clone(),
        runner_job_status: job.status,
        requested_at: now.clone(),
        reason: reason.unwrap_or("cancel requested").to_string(),
        recovery_action: recovery_action.clone(),
    });
    state.live = Some(json!({
        "runner_id": runner_id,
        "runner_job_id": runner_job_id,
        "runner_job_status": job.status,
        (super::runner_job_terminal::RUNNER_JOB_TERMINAL_KEY): RunnerJobTerminal::compact_from_events(events),
        "cancellation": "runner_job_cancel",
        "recovery_commands": [recovery_action],
    }));
    record.updated_at = Some(now);
}

/// Reconcile an asynchronously cancelled controller-owned staging job. Part of
/// [`super::reconcile_status_in_store`], so the cancel action's bounded convergence
/// window and `agent-task reconcile <run> --apply` converge the durable Cook
/// record after the provider exits; status reads never do (#15718).
///
/// The two side effects at the end — controller-scratch finalization and
/// admission cancellation — are the reason this takes a store. Both are durable
/// writes keyed on the run, and both had ambient forms that resolve their own
/// roots: `finalize_run` opens `paths::homeboy_data()`'s scratch index and
/// `paths::artifact_root()`, and `cancel_admission` opens the ambient runtime
/// root. A read reconciling a record from injected roots would have marked
/// another home's scratch resources finalized and released another home's
/// admission (#7505). This mirrors the cancellation pipeline
/// (`cancel_resolved_run_in_store`), which uses exactly these rooted forms.
///
pub(super) fn reconcile_controller_job_cancellation_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
) -> Result<()> {
    use homeboy_core::api_jobs::JobStatus;

    let Some(request) = record
        .cancellation()
        .and_then(|c| c.controller_job.as_ref())
    else {
        return Ok(());
    };
    if record.state().is_terminal() || request.phase != ControllerCancellationPhase::Requested {
        return Ok(());
    }
    let job_id = &request.controller_job_id;
    let observed = homeboy_core::daemon::LocalControllerJobClient::connect_existing_job_in_root(
        job_id,
        lifecycle_store.roots().config(),
    )
    .and_then(|client| client.status(job_id));
    let revision = record.revision;
    let committed = lifecycle_store.transition_when(&record.run_id, |stored, write| {
        if stored.revision != revision {
            return None;
        }
        let mut prepared = Box::new(stored.clone());
        match &observed {
            Ok(job) if job.status == JobStatus::Cancelled => {
                let now = now_timestamp();
                settle_run(&mut prepared, RunExecutionState::Cancelled, ControlPlaneState::Cancelled);
                prepared.finish_running_provider_executions(write, ProviderExecutionState::Cancelled, &now);
                prepared.updated_at = Some(now.clone());
                let mut cancellation = stored.cancellation().cloned().unwrap_or_default();
                cancellation.cancelled_at = Some(now.clone());
                cancellation.provenance = Some(json!({
                    "actor": "controller",
                    "cause": "controller_job_cancelled",
                    "reason": "controller-owned staging job was cancelled",
                    "timestamp": now,
                    "recovery_action": "inspect retained diagnostics with: homeboy runs logs <run-id>",
                }));
                cancellation.controller_status_error = None;
                cancellation.controller_job = Some(ControllerJobCancellation {
                    phase: ControllerCancellationPhase::Cancelled,
                    status: Some(job.status),
                    last_checked_at: Some(now),
                    ..request.clone()
                });
                Some(AgentTaskTransition::SettleCancellation {
                    prepared,
                    cancellation: Box::new(cancellation),
                    aggregate: None,
                    record_transition: true,
                })
            }
            observed => {
                let cancellation = prepared.cancellation_mut(write);
                match observed {
                    Ok(job) => {
                        cancellation.controller_status_error = None;
                        cancellation.controller_job = Some(ControllerJobCancellation {
                            status: Some(job.status),
                            last_checked_at: Some(now_timestamp()),
                            ..request.clone()
                        });
                    }
                    Err(error) => {
                        cancellation.controller_status_error = Some(ControllerCancellationStatusError {
                            checked_at: now_timestamp(),
                            error: error.message.clone(),
                        });
                    }
                }
                Some(AgentTaskTransition::Advance { kind: AgentTaskAdvance::RequestCancellation, prepared })
            }
        }
    })?;
    if let Some(committed) = committed {
        *record = committed;
        if record.state() == RunExecutionState::Cancelled {
            crate::controller_scratch::finalize_run_at_explicit_roots(
                &lifecycle_store.data_root(),
                &lifecycle_store.artifact_root(),
                &record.run_id,
            )?;
        }
    } else {
        *record = lifecycle_store.read_record(&record.run_id)?;
    }
    Ok(())
}

/// Outcome of attempting live cancellation of a running run's provider process
/// tree. Either Homeboy signalled the tree itself, it can only hand the operator
/// deterministic recovery commands (runner-side / non-Unix host), or the run was
/// not actually running.
enum LiveCancellationOutcome {
    Terminated(homeboy_core::process::ProcessTreeTermination),
    RunnerJobCancelled {
        job: Box<homeboy_core::api_jobs::Job>,
        events: Vec<homeboy_core::api_jobs::JobEvent>,
    },
    Unsupported(UnsupportedLiveCancellation),
    NotRunning,
    RunnerJobNotRunning {
        evidence: serde_json::Value,
    },
}

/// Recovery payload surfaced when Homeboy cannot itself signal the provider
/// process tree (the owner pid lives on a runner host, or no live process is
/// reachable). Carries the recorded identifiers plus copy-pasteable commands so
/// the operator never has to spelunk for child pids.
struct UnsupportedLiveCancellation {
    reason: String,
    owner_pid: Option<u32>,
    runner_id: Option<String>,
    runner_job_id: Option<String>,
    recovery_commands: Vec<String>,
}

#[cfg(test)]
thread_local! {
    static BEFORE_LOCAL_SIGNAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static AFTER_LIVE_CANCELLATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(super) fn install_after_live_cancellation_for_test(hook: impl FnOnce() + 'static) {
    AFTER_LIVE_CANCELLATION.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
pub(super) fn install_before_local_signal_for_test(hook: impl FnOnce() + 'static) {
    BEFORE_LOCAL_SIGNAL.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

fn request_local_cancellation(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    reason: Option<&str>,
    provenance: Option<&Value>,
) -> Result<Option<homeboy_core::process::ProcessTreeTermination>> {
    use super::run_owner::local_cancellable_owner;

    // `advance_when` holds the store lock only for verification and the write.
    // The owner needs that lock to publish its result during the TERM grace period.
    if !cfg!(unix) {
        return Ok(None);
    }
    let request = SupersededCancellation {
        requested_at: now_timestamp(),
        reason: reason.unwrap_or("cancel requested").to_string(),
        provenance: provenance.cloned(),
    };
    let mut verified_owner = None;
    let mut previous_request = None;
    let marked = store.advance_when(
        run_id,
        AgentTaskAdvance::RequestCancellation,
        |stored, write| {
            if stored.state().is_terminal()
                || stored.is_runner_backed()
                || successful_provider_execution_is_pending_import(stored)
            {
                return false;
            }
            verified_owner = local_cancellable_owner(stored);
            if verified_owner.is_none() {
                return false;
            }
            previous_request = stored
                .cancellation_mut(write)
                .request
                .replace(request.clone());
            true
        },
    )?;
    let Some(marked) = marked else {
        return Ok(None);
    };
    #[cfg(test)]
    BEFORE_LOCAL_SIGNAL.with(|slot| {
        if let Some(hook) = slot.take() {
            hook();
        }
    });
    let mut signalled = false;
    // Persisting the request can take long enough for the owner to exit.
    let outcome = match local_cancellable_owner(&marked) {
        Some(owner) if Some(&owner) == verified_owner.as_ref() => {
            homeboy_core::process::terminate_process_tree_with_delivery(
                owner.0,
                homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
                &mut signalled,
            )
            .map(|termination| signalled.then_some(termination))
        }
        _ => Ok(None),
    };
    // Withdraw only our own unsettled request. A result that committed before
    // this write already settled against the operator's recorded intent.
    if !signalled {
        store.advance_when(
            run_id,
            AgentTaskAdvance::RequestCancellation,
            |stored, write| {
                if stored.state().is_terminal()
                    || stored.cancellation().and_then(|c| c.request.as_ref()) != Some(&request)
                {
                    return false;
                }
                stored.cancellation_mut(write).request = previous_request.clone();
                true
            },
        )?;
    }
    outcome
}

fn classify_live_cancellation(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    reason: Option<&str>,
    provenance: Option<&Value>,
) -> Result<LiveCancellationOutcome> {
    let owner_pid = record.owner_pid();

    // Runner-backed run whose provider process tree lives on a different host:
    // its accepted daemon job is authoritative over any controller-local PID.
    // A PID left by the caller can be stale or reused, so it must never be
    // signalled instead of the owning runner job.
    if record.is_runner_backed() {
        let runner_id = record.runner_id().map(str::to_string);
        let runner_job_id = record.runner_job_id().map(str::to_string);
        let runner_removed = runner_id.as_deref().is_some_and(|runner_id| {
            super::runner_continuation::with_runner_continuation(|provider| {
                provider.runner_authority(runner_id) == RunnerAuthority::Removed
            })
        });
        if runner_removed || record.is_locally_reconcilable_after_runner_idle() {
            // Removed authority or authoritative idle evidence for exact
            // zero-work queued residue means no remote job remains to cancel.
            return Ok(LiveCancellationOutcome::NotRunning);
        }
        if let (Some(runner_id), Some(runner_job_id)) =
            (runner_id.as_deref(), runner_job_id.as_deref())
        {
            match cancel_runner_job(runner_id, runner_job_id, &record.run_id) {
                Ok((job, events)) => {
                    return Ok(LiveCancellationOutcome::RunnerJobCancelled {
                        job: Box::new(job),
                        events,
                    });
                }
                Err(error)
                    if matches!(
                        error.details["runner_job_absence"].as_str(),
                        Some("ledger_absent" | "ledger_terminal")
                    ) =>
                {
                    return Ok(LiveCancellationOutcome::RunnerJobNotRunning {
                        evidence: json!({
                            "reason": "runner job proven absent or terminal in durable ledger",
                            "runner_job_absence": error.details["runner_job_absence"],
                            "runner_job_status": error.details.get("runner_job_status"),
                        }),
                    });
                }
                // An accepted Lab handoff has an authoritative remote owner.
                // Leaving it active while only cancelling this projection loses
                // the result, so propagate the failure before mutating the run.
                Err(error) if CookRunState::accepted_lab_handoff(&record) => return Err(error),
                Err(_) => {}
            }
        }
        let mut recovery_commands = Vec::new();
        if let Some(runner) = runner_id.as_deref() {
            if let Some(job) = runner_job_id.as_deref() {
                recovery_commands.push(format!(
                    "homeboy runner exec {runner} -- homeboy agent-task cancel {} # cancel on the owning runner",
                    record.run_id
                ));
                let _ = job;
            }
        }
        if let Some(pid) = owner_pid {
            recovery_commands.extend(homeboy_core::process::process_tree_recovery_commands(pid));
        }
        let reason = if owner_pid.is_some() {
            "provider process tree runs on the owning runner host; signal it there"
        } else {
            "runner-backed run has no controller-local owner pid to signal"
        }
        .to_string();
        return Ok(LiveCancellationOutcome::Unsupported(
            UnsupportedLiveCancellation {
                reason,
                owner_pid,
                runner_id,
                runner_job_id,
                recovery_commands,
            },
        ));
    }

    // Local, live owner process: terminate its tree directly (SIGTERM then
    // SIGKILL escalation handled inside terminate_process_tree).
    if let Some(termination) =
        request_local_cancellation(store, &record.run_id, reason, provenance)?
    {
        return Ok(LiveCancellationOutcome::Terminated(termination));
    }

    // No reachable live process (stale running record, or no recorded pid): the
    // record is being reclaimed. A dead PID is authoritative absence, so do not
    // recommend signals that cannot execute against it.
    if let Some(pid) = owner_pid {
        return Ok(LiveCancellationOutcome::Unsupported(
            UnsupportedLiveCancellation {
                reason: "recorded owner pid is not running on this host".to_string(),
                owner_pid: Some(pid),
                runner_id: None,
                runner_job_id: None,
                recovery_commands: Vec::new(),
            },
        ));
    }

    Ok(LiveCancellationOutcome::NotRunning)
}

/// A Lab gate has its own durable runner job identity, separate from the
/// provider job on the owning attempt. Stop it after the controller worker.
pub(crate) fn stop_owned_gate_jobs(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Vec<String> {
    let mut pending = Vec::new();
    for (job, owner) in record.owned_gate_jobs() {
        let runner = owner.runner_id.as_str();
        let child = owner.child_run_id.as_str();
        if store
            .open_observation_readonly()
            .and_then(|db| db.get_run(child))
            .ok()
            .flatten()
            .is_some_and(|run| {
                run.metadata_json[crate::agent_task_lifecycle::runner_exec::RUNNER_JOB_ID_FIELD]
                    .as_str()
                    == Some(job.as_str())
                    && homeboy_core::observation::RunStatus::from_label(&run.status)
                        .is_some_and(homeboy_core::observation::RunStatus::is_terminal)
            })
        {
            continue;
        }
        match cancel_runner_job(runner, job, child) {
            Ok((job, events)) if job.status.is_terminal() => {
                if let Err(error) = super::project_terminal_runner_result_in_store(
                    store,
                    child,
                    &homeboy_core::api_jobs::RunnerJobLogSnapshot { job, events },
                ) {
                    pending.push(format!(
                        "runner {runner} job stopped, but its status could not be updated: {}",
                        error.message
                    ));
                }
            }
            Err(error)
                if matches!(
                    error.details["runner_job_absence"].as_str(),
                    Some("ledger_absent" | "ledger_terminal")
                ) => {}
            Ok(_) => pending.push(format!("runner {runner} job {job} is still active")),
            Err(error) => pending.push(format!(
                "runner {runner} job {job} could not be confirmed stopped: {}",
                error.message
            )),
        }
    }
    pending
}

fn cancel_runner_job(
    runner_id: &str,
    runner_job_id: &str,
    durable_run_id: &str,
) -> Result<(
    homeboy_core::api_jobs::Job,
    Vec<homeboy_core::api_jobs::JobEvent>,
)> {
    #[cfg(test)]
    if let Some(result) = test_cancel_hook::take(runner_id, runner_job_id, durable_run_id) {
        return result;
    }

    homeboy_core::observation::runs_service::runner_evidence::with_runner_evidence(|p| {
        p.runner_job_cancel_projection(runner_id, runner_job_id, durable_run_id)
    })
}

pub fn cancel(run_id: &str) -> Result<AgentTaskRunRecord> {
    let run_id = sanitize_run_id(run_id);
    let lifecycle_store = AgentTaskLifecycleStore::from_environment()?;
    let refuses_cancellation = |record: &AgentTaskRunRecord| {
        matches!(
            record.state(),
            RunExecutionState::Succeeded
                | RunExecutionState::PartialFailure
                | RunExecutionState::Failed
                | RunExecutionState::Cancelled
        )
    };
    let terminal_error = |record: AgentTaskRunRecord| {
        Error::validation_invalid_argument(
            "run_id",
            format!(
                "agent-task run '{}' is already terminal with state {:?}",
                record.run_id,
                record.state()
            ),
            Some(record.run_id),
            None,
        )
    };
    // Decide from the stored record and commit at its revision, so a terminal
    // result committed after an earlier read is never overwritten (#15718).
    let committed = lifecycle_store.transition_when(&run_id, |current, write| {
        if refuses_cancellation(current) {
            return None;
        }
        let mut record = current.clone();
        let cancellation = cancel_record_with_opaque_provider_handles(&mut record, write);
        Some(AgentTaskTransition::SettleCancellation {
            prepared: Box::new(record),
            cancellation: Box::new(cancellation),
            aggregate: None,
            record_transition: true,
        })
    })?;
    let Some(record) = committed else {
        return Err(terminal_error(lifecycle_store.read_record(&run_id)?));
    };
    crate::controller_scratch::finalize_run(&record.run_id)?;
    Ok(record)
}

fn cancel_record_with_opaque_provider_handles(
    record: &mut AgentTaskRunRecord,
    write: &SealedWrite,
) -> RunCancellation {
    let cancelled_at = now_timestamp();
    record.updated_at = Some(cancelled_at.clone());
    settle_run(
        record,
        RunExecutionState::Cancelled,
        ControlPlaneState::Cancelled,
    );
    for handle in record.provider_handles_mut(write) {
        if !matches!(
            handle.state,
            Some(
                ControlPlaneState::Succeeded
                    | ControlPlaneState::Failed
                    | ControlPlaneState::Cancelled
            )
        ) {
            handle.state = Some(ControlPlaneState::Cancelled);
        }
    }
    record.finish_running_provider_executions(
        write,
        ProviderExecutionState::Cancelled,
        &cancelled_at,
    );
    RunCancellation {
        requested_at: Some(cancelled_at.clone()),
        provenance: Some(json!({
            "actor": "controller",
            "cause": "opaque_provider_cancellation",
            "reason": "provider cancellation requested before provider execution completed",
            "timestamp": cancelled_at,
            "recovery_action": "inspect retained diagnostics with: homeboy runs logs <run-id>",
        })),
        note: Some(
            "provider-specific cancellation is delegated through opaque provider handles".into(),
        ),
        ..record.cancellation().cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {

    fn test_lifecycle_store() -> crate::agent_task_lifecycle::AgentTaskLifecycleStore {
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .expect("lifecycle store")
    }
    use super::*;

    struct CancellationChild(std::process::Child);

    impl CancellationChild {
        fn spawn() -> Self {
            Self(
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .unwrap(),
            )
        }
    }

    impl Drop for CancellationChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn queued_step_owner(
        store: &AgentTaskLifecycleStore,
        id: &str,
        pid: u32,
    ) -> AgentTaskRunRecord {
        let identity = homeboy_core::process::process_start_identity(pid)
            .unwrap()
            .expect("live owner start identity");
        submit_plan(&AgentTaskPlan::new(id, Vec::new()), Some(id)).unwrap();
        let mut record = store.read_record(id).unwrap();
        record.set_current_execution_intent_for_test("intent");
        record
            .execution_custody_mut(&crate::agent_task_lifecycle::SealedWrite::for_test())
            .step = Some(ExecutionStepProcess {
            pid,
            process_start_identity: Some(identity),
            job_id: Some("step-job".into()),
            intent_id: "intent".into(),
        });
        store.write_record(&record).unwrap();
        store.read_record(id).unwrap()
    }

    #[test]
    fn cancellation_terminates_queued_pre_provider_step_owner() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let child = CancellationChild::spawn();
            let id = "queued-step-owner";
            let record = queued_step_owner(&store, id, child.0.id());
            assert!(record.run_owner(super::RunOwnerRole::Runner).is_none());
            let cancelled = cancel_run_in_store(&store, id, None).unwrap();
            assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
            assert_eq!(
                homeboy_core::process::process_identity_state(child.0.id(), None),
                homeboy_core::process::ProcessIdentityState::Dead,
                "owner was terminated and reaped"
            );
        });
    }

    #[test]
    fn cancellation_does_not_signal_unverified_step_owner() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let mut child = CancellationChild::spawn();
            for invalid in [
                "intent",
                "identity",
                "missing_identity",
                "unverifiable",
                "runner",
            ] {
                let id = format!("unverified-step-owner-{invalid}");
                queued_step_owner(&store, &id, child.0.id());
                super::rewrite_record_for_test(&id, |record| {
                    let owner =
                        record
                            .execution_custody_mut(
                                &crate::agent_task_lifecycle::SealedWrite::for_test(),
                            )
                            .step
                            .as_mut()
                            .unwrap();
                    match invalid {
                        "intent" => owner.intent_id = "other-intent".into(),
                        "identity" => {
                            owner.process_start_identity =
                                Some(homeboy_core::process::ProcessStartIdentity::Linux {
                                    starttime_ticks: 0,
                                });
                        }
                        "missing_identity" => owner.process_start_identity = None,
                        "unverifiable" => owner.pid = u32::MAX,
                        // A runner without start evidence must not fall back to
                        // the otherwise valid step owner or signal the runner.
                        "runner" => record.set_runner_pid_for_test(child.0.id()),
                        _ => unreachable!(),
                    }
                })
                .unwrap();
                let cancelled = cancel_run_in_store(&store, &id, None).unwrap();
                assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "{invalid} owner was signalled"
                );
            }
        });
    }

    #[test]
    fn cancellation_does_not_signal_self_pid_owner() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = test_lifecycle_store();
            for runner in [false, true] {
                let id = format!("self-pid-owner-{runner}");
                let record = queued_step_owner(&store, &id, std::process::id());
                if runner {
                    store
                        .rewrite_record_for_test(&id, |stored| {
                            stored.set_run_owner_for_test(super::super::StoredRunOwner::for_test(
                                super::super::RunOwnerRole::Runner,
                                std::process::id(),
                                record
                                    .execution_step_process()
                                    .unwrap()
                                    .process_start_identity
                                    .clone(),
                            ));
                        })
                        .unwrap();
                }
                let cancelled = cancel_run_in_store(&store, &id, None).unwrap();
                assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
            }
        });
    }

    #[test]
    fn cancellation_fence_rejects_a_cook_index_published_after_cancellation() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-index-switch-during-cancel";
            record_detached_cook_handoff_parent_in_store(&test_lifecycle_store(), cook_id)
                .expect("persist handoff parent");
            let attempt_id = "cook-index-switch-during-cancel-attempt-1";
            let plan = AgentTaskPlan::new("index-switch-attempt", Vec::new());
            submit_plan(&plan, Some(attempt_id)).expect("persist attempt");
            let cancelled = cancel_run(cook_id, None).expect("cancel detached Cook parent");

            assert_eq!(cancelled.run_id, cook_id);
            assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
            let error =
                record_cook_attempt_in_store(&test_lifecycle_store(), cook_id, 1, attempt_id)
                    .expect_err("cancelled handoff fence rejects late Cook index publication");
            assert_eq!(
                error.code,
                homeboy_core::ErrorCode::ValidationInvalidArgument
            );
            assert!(
                !cook_index_exists_in_store(&test_lifecycle_store(), cook_id)
                    .expect("inspect absent Cook index")
            );
        });
    }

    /// Cancelling a Cook mission (as `workflow cancel` does for each fanout
    /// child) stops future work but keeps an existing candidate recoverable
    /// and regate-admissible (#19523).
    #[test]
    fn mission_cancel_preserves_candidate_and_keeps_regate_admissible() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let cook = "preserve-candidate";
            for (attempt, id, state) in [
                (
                    1,
                    "preserve-candidate-attempt-1",
                    RunExecutionState::CandidateRecoverable,
                ),
                (2, "preserve-candidate-attempt-2", RunExecutionState::Failed),
            ] {
                submit_plan(&AgentTaskPlan::new(id, Vec::new()), Some(id)).unwrap();
                record_cook_attempt_in_store(&store, cook, attempt, id).unwrap();
                store
                    .rewrite_record_for_test(id, |record| {
                        set_run_state(record, state);
                        record.set_cook_id_for_test(cook);
                        record.metadata_for_test()["candidate_evidence"] = json!("preserved");
                        true
                    })
                    .unwrap();
            }
            cancel_run_in_store(&store, cook, Some("workflow Cook step cancelled")).unwrap();

            let candidate = store.read_record("preserve-candidate-attempt-1").unwrap();
            assert_eq!(candidate.state(), RunExecutionState::CandidateRecoverable);
            assert_eq!(candidate.metadata()["candidate_evidence"], "preserved");
            let fence = cook_cancellation_fence(&store, &candidate).expect("index fence");
            assert_eq!(fence["reason"], "workflow Cook step cancelled");
            let state = CookRunState::of(&candidate).with_cook_index_fence(true);
            assert!(state.recoverable && state.allows_regate());
            let projection =
                crate::orchestration::project_record(&candidate, None, Some(&fence)).unwrap();
            assert_eq!(
                projection.state,
                homeboy_control_plane_contract::ControlPlaneState::CandidateRecoverable
            );
            // The cancel result names each preserved candidate and its command.
            assert_eq!(
                preserved_cook_candidates_in_store(&store, cook),
                vec![
                    homeboy_control_plane_contract::ControlPlanePreservedCandidate {
                        run_id: "preserve-candidate-attempt-1".into(),
                        state: "candidate_recoverable".into(),
                        recover_command:
                            "homeboy agent-task recover preserve-candidate-attempt-1 --regate"
                                .into(),
                        retire_command: Some(
                            "homeboy agent-task cancel preserve-candidate-attempt-1".into()
                        ),
                    }
                ]
            );
            // Future work stays closed: no new attempt and no attention.
            let failed = store.read_record("preserve-candidate-attempt-2").unwrap();
            assert!(!CookRunState::of(&failed)
                .with_cook_index_fence(true)
                .allows(homeboy_control_plane_contract::ControlPlaneAction::Recover));
            // The fence read answers while a lifecycle writer holds the
            // store lock: read-only callers such as `status` never queue
            // behind writers for it.
            let (held, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
            let writer = {
                let store = store.clone();
                std::thread::spawn(move || {
                    store
                        .with_store_lock(|| {
                            held.0.send(()).unwrap();
                            let _ = release.1.recv_timeout(std::time::Duration::from_secs(5));
                            Ok(())
                        })
                        .unwrap();
                })
            };
            held.1.recv().unwrap();
            let started = std::time::Instant::now();
            assert!(crate::agent_task_service::ensure_cook_attempt_admitted(&store, cook).is_err());
            assert!(started.elapsed() < std::time::Duration::from_secs(2));
            release.0.send(()).unwrap();
            writer.join().unwrap();
            assert!(!claim_cook_terminal_notification_in_store(&store, cook, "test").unwrap());
        });
    }

    #[test]
    fn exact_candidate_cancel_retires_instead_of_returning_terminal_error() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = test_lifecycle_store();
            let id = "exact-retirable-candidate";
            submit_plan(&AgentTaskPlan::new(id, Vec::new()), Some(id)).unwrap();
            store
                .mutate_record(id, |record| {
                    set_run_state(record, RunExecutionState::CandidateRecoverable);
                    true
                })
                .unwrap();
            let cancelled = cancel_run_in_store(&store, id, Some("superseded")).unwrap();
            assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
        });
    }

    #[test]
    fn cancellation_fence_preserves_candidate_evidence_and_rejects_retry_materialization() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-cancellation-fence";
            let first_run_id = "cook-cancellation-fence-attempt-1";
            let second_run_id = "cook-cancellation-fence-attempt-2";
            let plan = AgentTaskPlan::new("cancellation-fence", Vec::new());
            submit_plan(&plan, Some(first_run_id)).expect("submit first attempt");
            record_cook_attempt_in_store(&test_lifecycle_store(), cook_id, 1, first_run_id)
                .expect("index first attempt");
            test_lifecycle_store()
                .update_cook_index(cook_id, |index| {
                    index.latest_substantive_candidate =
                        Some(AgentTaskCookLatestSubstantiveCandidate {
                            schema: "test".to_string(),
                            run_id: first_run_id.to_string(),
                            attempt: 1,
                            task_id: "task".to_string(),
                            candidate: crate::agent_task::AgentTaskCandidate {
                                excluded_dependency_paths: 0,
                                base_sha: "base".into(),
                                candidate_sha: "candidate".into(),
                                tree_sha: "tree".into(),
                            },
                            integrity: json!({}),
                            promotion_provenance: None,
                            destination_provenance: None,
                            recorded_at: now_timestamp(),
                        });
                    true
                })
                .expect("persist retained candidate");

            cancel_run(cook_id, Some("operator cancellation")).expect("cancel Cook mission");
            submit_plan(&plan, Some(second_run_id)).expect("submit raced retry");
            let error =
                record_cook_attempt_in_store(&test_lifecycle_store(), cook_id, 2, second_run_id)
                    .expect_err("cancelled mission rejects retry materialization");

            assert_eq!(
                error.code,
                homeboy_core::ErrorCode::ValidationInvalidArgument
            );
            let index = cook_index_in_store(&test_lifecycle_store(), cook_id).expect("Cook index");
            assert_eq!(
                index.cancellation_fence.as_ref().unwrap()["state"],
                "cancelled"
            );
            assert_eq!(
                index.latest_substantive_candidate.as_ref().unwrap().run_id,
                first_run_id,
                "cancellation retains earlier candidate evidence"
            );
        });
    }

    #[test]
    fn cancellation_between_reservation_and_submission_cancels_the_reachable_child() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-reservation-switch-during-cancel";
            let attempt_id = "cook-reservation-switch-during-cancel-attempt-1";
            record_detached_cook_handoff_parent_in_store(&test_lifecycle_store(), cook_id)
                .expect("persist handoff parent");
            reserve_detached_cook_handoff_materialization_in_store(
                &test_lifecycle_store(),
                cook_id,
                attempt_id,
            )
            .expect("reserve materializing attempt");
            cancel_run(cook_id, None).expect("cancel handoff before child submission");
            let plan = AgentTaskPlan::new("reserved-index-switch-attempt", Vec::new());
            submit_plan(&plan, Some(attempt_id)).expect("persist attempt");

            record_cook_attempt_in_store(&test_lifecycle_store(), cook_id, 1, attempt_id)
                .expect("reserved child remains publishable after cancellation");
            assert!(
                cancel_reserved_detached_cook_handoff_attempt_if_cancelled_in_store(
                    &test_lifecycle_store(),
                    cook_id
                )
                .expect("cancel submitted reserved child"),
                "the reservation reaches the child that was not present during parent cancellation"
            );
            assert!(cook_index_exists_in_store(&test_lifecycle_store(), cook_id)
                .expect("inspect durable Cook index"));
            assert_eq!(
                exact_record(attempt_id)
                    .expect("read durable child outcome")
                    .state(),
                RunExecutionState::Cancelled
            );
            assert!(
                !cancel_reserved_detached_cook_handoff_attempt_if_cancelled_in_store(
                    &test_lifecycle_store(),
                    cook_id
                )
                .expect("replaying queued-child cancellation"),
                "a replayed cancellation is a no-op after the queued child terminalizes"
            );
        });
    }

    #[test]
    fn cancellation_during_index_publication_preserves_a_terminal_child() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-terminal-index-publication-race";
            let attempt_id = "cook-terminal-index-publication-race-attempt-1";
            record_detached_cook_handoff_parent_in_store(&test_lifecycle_store(), cook_id)
                .expect("persist handoff parent");
            reserve_detached_cook_handoff_materialization_in_store(
                &test_lifecycle_store(),
                cook_id,
                attempt_id,
            )
            .expect("reserve materializing attempt");
            submit_plan(
                &AgentTaskPlan::new("terminal-index-publication-race-attempt", Vec::new()),
                Some(attempt_id),
            )
            .expect("persist attempt");
            test_lifecycle_store()
                .mutate_record(attempt_id, |record| {
                    set_run_state(record, RunExecutionState::Succeeded);
                    true
                })
                .expect("terminalize attempt before index publication");

            install_after_initial_cancellation_for_test(move || {
                record_cook_attempt_in_store(&test_lifecycle_store(), cook_id, 1, attempt_id)
                    .expect("publish terminal reserved child during cancellation");
            });
            let cancelled = cancel_run(cook_id, None)
                .expect("Cook cancellation converges after terminal index publication");

            assert_eq!(cancelled.run_id, attempt_id);
            assert_eq!(cancelled.state(), RunExecutionState::Succeeded);
            assert!(cook_index_exists_in_store(&test_lifecycle_store(), cook_id)
                .expect("inspect durable Cook index"));
        });
    }

    #[test]
    fn cook_alias_cancel_only_swallows_the_already_terminal_error_after_a_race() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let store = test_lifecycle_store();
            for persistence_error in [false, true] {
                let cook_id = format!("cook-alias-terminal-race-{persistence_error}");
                let attempt_id = format!("{cook_id}-attempt-1");
                submit_plan(
                    &AgentTaskPlan::new("terminal-race-attempt", Vec::new()),
                    Some(&attempt_id),
                )
                .expect("persist attempt");
                record_cook_attempt_in_store(&store, &cook_id, 1, &attempt_id)
                    .expect("index attempt");
                let attempt_id_for_hook = attempt_id.clone();
                install_before_resolved_cancellation_for_test(move || {
                    test_lifecycle_store()
                        .mutate_record(&attempt_id_for_hook, |record| {
                            set_run_state(record, RunExecutionState::Succeeded);
                            true
                        })
                        .expect("attempt finishes after alias resolve");
                });
                if persistence_error {
                    install_resolved_cancel_error_for_test(Error::internal_unexpected(
                        "injected persistence failure",
                    ));
                }

                let result = cancel_run(&cook_id, None);
                if persistence_error {
                    let error = result.expect_err("unrelated error is preserved");
                    assert_eq!(error.code, ErrorCode::InternalUnexpected);
                    assert!(error.message.contains("injected persistence failure"));
                    assert!(!is_already_terminal_cancel_error(&error));
                } else {
                    let record = result.expect("alias accepts a just-finished attempt");
                    assert_eq!(record.run_id, attempt_id);
                    assert_eq!(record.state(), RunExecutionState::Succeeded);
                }
            }
        });
    }

    #[test]
    fn repeated_cook_alias_cancellation_preserves_terminal_indexed_attempts() {
        homeboy_core::test_support::with_isolated_home(|_| {
            for (suffix, terminal_state) in [
                ("succeeded", RunExecutionState::Succeeded),
                ("failed", RunExecutionState::Failed),
            ] {
                let cook_id = format!("cook-terminal-reservation-{suffix}");
                let attempt_id = format!("{cook_id}-attempt-1");
                record_detached_cook_handoff_parent_in_store(&test_lifecycle_store(), &cook_id)
                    .expect("persist handoff parent");
                reserve_detached_cook_handoff_materialization_in_store(
                    &test_lifecycle_store(),
                    &cook_id,
                    &attempt_id,
                )
                .expect("reserve materializing attempt");
                submit_plan(
                    &AgentTaskPlan::new(format!("{suffix}-attempt"), Vec::new()),
                    Some(&attempt_id),
                )
                .expect("persist attempt");
                test_lifecycle_store()
                    .mutate_record(&attempt_id, |record| {
                        set_run_state(record, terminal_state.clone());
                        true
                    })
                    .expect("terminalize reserved child");
                record_cook_attempt_in_store(&test_lifecycle_store(), &cook_id, 1, &attempt_id)
                    .expect("publish terminal child as the Cook alias");

                for _ in 0..2 {
                    let resolved = cancel_run(&cook_id, None)
                        .expect("cancelling a Cook alias with a terminal child is idempotent");
                    assert_eq!(resolved.run_id, attempt_id);
                    assert_eq!(resolved.state(), terminal_state);
                }
                assert_eq!(
                    exact_record(&attempt_id)
                        .expect("read terminal child")
                        .state(),
                    terminal_state,
                    "parent cancellation must preserve the terminal child"
                );
                for error in [
                    cancel_run(&attempt_id, None).expect_err("direct run ID stays strict"),
                    cancel_exact_run_in_store(&test_lifecycle_store(), &attempt_id, None, None)
                        .expect_err("exact cancellation stays strict"),
                ] {
                    assert!(is_already_terminal_cancel_error(&error));
                    assert_eq!(error.details["field"], ALREADY_TERMINAL_FIELD);
                }
            }
        });
    }

    #[test]
    fn cancellation_never_signals_a_pid_with_a_mismatched_start_identity() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-pid-reuse-safety";
            record_detached_cook_handoff_parent_in_store(&test_lifecycle_store(), cook_id)
                .expect("persist handoff parent");
            let mut child = std::process::Command::new("sh")
                .args(["-c", "sleep 30"])
                .spawn()
                .expect("spawn child");
            let identity = homeboy_core::process::process_start_identity(child.id())
                .expect("inspect child identity")
                .expect("child identity is present");
            record_detached_cook_handoff_child_in_store(
                &test_lifecycle_store(),
                cook_id,
                child.id(),
                identity,
            )
            .expect("persist child identity");
            test_lifecycle_store()
                .rewrite_record_for_test(cook_id, |record| {
                    record
                        .detached_handoff_for_test()
                        .child
                        .as_mut()
                        .unwrap()
                        .start_identity =
                        Some(homeboy_core::process::ProcessStartIdentity::Linux {
                            starttime_ticks: 0,
                        });
                })
                .expect("replace identity with a mismatched fixture");

            assert!(cancel_run(cook_id, None).is_err());
            assert_eq!(
                homeboy_core::process::process_identity_state(child.id(), None),
                homeboy_core::process::ProcessIdentityState::Live,
                "a mismatched persisted identity must not signal the live PID"
            );
            let _ = homeboy_core::process::terminate_process_tree(
                child.id(),
                homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
            );
            let _ = child.wait();
        });
    }

    #[test]
    fn cancelled_pre_spawn_fence_blocks_an_unattached_child_before_materialization() {
        homeboy_core::test_support::with_isolated_home(|_| {
            let cook_id = "cook-launcher-died-before-child-attachment";
            record_detached_cook_handoff_parent_in_store(&test_lifecycle_store(), cook_id)
                .expect("persist pre-spawn parent");
            cancel_run(cook_id, None).expect("cancel parent after launcher loss");

            assert!(require_detached_cook_handoff_fence_open_in_store(
                &test_lifecycle_store(),
                cook_id
            )
            .is_err());
            assert!(
                !cook_index_exists_in_store(&test_lifecycle_store(), cook_id)
                    .expect("inspect absent Cook index")
            );
            assert!(
                !run_record_exists(&cook_attempt_run_id(cook_id, 1))
                    .expect("inspect absent materialized attempt"),
                "an unattached child must observe the durable fence before it can materialize"
            );
        });
    }

    #[test]
    fn rooted_exact_cancellation_terminalizes_a_running_reserved_child() {
        let left_context = homeboy_core::test_support::HermeticTestContext::new();
        let left = AgentTaskLifecycleStore::new(left_context.path_roots());
        let run_id = "same-running-reserved-child";

        {
            let store = &left;
            store
                .submit_plan_with_runtime_admission(
                    &AgentTaskPlan::new("running-reserved-child", Vec::new()),
                    run_id,
                    |_| Ok(json!({})),
                )
                .expect("submit child");
            store
                .mutate_record(run_id, |record| {
                    set_run_state(record, RunExecutionState::Running);
                    true
                })
                .expect("mark child running");
        }

        cancel_exact_run_in_store(&left, run_id, Some("parent cancelled"), None)
            .expect("cancel running child in selected root");

        assert_eq!(
            left.read_record(run_id).expect("read left child").state(),
            RunExecutionState::Cancelled
        );
    }

    #[test]
    fn rooted_exact_cancellation_preserves_success_pending_aggregate_import() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let run_id = "rooted-success-pending-import";
        store
            .submit_plan_with_runtime_admission(
                &AgentTaskPlan::new("success-pending-import", Vec::new()),
                run_id,
                |_| Ok(json!({})),
            )
            .unwrap();
        store
            .mutate_record(run_id, |record| {
                set_run_state(record, RunExecutionState::Running);
                true
            })
            .unwrap();
        store
            .rewrite_record_for_test(run_id, |record| {
                record.set_provider_execution_for_test(ProviderExecutionState::Succeeded)
            })
            .unwrap();

        let record = cancel_exact_run_in_store(&store, run_id, Some("parent cancelled"), None)
            .expect("defer cancellation for successful provider");

        assert_eq!(record.state(), RunExecutionState::Running);
        assert_eq!(
            record
                .cancellation()
                .unwrap()
                .deferred_for_terminal_provider
                .as_ref()
                .unwrap()
                .reason,
            "parent cancelled"
        );
    }
}

#[cfg(test)]
pub(super) mod test_cancel_hook {
    use super::*;
    use std::cell::RefCell;

    type CancelHook = Box<
        dyn FnMut(
            &str,
            &str,
            &str,
        ) -> Result<(
            homeboy_core::api_jobs::Job,
            Vec<homeboy_core::api_jobs::JobEvent>,
        )>,
    >;

    thread_local! {
        static HOOK: RefCell<Option<CancelHook>> = const { RefCell::new(None) };
    }

    pub(in super::super) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            HOOK.with(|cell| *cell.borrow_mut() = None);
        }
    }

    pub(in super::super) fn install(hook: CancelHook) -> Guard {
        HOOK.with(|cell| *cell.borrow_mut() = Some(hook));
        Guard
    }

    pub(super) fn take(
        runner_id: &str,
        runner_job_id: &str,
        durable_run_id: &str,
    ) -> Option<
        Result<(
            homeboy_core::api_jobs::Job,
            Vec<homeboy_core::api_jobs::JobEvent>,
        )>,
    > {
        HOOK.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .map(|hook| hook(runner_id, runner_job_id, durable_run_id))
        })
    }
}
