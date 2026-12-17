//! Lab-runner handoff reconciliation.
//!
//! The volatile heart of the durable-run control plane: expiring unaccepted
//! runner handoffs, terminalizing lost accepted lab jobs, and the
//! handoff/candidate follow-up predicates. Fleet liveness is owned by
//! `agent_task_service::reconcile::reconcile_stale_active_runs`.
//! Extracted from the high-churn `lifecycle_ops` god file to isolate this
//! reconciliation state machine into a named, testable seam.

use super::*;

pub(crate) fn has_expired_pending_runner_submission_intent(
    record: &AgentTaskRunRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    matches!(
        record.state(),
        RunExecutionState::Queued | RunExecutionState::Running
    ) && record.runner_job_id().is_none()
        && record.lab_handoff().is_some_and(|handoff| {
            handoff.is_valid()
                && handoff.state == AgentTaskLabHandoffState::Pending
                && handoff
                    .acceptance_deadline_at
                    .as_deref()
                    .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                    .is_some_and(|deadline| deadline <= now)
        })
}

/// Bind a direct-daemon job whose accepted response was lost after the daemon
/// admitted it. Direct Lab admission records the reservation before `/exec`,
/// and the daemon indexes active jobs by the durable run id, so this lookup
/// recovers only that exact admitted handoff without submitting replacement
/// work.
pub(crate) fn recover_reserved_lab_runner_job_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    let run_id = sanitize_run_id(run_id);
    let record = lifecycle_store.read_record(&run_id)?;
    if record.runner_job_id().is_some() || !record.has_planned_runner_execution() {
        return Ok(false);
    }
    let Some(runner_id) = record.runner_id().map(str::to_string) else {
        return Ok(false);
    };
    if record
        .daemon_run_owner(RunOwnerRole::LabAdmission)
        .and_then(|job| job.scope.as_deref())
        != Some(runner_id.as_str())
    {
        return Ok(false);
    }
    let Some(runner_job_id) = super::runner_continuation::with_runner_continuation(|provider| {
        provider.runner_job_id_for_durable_run(&runner_id, &run_id)
    })
    .ok()
    .flatten() else {
        return Ok(false);
    };
    let remote_workspace = record
        .metadata
        .get("remote_workspace")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let remote_command = record
        .metadata
        .get("remote_command")
        .cloned()
        .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
        .unwrap_or_default();
    record_detached_lab_run_in_store(
        lifecycle_store,
        DetachedLabRunRecord {
            run_id: &run_id,
            runner_id: &runner_id,
            runner_job_id: &runner_job_id,
            remote_workspace,
            remote_command: &remote_command,
        },
    )?;
    Ok(true)
}

/// Whether the controller has durably transferred this run to a specific
/// runner daemon job. Once this is true, controller transport errors are not
/// pre-acceptance failures: the stored runner identity is the reconciliation
/// boundary for the eventual authoritative result.
pub fn has_accepted_runner_handoff(run_id: &str) -> Result<bool> {
    let record = store::read_record(&sanitize_run_id(run_id))?;
    Ok(crate::agent_task_lifecycle::CookRunState::accepted_lab_handoff(&record))
}

/// Whether a failed Lab handoff may be dispatched again in place: the run is
/// still live, no runner accepted a job, and no provider progress exists.
/// Queued work waits through transient substrate refusals only while this
/// holds (#17765).
pub fn preacceptance_retry_safe(run_id: &str) -> Result<bool> {
    let record = store::read_record(&sanitize_run_id(run_id))?;
    Ok(!record.state().is_terminal()
        && !crate::agent_task_lifecycle::CookRunState::accepted_lab_handoff(&record)
        && !record.has_recorded_provider_progress())
}

/// Whether a run already carries durable provider-execution progress, so a
/// later transport/handoff error must preserve its candidate instead of
/// terminalizing it as a pre-execution failure (#9377). Returns `false` when no
/// record exists yet (a genuine pre-execution failure).
pub fn has_recorded_provider_progress(run_id: &str) -> Result<bool> {
    match store::read_record(&sanitize_run_id(run_id)) {
        Ok(record) => Ok(record.has_recorded_provider_progress()),
        Err(_) => Ok(false),
    }
}

/// `run_owes_candidate_follow_up` against an explicitly injected root.
///
/// The caller decides whether to leave a run alive for follow-up from this
/// answer, so it has to read the same installation the run was recorded in.
pub fn run_owes_candidate_follow_up_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    match lifecycle_store.read_record(&sanitize_run_id(run_id)) {
        Ok(record) => Ok(record.metadata.get("transport_follow_up_failure").is_some()
            || record
                .metadata
                .get("candidate_preserved")
                .and_then(Value::as_bool)
                == Some(true)
            || record
                .metadata
                .pointer("/artifact_projection/status")
                .and_then(Value::as_str)
                .is_some_and(|status| matches!(status, "pending" | "failed"))),
        Err(_) => Ok(false),
    }
}

/// The store-rooted counterpart of [`expire_unaccepted_lab_handoff`].
///
/// Expiry and acceptance race for the same run, and only one may win. The
/// cancellation operation owns the store-rooted handoff lock across its final
/// acceptance lookup, cancellation fence, and terminal write, so a submission
/// cannot be admitted between those decisions. The initial lookup here is only
/// an optimization; cancellation repeats it under that shared lock.
pub(crate) fn expire_unaccepted_lab_handoff_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Result<bool> {
    let record = lifecycle_store.read_record(run_id)?;
    if !has_expired_pending_runner_submission_intent(&record, chrono::Utc::now()) {
        return Ok(false);
    }

    let mut record =
        cancel_run_in_store(lifecycle_store, run_id, Some(EXPIRED_LAB_HANDOFF_REASON))?;
    if record.state() != RunExecutionState::Cancelled {
        return Ok(false);
    }
    let expired_at = now_timestamp();
    let record_run_id = record.run_id.clone();
    let runner_id = record.runner_id().unwrap_or_default().to_string();
    let metadata = record.ensure_metadata_object();
    metadata.insert("phase".to_string(), json!("handoff_rejected"));
    metadata.insert(
        "phase_activity".to_string(),
        json!("runner handoff acceptance deadline expired before runner acceptance"),
    );
    metadata.insert(METADATA_KEY_RETRYABLE.to_string(), json!(true));
    metadata.insert(
        "managed_recovery".to_string(),
        json!({
            "action": "agent_task_retry",
            "command": format!("homeboy agent-task retry {record_run_id} --run"),
            "reason": EXPIRED_LAB_HANDOFF_REASON,
        }),
    );
    metadata.insert(
        "runner_execution_record".to_string(),
        serde_json::to_value(
            homeboy_core::runner_execution_envelope::RunnerExecutionRecord::terminal(
                &record_run_id,
                runner_id,
                "daemon",
                1,
            ),
        )
        .unwrap_or(Value::Null),
    );
    // Fenced at the revision the cancellation committed, so nothing written
    // after it is replaced by this annotation (#15718).
    lifecycle_store.advance_record(
        &mut record,
        AgentTaskAdvance::ExpireLabHandoff,
        |record, write| {
            if let Some(expired) = record
                .lab_handoff()
                .map(|handoff| handoff.expired(expired_at))
            {
                record.set_lab_handoff(write, Some(expired));
            }
            Ok(())
        },
    )?;
    Ok(true)
}

/// Project the runner daemon's view of an accepted job back onto the durable
/// record below explicitly injected lifecycle roots.
///
/// There is deliberately no ambient wrapper. Both outcomes this dispatches to
/// write: the snapshot branch commits a binding, a live-progress update, or a
/// terminal aggregate, and the confirmed-absence branch replaces the record
/// with a terminal pre-execution failure. Status convergence and the stale
/// run sweep already hold the store whose record they are reconciling.
/// An ambient form would exist only to let a rooted status decide
/// liveness against one installation's record and commit the result into
/// another's (#7505).
///
/// The runner transport itself stays process-global: `with_runner_continuation`
/// resolves a configured provider registry, which is trust material and a
/// subprocess contract, not a lifecycle root.
pub(crate) fn reconcile_runner_job_state_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    persist_disconnect: bool,
) -> Result<()> {
    if record.state().is_terminal()
        || !crate::agent_task_lifecycle::CookRunState::accepted_lab_handoff(record)
    {
        return Ok(());
    }
    let (Some(runner_id), Some(job_id)) = (
        record.runner_id().map(str::to_string),
        record.runner_job_id().map(str::to_string),
    ) else {
        return Ok(());
    };
    if observe_terminal_runner_record_in_store(lifecycle_store, record, true)? {
        return Ok(());
    }
    let (evidence, disconnected) = read_in_flight_runner_job(&runner_id, &job_id);
    match evidence {
        super::runner_continuation::RunnerJobReconciliation::Snapshot(snapshot) => {
            reconcile_runner_job_snapshot_in_store(lifecycle_store, record, &snapshot)
        }
        super::runner_continuation::RunnerJobReconciliation::LedgerAbsent(error) => {
            let evidence = error.details.clone();
            if cook_cancellation_fence(lifecycle_store, record).is_some() {
                project_ledger_terminal_in_store(
                    lifecycle_store,
                    record,
                    RunExecutionState::Cancelled,
                    &evidence,
                )?;
            } else {
                terminalize_lost_accepted_lab_job_in_store(lifecycle_store, record, 1)?;
            }
            *record = lifecycle_store
                .mutate_record(&record.run_id, |stored| {
                    stored.ensure_metadata_object().insert(
                        "reconciliation".into(),
                        json!({"reason": "runner_job_absent", "evidence": evidence}),
                    );
                    true
                })?
                .expect("reconciliation annotation");
            Ok(())
        }
        super::runner_continuation::RunnerJobReconciliation::LedgerTerminal(status, error) => {
            let state = if cook_cancellation_fence(lifecycle_store, record).is_some() {
                RunExecutionState::Cancelled
            } else {
                match status {
                    homeboy_core::api_jobs::JobStatus::Succeeded => RunExecutionState::Succeeded,
                    homeboy_core::api_jobs::JobStatus::Cancelled => RunExecutionState::Cancelled,
                    _ => RunExecutionState::Failed,
                }
            };
            project_ledger_terminal_in_store(lifecycle_store, record, state, &error.details)
        }
        super::runner_continuation::RunnerJobReconciliation::UnconfirmedAbsence => {
            if disconnected && !persist_disconnect {
                record.annotate_runner_disconnected();
            } else if disconnected {
                if let Some(committed) =
                    lifecycle_store.mutate_record(&record.run_id, |stored| {
                        if stored.state() != RunExecutionState::Running
                            || !stored.is_runner_backed()
                            || stored.runner_disconnected()
                            || stored.lab_handoff() != record.lab_handoff()
                        {
                            return RecordMutation::Skip;
                        }
                        stored.annotate_runner_disconnected();
                        RecordMutation::RenewWorkspace
                    })?
                {
                    *record = committed;
                }
            }
            Ok(())
        }
    }
}

/// Retry the same job after reconnect. A failed reconnect cannot establish
/// job absence or change the job's owner.
fn read_in_flight_runner_job(
    runner_id: &str,
    job_id: &str,
) -> (super::runner_continuation::RunnerJobReconciliation, bool) {
    use super::runner_continuation::{with_runner_continuation, RunnerJobReconciliation};

    with_runner_continuation(|provider| {
        let evidence = provider.reconcile_runner_job(runner_id, job_id);
        if !matches!(evidence, RunnerJobReconciliation::UnconfirmedAbsence)
            || provider.is_runner_connected(runner_id)
        {
            return (evidence, false);
        }
        if provider.reconnect_runner(runner_id) {
            (provider.reconcile_runner_job(runner_id, job_id), false)
        } else {
            (evidence, true)
        }
    })
}

/// Return the original gate job's snapshot through the shared reconnect path.
/// A ledger terminal status alone cannot supply a verifiable gate receipt.
pub fn read_in_flight_gate_job(
    runner_id: &str,
    job_id: &str,
) -> Result<Option<homeboy_core::api_jobs::RunnerJobLogSnapshot>> {
    use super::runner_continuation::RunnerJobReconciliation;

    match read_in_flight_runner_job(runner_id, job_id).0 {
        RunnerJobReconciliation::Snapshot(snapshot) if snapshot.job.id.to_string() == job_id => {
            Ok(Some(*snapshot))
        }
        RunnerJobReconciliation::Snapshot(_) => Err(Error::internal_unexpected(format!(
            "runner returned a different job while reconciling Lab gate `{job_id}`"
        ))),
        RunnerJobReconciliation::LedgerAbsent(error)
        | RunnerJobReconciliation::LedgerTerminal(_, error) => Err(error),
        RunnerJobReconciliation::UnconfirmedAbsence => Ok(None),
    }
}

/// Reconnect and read the current gate's runner job, not the provider job
/// or another gate's receipt. The live continuation must verify and persist
/// the gate receipt before declaring the child terminal: that state allows
/// workspace pruning to remove the receipt from the runner.
pub(crate) fn reconcile_live_gate_job_in_store(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
) -> Result<Option<Value>> {
    let progress = &record.metadata["promotion_progress"];
    if progress["active"] != true {
        return Ok(None);
    }
    let Some((job_id, owner)) = progress["runner_job_id"]
        .as_str()
        .and_then(|id| record.owned_gate_jobs.get_key_value(id))
    else {
        return Ok(None);
    };
    let Ok(Some(snapshot)) = read_in_flight_gate_job(&owner.runner_id, job_id) else {
        return Ok(None);
    };
    if !snapshot.job.status.is_terminal() {
        return Ok(None);
    }
    let current = store.read_record(&record.run_id)?;
    let progress = &current.metadata["promotion_progress"];
    if progress["active"] != true || progress["runner_job_id"].as_str() != Some(job_id) {
        return Ok(None);
    }
    // Receipt verification stays with the owner. Wait briefly for its
    // durable artifact rather than racing its transfer or running the gate.
    let observations = store.open_observation_readonly()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let receipt = loop {
        let receipt = observations
            .list_artifacts(&owner.child_run_id)?
            .into_iter()
            .find(|artifact| {
                artifact.kind == "admitted-lab-gate-receipt"
                    && artifact.metadata_json["runner_job_id"].as_str() == Some(job_id)
            });
        if receipt.is_some()
            || homeboy_core::foreground_wait::stop_requested().is_some()
            || std::time::Instant::now() >= deadline
            || !store
                .read_record(&record.run_id)?
                .cook_continuation_work()
                .is_some_and(|work| work.live_claim())
        {
            break receipt;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    };
    let message = if receipt.is_some() {
        "The continuation collected the finished gate's receipt."
    } else {
        "The runner job finished; the controller has not recorded its gate receipt yet."
    };
    Ok(Some(json!({
        "status": "runner_job_terminal",
        "message": message,
        "run_id": record.run_id,
        "runner_id": owner.runner_id,
        "job_id": job_id,
        "runner_job_status": snapshot.job.status,
        "receipt_ref": receipt.map(|artifact| format!("homeboy://run/{}/artifact/{}", artifact.run_id, artifact.id)),
        "status_command": format!("homeboy agent-task status {} --watch", homeboy_core::error::posix_quote_arg(&record.run_id)),
    })))
}

/// Commit terminal read authority without issuing a cancellation to the runner.
pub(crate) fn project_ledger_terminal_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    state: RunExecutionState,
    evidence: &Value,
) -> Result<()> {
    let task_state = match state {
        RunExecutionState::Succeeded => ControlPlaneState::Succeeded,
        RunExecutionState::Cancelled => ControlPlaneState::Cancelled,
        _ => ControlPlaneState::Failed,
    };
    settle_run(record, state, task_state);
    record.updated_at = Some(now_timestamp());
    let metadata = record.ensure_metadata_object();
    metadata.insert(
        "reconciliation".into(),
        json!({"reason": "runner_job_terminal", "evidence": evidence}),
    );
    *record = match lifecycle_store.commit_terminal_record(record)? {
        super::terminal_transition::TerminalRecordCommit::Committed(record)
        | super::terminal_transition::TerminalRecordCommit::Superseded(record) => record,
    };
    Ok(())
}

/// Observe retained runner authority without requiring a live transport job.
/// Preview uses the same identity and aggregate validation as apply, but writes nothing.
pub(crate) fn observe_terminal_runner_record_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    persist: bool,
) -> Result<bool> {
    let Some(runner_id) = record.runner_id() else {
        return Ok(false);
    };
    let source = super::runner_continuation::with_runner_continuation(|p| {
        p.runner_run_record(runner_id, &record.run_id)
    });
    match source {
        Ok(Some(source)) if persist => {
            super::lifecycle_runner_projection::project_terminal_runner_record_in_store(
                lifecycle_store,
                record,
                &source,
            )
        }
        Ok(Some(source)) => super::lifecycle_runner_projection::project_terminal_runner_record(
            lifecycle_store,
            record,
            &source,
            false,
        ),
        _ => Ok(false),
    }
}

/// Terminalize an accepted Lab job the daemon can no longer account for, below
/// explicitly injected lifecycle roots.
///
/// Every step here has to name the same installation. The controller plan it
/// reads is the plan the terminal failure is shaped from; the managed-service
/// ledger it reaps is the one this run wrote; the terminal record it commits
/// replaces the record the caller is holding. Reading a plan from one home and
/// reaping another home's service ledger would report a cleanup proof for
/// services this run never started, which is the same failure class as the
/// permission gate that failed open in #7505.
///
/// Only the *local* branch of `reconcile_run_services_on_owner_at` reads a root
/// at all — the runner branch dispatches a command the runner interprets
/// against its own HOME — so passing this store's data root is precise rather
/// than merely conservative.
pub(crate) fn terminalize_lost_accepted_lab_job_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    checked_generations: usize,
) -> Result<()> {
    if !CookRunState::accepted_lab_handoff(record) {
        return Ok(());
    }
    let plan = lifecycle_store.read_controller_plan(&record.run_id)?;
    let run_id = record.run_id.clone();
    let runner_id = record.runner_id().unwrap_or_default().to_string();
    let runner_job_id = record.runner_job_id().unwrap_or_default().to_string();
    let mut error = Error::new(homeboy_core::error::ErrorCode::RunnerJobLost, format!(
        "accepted Lab runner job '{runner_job_id}' was not found in any of {checked_generations} authoritative known daemon generation(s)"
    ), Value::Null)
    .with_hint(format!("Recover safely: homeboy agent-task recover {run_id}"));
    error.retryable = Some(true);
    // The daemon no longer owns this accepted job, but its runner may still own
    // a service supervisor. Resolve that owner before replacing the run record
    // with a terminal failure so the cleanup proof remains durable.
    let service_cleanup =
        crate::agent_task_scheduler::managed_services::reconcile_run_services_on_owner_at(
            &lifecycle_store.data_root(),
            &run_id,
            record.metadata.get("managed_service_supervisor"),
            "accepted_lab_runner_job_lost",
        )
        .map_err(Error::internal_unexpected)?;
    crate::agent_task_lifecycle::record_pre_execution_failure_in_store(
        lifecycle_store,
        &run_id,
        &plan,
        "accepted_lab_runner_job_lost",
        &error,
    )?;
    *record = lifecycle_store
        .mutate_record(&run_id, |stored| {
            let metadata = stored.ensure_metadata_object();
            if service_cleanup != serde_json::json!({ "transport": "local", "services": [] }) {
                metadata.insert("managed_service_cleanup".to_string(), service_cleanup);
            }
            metadata.insert("phase".to_string(), json!("accepted_lab_runner_job_lost"));
            metadata.insert(
        "phase_activity".to_string(),
        json!("accepted runner job was confirmed absent across authoritative daemon generations"),
    );
            metadata.insert(METADATA_KEY_RETRYABLE.to_string(), json!(true));
            metadata.insert(
                "lost_accepted_runner_job".to_string(),
                json!({
                    "runner_id": runner_id,
                    "runner_job_id": runner_job_id,
                    "checked_generations": checked_generations,
                    "safe_next_action": format!("homeboy agent-task retry {run_id} --run"),
                }),
            );
            true
        })?
        .expect("lost runner annotation");
    Ok(())
}

#[cfg(test)]
pub(crate) fn apply_runner_job_terminal_state(
    record: &mut AgentTaskRunRecord,
    status: homeboy_core::api_jobs::JobStatus,
    events: &[homeboy_core::api_jobs::JobEvent],
) {
    let (run_state, task_state) = match status {
        homeboy_core::api_jobs::JobStatus::Succeeded => {
            (RunExecutionState::Succeeded, ControlPlaneState::Succeeded)
        }
        homeboy_core::api_jobs::JobStatus::Cancelled => {
            (RunExecutionState::Cancelled, ControlPlaneState::Cancelled)
        }
        homeboy_core::api_jobs::JobStatus::Failed => {
            (RunExecutionState::Failed, ControlPlaneState::Failed)
        }
        _ => return,
    };
    record.updated_at = Some(now_timestamp());
    settle_run(record, run_state, task_state);
    let runner_identity = record
        .runner_id()
        .zip(record.runner_job_id())
        .map(|(runner_id, runner_job_id)| (runner_id.to_string(), runner_job_id.to_string()));
    record.observe_runner_job_events(events);
    let metadata = record.ensure_metadata_object();
    metadata.insert("runner_job_status".to_string(), json!(status));
    if let Some((runner_id, runner_job_id)) = runner_identity {
        metadata.insert(
            "runner_execution_record".to_string(),
            serde_json::to_value(
                homeboy_core::runner_execution_envelope::RunnerExecutionRecord::terminal(
                    &runner_job_id,
                    &runner_id,
                    "daemon",
                    if status == homeboy_core::api_jobs::JobStatus::Succeeded {
                        0
                    } else {
                        1
                    },
                )
                .with_job_id(&runner_job_id),
            )
            .unwrap_or(Value::Null),
        );
    }
    metadata.insert(
        "retryable".to_string(),
        json!(run_state != RunExecutionState::Succeeded),
    );
}

/// Record a terminal runner job's status, bounded projection and execution
/// record. `observed` are the events this write saw, for its ledger replay.
pub(crate) fn record_runner_job_terminal_metadata(
    record: &mut AgentTaskRunRecord,
    status: homeboy_core::api_jobs::JobStatus,
    terminal: &RunnerJobTerminal,
    observed: &[homeboy_core::api_jobs::JobEvent],
) {
    let runner_identity = record
        .runner_id()
        .zip(record.runner_job_id())
        .map(|(runner_id, runner_job_id)| (runner_id.to_string(), runner_job_id.to_string()));
    record.record_runner_job_terminal(terminal, observed);
    let metadata = record.ensure_metadata_object();
    metadata.insert("runner_job_status".to_string(), json!(status));
    if let Some((runner_id, runner_job_id)) = runner_identity {
        metadata.insert(
            "runner_execution_record".to_string(),
            serde_json::to_value(
                homeboy_core::runner_execution_envelope::RunnerExecutionRecord::terminal(
                    &runner_job_id,
                    &runner_id,
                    "daemon",
                    if status == homeboy_core::api_jobs::JobStatus::Succeeded {
                        0
                    } else {
                        1
                    },
                )
                .with_job_id(&runner_job_id),
            )
            .unwrap_or(Value::Null),
        );
    }
}
