//! Terminal runner-result projection for agent-task lifecycle records.
//!
//! When a runner job reaches a terminal state, its durable log snapshot is
//! projected back onto the controller's lifecycle record and aggregate: binding
//! the runner identity, reconciling the child job snapshot, materializing the
//! terminal lifecycle event, and preserving evidence idempotently. This is the
//! read-back half of the Lab handoff, extracted from `lifecycle_ops` so the
//! projection/validation invariants stay reviewable in isolation.

use super::terminal_transition::TerminalRecordCommit;
use super::*;

/// Whether a verified runner execution context was dispatched for `run_id`.
///
/// Two dispatch shapes bind a controller record:
/// - a child attempt, where the record *is* the attempt and the parent mission
///   is the context's `controller_run_id`;
/// - a direct dispatch of the record itself, where `controller_run_id` is the
///   record and the attempt is the per-dispatch `{run_id}:{uuid}` minted by
///   `runner_exec_request_metadata`.
///
/// The exact runner job id, compared separately, pins the specific attempt.
fn context_binds_controller_run(
    context: &homeboy_runner_contract::RunnerJobExecutionContextAssertion,
    run_id: &str,
) -> bool {
    context.controller_attempt_id == run_id
        || (context.controller_run_id == run_id
            && context
                .controller_attempt_id
                .strip_prefix(run_id)
                .and_then(|suffix| suffix.strip_prefix(':'))
                .is_some_and(|attempt| !attempt.is_empty()))
}

/// Reconcile terminal history from the trusted runner's durable run resource.
/// Exact accepted run/job/plan identity is required; missing transport logs are
/// neither absence proof nor a reason to discard a retained provider result.
pub(crate) fn project_terminal_runner_record_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    source: &homeboy_core::observation::RunRecord,
) -> Result<bool> {
    project_terminal_runner_record(lifecycle_store, record, source, true)
}

pub(crate) fn project_terminal_runner_record(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    source: &homeboy_core::observation::RunRecord,
    persist: bool,
) -> Result<bool> {
    if record.state().is_terminal() && !lost_observation_write(record) {
        return Ok(false);
    }
    let Some(value) = source.metadata_json.get("agent_task_run") else {
        return Ok(false);
    };
    let remote: AgentTaskRunRecord = serde_json::from_value(value.clone()).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("parse terminal runner record".to_string()),
        )
    })?;
    if !remote.state().is_terminal() || source.finished_at.is_none() {
        return Ok(false);
    }
    let (Some(runner_id), Some(job_id)) = (record.runner_id(), record.runner_job_id()) else {
        return Ok(false);
    };
    let context = homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::from_evidence_record(
        remote.metadata.get("runner_execution_context").ok_or_else(|| {
            Error::internal_unexpected("terminal runner record has no durable execution context")
        })?,
    )?.assertion();
    let identity_matches = source.id == record.run_id
        && remote.run_id == record.run_id
        && remote.plan_id == record.plan_id
        && remote.runner_id() == Some(runner_id)
        && remote.runner_job_id() == Some(job_id)
        && context_binds_controller_run(&context, &record.run_id)
        && context.runner_id == runner_id
        && context.runner_job_id == job_id
        && context.verification.state == "verified";
    if !identity_matches || !CookRunState::accepted_lab_handoff(record) {
        return Err(Error::validation_invalid_argument(
            "runner_terminal_record",
            "terminal run resource does not match the accepted handoff",
            Some(record.run_id.clone()),
            None,
        ));
    }
    if source
        .metadata_json
        .get("agent_task_aggregate")
        .is_none_or(Value::is_null)
        && remote.state() != RunExecutionState::Succeeded
    {
        let evidence = json!({"source": "durable_runner_run_record", "run_id": source.id,
            "state": remote.state(), "source_finished_at": source.finished_at});
        if persist {
            super::lab_handoff_reconciliation::project_ledger_terminal_in_store(
                lifecycle_store,
                record,
                remote.state(),
                &evidence,
            )?;
        } else {
            let task_state = if remote.state() == RunExecutionState::Cancelled {
                ControlPlaneState::Cancelled
            } else {
                ControlPlaneState::Failed
            };
            settle_run(record, remote.state(), task_state);
        }
        return Ok(true);
    }
    let aggregate: AgentTaskAggregate = serde_json::from_value(
        source
            .metadata_json
            .get("agent_task_aggregate")
            .cloned()
            .ok_or_else(|| {
                Error::internal_unexpected("terminal runner record has no retained aggregate")
            })?,
    )
    .map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("parse terminal runner aggregate".to_string()),
        )
    })?;
    let plan = lifecycle_store.read_controller_plan(&record.run_id)?;
    if aggregate.plan_id != record.plan_id
        || aggregate.status() != remote.state()
        || aggregate.outcomes.iter().any(|outcome| {
            !plan
                .tasks
                .iter()
                .any(|task| task.task_id == outcome.task_id)
        })
    {
        return Err(Error::validation_invalid_argument(
            "runner_terminal_record",
            "retained aggregate does not match the controller plan",
            Some(record.run_id.clone()),
            None,
        ));
    }
    let job_id = job_id.to_string();
    if lost_observation_write(record) {
        record
            .ensure_metadata_object()
            .remove("pre_execution_failure");
        crate::agent_task_service::CookOutcome::retire_pre_execution_failure(&mut record.metadata);
    }
    let aggregate = projected_runner_aggregate(record, &aggregate);
    record_verified_lab_placement_outcome(record)?;
    record.ensure_metadata_object().insert(
        "terminal_transport_recovery".to_string(),
        json!({"source": "durable_runner_run_record", "run_id": source.id, "runner_job_id": job_id, "state": remote.state(),
            "source_finished_at": source.finished_at, "execution_context": remote.metadata["runner_execution_context"]}),
    );
    if persist {
        apply_aggregate_transition_in_store(
            lifecycle_store,
            AgentTaskAggregateTransition {
                record,
                plan: &plan,
                aggregate: &aggregate,
            },
        )?;
    } else {
        apply_aggregate_to_record(record, &plan, &aggregate);
    }
    Ok(true)
}

/// Whether the controller recorded losing an observation-store write for this
/// run, either as a pre-execution failure or as a post-handoff follow-up.
pub(crate) fn recorded_store_contention(record: &AgentTaskRunRecord) -> bool {
    record.metadata.get("transport_follow_up_failure").is_some()
        || record.metadata["pre_execution_failure"]["message"]
            .as_str()
            .is_some_and(crate::agent_task_service::is_store_contention_message)
}

/// Only the synthetic controller failure may be superseded by retained runner evidence.
pub(crate) fn lost_observation_write(record: &AgentTaskRunRecord) -> bool {
    record.state() == RunExecutionState::Failed
        && CookRunState::accepted_lab_handoff(record)
        && record.metadata["pre_execution_failure"]["message"]
            .as_str()
            .is_some_and(crate::agent_task_service::is_store_contention_message)
}

/// Relay live daemon progress through the canonical snapshot projection.
/// Generic commands and already-terminal controller records have no live
/// agent-task projection to update.
pub fn relay_runner_progress(
    run_id: &str,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) -> Result<()> {
    let store = AgentTaskLifecycleStore::from_environment()?;
    let Ok(mut record) = store.read_record(run_id) else {
        return Ok(());
    };
    if record.state().is_terminal() || snapshot.job.status.is_terminal() {
        return Ok(());
    }
    reconcile_runner_job_snapshot_in_store(&store, &mut record, snapshot)
}

/// Runner timing is evidence about the job; a store or decode failure is logged
/// and never blocks lifecycle reconciliation. Replays are idempotent by event.
fn import_runner_phase_spans(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) {
    let imported = lifecycle_store
        .open_observation_initialized()
        .and_then(|store| {
            store.record_runner_phase_spans(
                &record.run_id,
                &snapshot.job.id.to_string(),
                &snapshot.events,
            )
        });
    if let Err(error) = imported {
        homeboy_core::log_status!("observe", "runner timing import failed: {}", error);
    }
}

/// The daemon publishes this on a progress event even if no result is produced.
pub(super) fn lab_host_telemetry(
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) -> Option<&Value> {
    snapshot.events.iter().rev().find_map(|event| {
        if event.kind != homeboy_core::api_jobs::JobEventKind::Progress {
            return None;
        }
        event
            .data
            .as_ref()?
            .get(homeboy_lab_contract::LAB_HOST_TELEMETRY_KEY)
    })
}

fn project_lab_host_telemetry(
    record: &mut AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) -> bool {
    let key = homeboy_lab_contract::LAB_HOST_TELEMETRY_KEY;
    let sample = lab_host_telemetry(snapshot);
    if let Some(sample) = sample.filter(|sample| record.metadata.get(key) != Some(*sample)) {
        record
            .ensure_metadata_object()
            .insert(key.to_string(), sample.clone());
        return true;
    }
    false
}

pub(crate) fn reconcile_runner_job_snapshot_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) -> Result<()> {
    // Single owner of pre-acceptance binding: bind a still-pending controller
    // handoff to this snapshot's daemon job before any validation or projection,
    // then advance a freshly-bound queued proxy to running. Every reconcile path
    // (transport-proxy, runner-job-state, terminal-evidence recovery) flows
    // through here, so binding cannot diverge across callers. Both steps no-op
    // once the run is already bound / no longer queued.
    bind_pending_lab_handoff_snapshot_in_store(lifecycle_store, record, snapshot)?;
    let started = record.state() == RunExecutionState::Queued;
    if started {
        start_run(record);
    }
    if record.state().is_terminal() {
        validate_runner_job_snapshot(record, snapshot)?;
        import_runner_phase_spans(lifecycle_store, record, snapshot);
        if let Some(committed) = lifecycle_store.mutate_record(&record.run_id, |stored| {
            stored.state().is_terminal()
                && stored.lab_handoff() == record.lab_handoff()
                && project_lab_host_telemetry(stored, snapshot)
        })? {
            *record = committed;
        }
        // A transport-only terminal result can arrive before the daemon has
        // published the inner agent-task aggregate. Adopt that later evidence
        // when it proves the same controller run rather than losing its patch.
        if let Some(event) = terminal_runner_lifecycle_event(record, &snapshot.events)? {
            let aggregate = projected_runner_aggregate(record, &event.aggregate);
            if !matches_committed_runner_aggregate(lifecycle_store, &record.run_id, &aggregate) {
                project_terminal_runner_lifecycle_event_in_store(
                    lifecycle_store,
                    record,
                    snapshot,
                    &event,
                )?;
            }
        }
        return Ok(());
    }
    if matches!(
        snapshot.job.status,
        homeboy_core::api_jobs::JobStatus::Succeeded
            | homeboy_core::api_jobs::JobStatus::Failed
            | homeboy_core::api_jobs::JobStatus::Cancelled
    ) {
        if let Some(event) = terminal_runner_lifecycle_event(record, &snapshot.events)? {
            preserve_terminal_runner_identity(record, &event)?;
        }
    }
    validate_runner_job_snapshot(record, snapshot)?;
    import_runner_phase_spans(lifecycle_store, record, snapshot);
    let mut reconciled = record.clone();
    project_lab_host_telemetry(&mut reconciled, snapshot);
    reconciled.record_runner_reachable();
    // Typed terminal evidence is authoritative even when a daemon restart left
    // the denormalized job row queued/running. Consume it before that stale row
    // can refresh the controller heartbeat and resurrect the Cook.
    if let Some(event) = terminal_runner_lifecycle_event(&reconciled, &snapshot.events)? {
        project_terminal_runner_lifecycle_event_in_store(
            lifecycle_store,
            &mut reconciled,
            snapshot,
            &event,
        )?;
        *record = reconciled;
        return Ok(());
    }
    if project_terminal_runner_pre_provider_failure_in_store(
        lifecycle_store,
        &mut reconciled,
        &RunnerJobTerminal::from_events(&snapshot.events),
        &snapshot.events,
    )? {
        *record = reconciled;
        return Ok(());
    }
    if verified_pre_provider_cancellation(&reconciled, snapshot) {
        project_terminal_runner_job_snapshot(&mut reconciled, snapshot);
        let cancellation = runner_cancellation(&reconciled, true);
        // `reconciled` is the caller's snapshot. Commit it only at the revision
        // it was read at: a terminal outcome another writer committed since
        // (an aggregate projection, a controller failure) wins, and the caller
        // adopts it instead of overwriting it with this cancellation (#15718).
        *record = match lifecycle_store.commit_cancelled_record(&reconciled, cancellation)? {
            TerminalRecordCommit::Committed(committed) => committed,
            TerminalRecordCommit::Superseded(stored) => stored,
        };
        return Ok(());
    }
    let annotate = |reconciled: &mut AgentTaskRunRecord| {
        project_lab_host_telemetry(reconciled, snapshot);
        reconciled.record_runner_reachable();
        match snapshot.job.status {
            homeboy_core::api_jobs::JobStatus::Queued
            | homeboy_core::api_jobs::JobStatus::Running => {
                reconciled.updated_at = Some(now_timestamp());
                let last_seen_at = reconciled.updated_at.clone();
                let had_provider_activity = reconciled.provider_activity.is_some();
                reconciled.observe_runner_job_events(&snapshot.events);
                let metadata = reconciled.ensure_metadata_object();
                metadata.insert("runner_job_status".to_string(), json!(snapshot.job.status));
                metadata.insert("runner_job_last_seen_at".to_string(), json!(last_seen_at));
                let queued = snapshot.job.status == homeboy_core::api_jobs::JobStatus::Queued;
                let phase = snapshot.events.iter().rev().find_map(|event| {
                    (event.kind == homeboy_core::api_jobs::JobEventKind::Progress)
                        .then(|| event.data.as_ref()?.get("phase")?.as_str())
                        .flatten()
                        .filter(|phase| *phase != "heartbeat")
                });
                if let Some(phase) = phase {
                    metadata.insert("phase".to_string(), json!(phase));
                    metadata.insert("phase_activity".to_string(), json!(phase));
                } else if queued || !had_provider_activity {
                    let (phase, activity) = if queued {
                        (
                            "waiting_for_capacity",
                            "runner owns this FIFO queue entry; awaiting a capacity lease",
                        )
                    } else {
                        ("executing", "provider/executor process is active")
                    };
                    metadata.insert("phase".to_string(), json!(phase));
                    metadata.insert("phase_activity".to_string(), json!(activity));
                }
                if let Some(activity) = snapshot
                    .events
                    .iter()
                    .rev()
                    .find_map(|event| {
                        if event.kind != homeboy_core::api_jobs::JobEventKind::Progress {
                            return None;
                        }
                        let activity = event
                            .data
                            .as_ref()?
                            .pointer("/metadata/provider_activity")?;
                        if activity.to_string().len() > 2048 {
                            return None;
                        }
                        serde_json::from_value::<ProviderActivitySnapshot>(activity.clone()).ok()
                    })
                    .filter(|sample| {
                        reconciled
                            .provider_activity
                            .as_ref()
                            .is_none_or(|previous| sample.sampled_at >= previous.sampled_at)
                    })
                {
                    reconciled.provider_activity = Some(Box::new(activity));
                }
                let metadata = reconciled.ensure_metadata_object();
                metadata.insert(
                    "provider_state".to_string(),
                    json!(if queued { "queued" } else { "active" }),
                );
                metadata.insert(
                    "runner_queue".to_string(),
                    json!({
                        "owner_runner_id": snapshot.job.target_runner_id,
                        "ordering": "fifo",
                        "dispatch_eligibility": "runner_capacity_lease",
                        "state": if queued { "waiting_for_capacity" } else { "claimed" },
                    }),
                );
                if let Some(provider) = metadata
                    .get("provider_rotation")
                    .and_then(|rotation| rotation.get("entries"))
                    .and_then(Value::as_array)
                    .and_then(|entries| entries.first())
                {
                    metadata.insert("active_provider".to_string(), provider.clone());
                }
                merge_live_provider_handles(reconciled, &snapshot.events);
            }
            homeboy_core::api_jobs::JobStatus::Succeeded
            | homeboy_core::api_jobs::JobStatus::Failed
            | homeboy_core::api_jobs::JobStatus::Cancelled => {
                record_pending_runner_synchronization(reconciled, snapshot);
            }
        }
    };
    if started {
        annotate(&mut reconciled);
        lifecycle_store.advance_record(&mut reconciled, AgentTaskAdvance::Start, |_, _| Ok(()))?;
        *record = reconciled;
    } else if let Some(committed) = lifecycle_store.mutate_record(&record.run_id, |stored| {
        if stored.state() != record.state() || stored.lab_handoff() != record.lab_handoff() {
            return RecordMutation::Skip;
        }
        annotate(stored);
        RecordMutation::RenewWorkspace
    })? {
        *record = committed;
    }
    Ok(())
}

/// Project an authoritative terminal daemon snapshot into its persisted run.
/// The daemon calls this before returning a foreground `runner exec --run-id`,
/// so its caller never reports a terminal command while the durable run remains
/// active. Replaying the same terminal snapshot is a no-op once projected.
pub fn project_terminal_runner_result(
    run_id: &str,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) -> Result<bool> {
    project_terminal_runner_result_in_store(
        &AgentTaskLifecycleStore::from_environment()?,
        run_id,
        snapshot,
    )
}

/// The store-rooted counterpart of [`project_terminal_runner_result`].
///
/// Every durable touch below follows the injected store, and this one has two
/// distinct commit targets rather than one, which is why leaving any of it
/// ambient would split it:
///
/// * the runner-exec branch finalizes an *observation* row through
///   `project_terminal_runner_exec_result_in_store`;
/// * the agent-task branch reads the lifecycle record, binds the pending Lab
///   handoff (a durable write, through `record_detached_lab_run_in_store` and
///   its handoff lock on this store's `run_dir`), reads the aggregate to decide
///   idempotence, and then either projects the terminal lifecycle event or
///   writes the transport-only terminal record.
///
/// The aggregate read is the decision, not a report: comparing against another
/// home's aggregate would either re-project a result that is already durable
/// here or skip projecting one because a *different* installation happened to
/// hold a matching aggregate. This function is the daemon's pre-return
/// projection for a foreground `runner exec --run-id`, so that mistake would
/// surface as a terminal command returned over a still-active durable run
/// (#7505).
///
/// The runner-exec branch is opened through `open_observation_maintained`, not
/// the lifecycle opener, so its startup artifact maintenance is unchanged from
/// the ambient path it replaced.
pub fn project_terminal_runner_result_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) -> Result<bool> {
    if !matches!(
        snapshot.job.status,
        homeboy_core::api_jobs::JobStatus::Succeeded
            | homeboy_core::api_jobs::JobStatus::Failed
            | homeboy_core::api_jobs::JobStatus::Cancelled
    ) {
        return Ok(false);
    }

    // Ad hoc runner-exec runs are observation records, not agent-task records.
    // Their daemon terminal result is complete without an inner task aggregate.
    // Recognize the generic runner-exec kind before projecting so this branch
    // owns the run for every terminal snapshot: a repeated snapshot reports
    // `false` here (the observation row is already terminal) rather than
    // falling through to `read_record`, which requires `agent_task_run`
    // metadata an observation row does not carry (#14169).
    if is_generic_runner_exec_run_in_store(lifecycle_store, run_id)? {
        return project_terminal_runner_exec_result_in_store(lifecycle_store, run_id, snapshot);
    }

    let mut record = lifecycle_store.read_record(&sanitize_run_id(run_id))?;
    // Bind a still-pending controller handoff to this authoritative terminal
    // snapshot's daemon job before validating identity (issue #9240). An
    // accepted Lab job can reach a terminal daemon snapshot before the
    // controller has persisted the accepted runner job id; binding here
    // establishes that identity from the same evidence rather than rejecting a
    // valid terminal snapshot against an empty controller job id. No-ops once
    // the run is already bound.
    bind_pending_lab_handoff_snapshot_in_store(lifecycle_store, &mut record, snapshot)?;
    validate_runner_job_snapshot(&record, snapshot)?;
    if record.state().is_terminal() {
        if let Some(committed) = lifecycle_store.mutate_record(&record.run_id, |stored| {
            stored.state().is_terminal()
                && stored.lab_handoff() == record.lab_handoff()
                && project_lab_host_telemetry(stored, snapshot)
        })? {
            record = committed;
        }
    } else {
        project_lab_host_telemetry(&mut record, snapshot);
    }
    if let Some(event) = terminal_runner_lifecycle_event(&record, &snapshot.events)? {
        let aggregate = projected_runner_aggregate(&record, &event.aggregate);
        if matches_committed_runner_aggregate(lifecycle_store, &record.run_id, &aggregate) {
            return Ok(false);
        }
        project_terminal_runner_lifecycle_event_in_store(
            lifecycle_store,
            &mut record,
            snapshot,
            &event,
        )?;
        return Ok(true);
    }
    if record.state().is_terminal() {
        return Ok(false);
    }
    project_terminal_runner_job_snapshot(&mut record, snapshot);
    // The terminal check above read `record` before the bind and validation;
    // a writer that terminalized the run since keeps its outcome (#15718).
    let commit = if record.state() == RunExecutionState::Cancelled {
        lifecycle_store.commit_cancelled_record(&record, runner_cancellation(&record, false))?
    } else {
        lifecycle_store.commit_terminal_record(&record)?
    };
    Ok(matches!(commit, TerminalRecordCommit::Committed(_)))
}

pub(crate) const DAEMON_RUNNER_RESULT_REPLAY: &str = "daemon_runner_result_replay";

/// Re-project only aggregate evidence from the exact daemon job. Unlike
/// foreground projection, a transport-only result must not settle the run.
/// Returns a typed fallback reason only when the evidence is missing.
pub(crate) fn replay_runner_result_in_store(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    runner_id: &str,
    job_id: &str,
) -> Result<Option<Value>> {
    if store
        .read_record_with_aggregate_bounded(run_id)?
        .1
        .is_some()
    {
        return Ok(None);
    }
    let snapshot = super::runner_continuation::with_runner_continuation(|provider| {
        provider.runner_job_log_snapshot_for_recovery(runner_id, job_id)
    });
    let (mut record, aggregate) = store.read_record_with_aggregate_bounded(run_id)?;
    if aggregate.is_some() {
        return Ok(None);
    }
    if !record.state().is_terminal()
        || record.runner_id() != Some(runner_id)
        || record.runner_job_id() != Some(job_id)
    {
        return Err(Error::validation_invalid_argument(
            "runner_job_id",
            "the terminal attempt no longer matches the runner job selected for replay",
            Some(run_id.into()),
            None,
        ));
    }
    let failure = match snapshot {
        Ok(snapshot) => {
            validate_runner_job_snapshot(&record, &snapshot)?;
            if snapshot
                .job
                .target_runner_id
                .as_deref()
                .is_some_and(|id| id != runner_id)
                || snapshot
                    .events
                    .iter()
                    .any(|event| event.job_id != snapshot.job.id)
            {
                return Err(Error::validation_invalid_argument(
                    "runner_job_id",
                    "the daemon snapshot contains evidence from a different runner or job",
                    Some(run_id.into()),
                    None,
                ));
            }
            if !snapshot.job.status.is_terminal() {
                return Err(Error::internal_unexpected(
                    "the daemon has not settled the runner job; retrying the provider would race it",
                ));
            }
            let parse_error = match terminal_runner_lifecycle_event(&record, &snapshot.events) {
                Ok(Some(event)) => {
                    let metadata = record.ensure_metadata_object();
                    metadata.remove("runner_result_projection");
                    metadata.insert(
                        "terminal_transport_recovery".to_string(),
                        json!(DAEMON_RUNNER_RESULT_REPLAY),
                    );
                    project_terminal_runner_lifecycle_event_in_store(
                        store,
                        &mut record,
                        &snapshot,
                        &event,
                    )?;
                    return Ok(None);
                }
                Ok(None) => None,
                Err(error) if error.code == homeboy_core::error::ErrorCode::InternalJsonError => {
                    Some(error)
                }
                Err(error) => return Err(error),
            };
            let mut failure = super::agent_task_lifecycle_event::runner_result_projection_failure(
                &snapshot.events,
            );
            if let Some(error) = parse_error {
                failure["parse_error"] = error.details;
            }
            failure["message"] = json!(format!(
                "Daemon job log yielded no aggregate ({})",
                failure["reason"].as_str().unwrap_or_default()
            ));
            failure
        }
        Err(error)
            if matches!(
                error.details["runner_job_absence"].as_str(),
                Some("ledger_absent")
            ) =>
        {
            json!({
                "reason": "runner_job_not_retained",
                "message": format!("The job-owning daemon did not retain the exact job: {}", error.message),
            })
        }
        Err(error) => return Err(error),
    };
    let mut failure = failure;
    failure["source"] = json!("daemon_replay");
    let committed = store.mutate_record(run_id, |stored| {
        if stored.revision != record.revision {
            return false;
        }
        stored
            .ensure_metadata_object()
            .insert("runner_result_projection".into(), failure.clone());
        true
    })?;
    if committed.is_none() {
        if store
            .read_record_with_aggregate_bounded(run_id)?
            .1
            .is_some()
        {
            return Ok(None);
        }
        return Err(Error::internal_unexpected(
            "the attempt changed while replaying its runner result; recover again",
        ));
    }
    Ok(Some(failure))
}

fn record_pending_runner_synchronization(
    record: &mut AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) {
    record.observe_runner_job_events(&snapshot.events);
    let metadata = record.ensure_metadata_object();
    metadata.insert("runner_job_status".to_string(), json!(snapshot.job.status));
    metadata.insert(
        "phase".to_string(),
        json!("awaiting_runner_synchronization"),
    );
    metadata.insert(
        "phase_activity".to_string(),
        json!("runner job is terminal; awaiting its authoritative agent-task aggregate"),
    );
    metadata.insert("provider_state".to_string(), json!("synchronizing"));
    metadata.insert(
        "runner_result_synchronization".to_string(),
        json!({
            "state": "pending",
            "runner_job_status": snapshot.job.status,
        }),
    );
}

/// A cancelled daemon job has no inner aggregate when it was cancelled before
/// the worker started. Require its complete queued-to-cancelled history so an
/// incomplete terminal snapshot cannot erase provider work.
fn verified_pre_provider_cancellation(
    record: &AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) -> bool {
    if snapshot.job.status != homeboy_core::api_jobs::JobStatus::Cancelled
        || !CookRunState::accepted_lab_handoff(record)
        || !record.provider_handles.is_empty()
        || snapshot.job.target_runner_id.as_deref() != record.runner_id()
        || snapshot.job.event_count != snapshot.events.len()
        || snapshot.events.len() != 2
    {
        return false;
    }

    let mut queued_sequence = None;
    let mut cancelled_sequence = None;
    for event in &snapshot.events {
        if event.job_id != snapshot.job.id
            || event.kind != homeboy_core::api_jobs::JobEventKind::Status
        {
            return false;
        }
        match event
            .data
            .as_ref()
            .and_then(|data| data.get("status"))
            .and_then(Value::as_str)
        {
            Some("queued") => queued_sequence = Some(event.sequence),
            Some("cancelled") => cancelled_sequence = Some(event.sequence),
            // A running status is positive evidence that this is not the
            // pre-provider cancellation case.
            Some("running") => return false,
            _ => {}
        }
    }

    matches!(
        (queued_sequence, cancelled_sequence),
        (Some(queued), Some(cancelled)) if queued < cancelled
    )
}

fn project_terminal_runner_job_snapshot(
    record: &mut AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) {
    // Only the explicit foreground runner-exec path reaches this helper.
    // Detached reconciliation remains pending until its inner aggregate arrives.
    record.updated_at = Some(now_timestamp());
    let (run_state, task_state) = match snapshot.job.status {
        homeboy_core::api_jobs::JobStatus::Succeeded => {
            (RunExecutionState::Succeeded, ControlPlaneState::Succeeded)
        }
        homeboy_core::api_jobs::JobStatus::Failed => {
            (RunExecutionState::Failed, ControlPlaneState::Failed)
        }
        homeboy_core::api_jobs::JobStatus::Cancelled => {
            (RunExecutionState::Cancelled, ControlPlaneState::Cancelled)
        }
        homeboy_core::api_jobs::JobStatus::Queued | homeboy_core::api_jobs::JobStatus::Running => {
            return
        }
    };
    settle_run(record, run_state, task_state);
    // A succeeded runner job reaches here only when its result projected no
    // aggregate. Keep the full result so diagnosis and persisted replay can
    // still read it, and record why projection failed (#20771).
    let succeeded = snapshot.job.status == homeboy_core::api_jobs::JobStatus::Succeeded;
    let terminal = if succeeded {
        RunnerJobTerminal::from_events(&snapshot.events)
    } else {
        RunnerJobTerminal::compact_from_events(&snapshot.events)
    };
    record_runner_job_terminal_metadata(record, snapshot.job.status, &terminal, &snapshot.events);
    let metadata = record.ensure_metadata_object();
    if succeeded {
        metadata.insert(
            "runner_result_projection".to_string(),
            crate::agent_task_lifecycle::agent_task_lifecycle_event::runner_result_projection_failure(
                &snapshot.events,
            ),
        );
    }
    // The terminal phase and provider state are `record.state()`; drop the
    // in-flight values rather than restating it.
    metadata.remove("phase");
    metadata.remove("provider_state");
    metadata.insert(
        "phase_activity".to_string(),
        json!("authoritative runner daemon result projected"),
    );
    metadata.insert(
        "runner_result_synchronization".to_string(),
        // The runner job's own terminal status is evidence, not run state:
        // a succeeded job can still leave a failed run.
        json!({
            "state": "projected",
            "runner_job_status": snapshot.job.status,
        }),
    );
    metadata.insert(
        METADATA_KEY_RETRYABLE.to_string(),
        json!(run_state != RunExecutionState::Succeeded),
    );
}

fn runner_cancellation(record: &AgentTaskRunRecord, pre_provider: bool) -> RunCancellation {
    let (cause, reason, recovery_action) = if pre_provider {
        (
            "pre_provider_cancellation",
            "runner job was cancelled before provider execution",
            "rearm the exact queued run after confirming the cancellation cause",
        )
    } else {
        (
            "runner_job_cancelled",
            "runner job was cancelled",
            "inspect retained runner cancellation evidence",
        )
    };
    RunCancellation {
        cancelled_at: record.updated_at.clone(),
        provenance: Some(json!({
            "actor": "runner",
            "cause": cause,
            "reason": reason,
            "timestamp": record.updated_at,
            "recovery_action": recovery_action,
        })),
        ..record.cancellation().cloned().unwrap_or_default()
    }
}

/// Extracts the richer inner agent-task aggregate when the terminal daemon
/// result includes one. Generic reconciliation retains a transport-only result
/// as pending; foreground explicit runner execution projects it directly.
fn terminal_runner_lifecycle_event(
    record: &AgentTaskRunRecord,
    events: &[homeboy_core::api_jobs::JobEvent],
) -> Result<
    Option<crate::agent_task_lifecycle::agent_task_lifecycle_event::AgentTaskRunPlanLifecycleEvent>,
> {
    let runner_id = record.runner_id().unwrap_or_default();
    let runner_job_id = record.runner_job_id().unwrap_or_default();
    if let Some(event) = crate::agent_task_lifecycle::agent_task_lifecycle_event::agent_task_run_plan_lifecycle_event_from_persisted_job_events(
        events,
        runner_id,
        runner_job_id,
        &record.run_id,
    )? {
        return Ok(Some(event));
    }
    Ok(crate::agent_task_lifecycle::agent_task_lifecycle_event::agent_task_run_plan_lifecycle_event_from_job_events(
        Some(events),
    ))
}

/// Project one terminal runner lifecycle event onto its durable record.
///
/// There is deliberately no ambient wrapper any more. Both callers —
/// `reconcile_runner_job_snapshot_in_store` and
/// `project_terminal_runner_result_in_store` — are rooted and already hold the
/// store whose record they are projecting, and this body commits an aggregate,
/// a record, and an artifact projection. An ambient form would exist only to let
/// a rooted caller decide from one installation's evidence and commit into
/// another's (#7505).
///
/// Mirrors `project_persisted_terminal_runner_events_in_store` exactly: the
/// aggregate path stamped onto the record, the combined aggregate-and-record
/// commit, and the terminal artifact projection all follow the injected store.
/// The artifact projection is the one that cannot be left ambient — it
/// registers controller-owned bytes under the artifact root `PathRoots` carries
/// separately from `data`, which is the cross-home artifact write #12618 found
/// (#7505).
fn project_terminal_runner_lifecycle_event_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
    event: &crate::agent_task_lifecycle::agent_task_lifecycle_event::AgentTaskRunPlanLifecycleEvent,
) -> Result<()> {
    preserve_terminal_runner_identity(record, event)?;
    validate_runner_job_snapshot(record, snapshot)?;
    validate_terminal_child_identity(record, snapshot, event)?;
    let aggregate = projected_runner_aggregate(record, &event.aggregate);
    let projection_plan = aggregate_projection_plan_from_outcomes(&aggregate);
    record_verified_lab_placement_outcome(record)?;
    if disconnected_runner_recovery_available(record) {
        let metadata = record.ensure_metadata_object();
        if let Some(failure) = metadata.remove("pre_execution_failure") {
            metadata.insert("recovered_controller_disconnect".to_string(), failure);
        }
        crate::agent_task_service::CookOutcome::retire_pre_execution_failure(&mut record.metadata);
    }
    // The aggregate is the task result. A successful enclosing daemon job only
    // proves transport completion, not task success.
    record_runner_job_terminal_metadata(
        record,
        snapshot.job.status,
        &RunnerJobTerminal::compact_from_events(&snapshot.events),
        &snapshot.events,
    );
    apply_aggregate_transition_in_store(
        lifecycle_store,
        AgentTaskAggregateTransition {
            record,
            plan: &projection_plan,
            aggregate: &aggregate,
        },
    )?;
    Ok(())
}

/// Replay terminal runner events in the same store as their aggregate and artifacts.
pub(crate) fn project_persisted_terminal_runner_events_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
) -> Result<bool> {
    let Some(runner_job_id) = record.runner_job_id() else {
        return Ok(false);
    };
    let Some(terminal) = record
        .runner_job_terminal()
        .filter(|terminal| terminal.belongs_to(runner_job_id))
    else {
        return Ok(false);
    };
    if let Some(event) = if terminal.has_uncompacted_result() {
        terminal_runner_lifecycle_event(record, &terminal.events())?
    } else {
        None
    } {
        validate_terminal_child_event_identity(record, &event)?;
        let aggregate = projected_runner_aggregate(record, &event.aggregate);
        if matches_committed_runner_aggregate(lifecycle_store, &record.run_id, &aggregate) {
            // Older records can still carry a full result after projection.
            // Recheck both the revision and aggregate under the store lock.
            if let Some(compacted) = lifecycle_store.mutate_record(&record.run_id, |stored| {
                if stored.revision != record.revision
                    || !matches_committed_runner_aggregate(
                        lifecycle_store,
                        &stored.run_id,
                        &aggregate,
                    )
                {
                    return false;
                }
                stored.compact_runner_job_result();
                true
            })? {
                *record = compacted;
            }
            return Ok(false);
        }
        let projection_plan = aggregate_projection_plan_from_outcomes(&aggregate);
        record_verified_lab_placement_outcome(record)?;
        record.compact_runner_job_result();
        record.ensure_metadata_object().insert(
            "terminal_transport_recovery".to_string(),
            json!("persisted_runner_job_events"),
        );
        apply_aggregate_transition_in_store(
            lifecycle_store,
            AgentTaskAggregateTransition {
                record,
                plan: &projection_plan,
                aggregate: &aggregate,
            },
        )?;
        return Ok(true);
    }

    // The stored projection already reached the ledger when it was observed.
    let terminal = terminal.clone();
    project_terminal_runner_pre_provider_failure_in_store(lifecycle_store, record, &terminal, &[])
}

const RUNNER_PRE_PROVIDER_FAILURE_PHASE: &str = "lab_runner_job_pre_provider";

fn project_terminal_runner_pre_provider_failure_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    record: &mut AgentTaskRunRecord,
    terminal: &RunnerJobTerminal,
    observed: &[homeboy_core::api_jobs::JobEvent],
) -> Result<bool> {
    if record.state().is_terminal() {
        return Ok(false);
    }
    let events = terminal.events();
    let Some(event) = events.iter().rev().find(|event| {
        let Some(data) = event.data.as_ref() else {
            return false;
        };
        // A worker that lost the race to drive the Cook leaves the record to
        // the live controller that owns it (#19709).
        let typed_child_failure = event.kind == homeboy_core::api_jobs::JobEventKind::Error
            && data["phase"] == "local_child_worker_failed_before_child_identity"
            && !crate::agent_task_service::is_cook_driver_contention(&data["error_details"]);
        let retryable_pre_spawn_failure = event.kind
            == homeboy_core::api_jobs::JobEventKind::Result
            && data["status"] == "failed"
            && serde_json::from_value::<homeboy_core::api_jobs::RemoteRunnerPreSpawnFailure>(
                data.clone(),
            )
            .is_ok_and(|failure| failure.retryable())
            && record.provider_handles.is_empty();
        (typed_child_failure || retryable_pre_spawn_failure)
            && event.job_id.to_string() == record.runner_job_id().unwrap_or_default()
    }) else {
        return Ok(false);
    };
    if record
        .metadata
        .pointer("/runner_result_synchronization/source")
        .and_then(Value::as_str)
        == Some("typed_runner_job_error")
        && record
            .metadata
            .pointer("/runner_result_synchronization/event_sequence")
            .and_then(Value::as_u64)
            == Some(event.sequence)
    {
        // The event has already been consumed. Report it handled so the caller
        // does not fall through and re-project the stale queued/running row.
        return Ok(true);
    }
    let data = event.data.as_ref().expect("typed runner error has data");
    let reported_code = data
        .get("error_code")
        .or_else(|| data.get("code"))
        .and_then(Value::as_str)
        .filter(|code| !code.trim().is_empty())
        .unwrap_or("internal.unexpected");
    let message = data
        .get("error")
        .and_then(Value::as_str)
        .or(event.message.as_deref())
        .unwrap_or("Lab runner job failed before provider execution");
    let mut error = Error::new(
        ErrorCode::InternalUnexpected,
        homeboy_core::redaction::redact_string(message),
        json!({
            "field": reported_code,
            "child_reported_error_code": reported_code,
            "child_command_result": {
                "schema": "homeboy/runner-job-terminal-error/v1",
                "runner_job_event_sequence": event.sequence,
                "runner_job_error": homeboy_core::redaction::redact_json(data),
            },
        }),
    )
    .with_retryable(true)
    .with_hint(format!(
        "Retry safely: homeboy agent-task retry {} --run",
        record.run_id
    ));
    error.details["pre_execution_phase"] = json!(RUNNER_PRE_PROVIDER_FAILURE_PHASE);

    let plan = lifecycle_store.read_controller_plan(&record.run_id)?;
    let failed = crate::agent_task_lifecycle::record_pre_execution_failure_in_store(
        lifecycle_store,
        &record.run_id,
        &plan,
        RUNNER_PRE_PROVIDER_FAILURE_PHASE,
        &error,
    )?;
    let sequence = event.sequence;
    if !failed.state().is_terminal() {
        if let Some(committed) = lifecycle_store.mutate_record(&failed.run_id, |stored| {
            if stored.state().is_terminal() || stored.lab_handoff() != failed.lab_handoff() {
                return RecordMutation::Skip;
            }
            annotate_runner_pre_provider_failure(stored, terminal, observed, sequence);
            RecordMutation::RenewWorkspace
        })? {
            *record = committed;
        }
        return Ok(true);
    }
    // The failure itself is already committed. Re-project the runner evidence
    // onto the stored record at its own revision, and only while it still
    // carries this pre-provider failure, so a write that landed in between is
    // neither lost nor overwritten by a stale copy (#15718).
    let projected = lifecycle_store.transition_when(&failed.run_id, |current, _| {
        let still_this_failure = current.state() == failed.state()
            && current
                .metadata
                .pointer("/pre_execution_failure/phase")
                .and_then(Value::as_str)
                == Some(RUNNER_PRE_PROVIDER_FAILURE_PHASE);
        still_this_failure.then(|| {
            let mut next = current.clone();
            annotate_runner_pre_provider_failure(&mut next, terminal, observed, sequence);
            AgentTaskTransition::CommitRecord {
                prepared: Box::new(next),
            }
        })
    })?;
    *record = match projected {
        Some(projected) => projected,
        None => lifecycle_store.read_record(&failed.run_id)?,
    };
    Ok(true)
}

/// Runner evidence for a typed pre-provider failure, applied to the record the
/// failure was committed on. A non-terminal record kept its provider candidate.
fn annotate_runner_pre_provider_failure(
    record: &mut AgentTaskRunRecord,
    terminal: &RunnerJobTerminal,
    observed: &[homeboy_core::api_jobs::JobEvent],
    event_sequence: u64,
) {
    record_runner_job_terminal_metadata(
        record,
        homeboy_core::api_jobs::JobStatus::Failed,
        terminal,
        observed,
    );
    let terminalized = record.state().is_terminal();
    let run_id = record.run_id.clone();
    let metadata = record.ensure_metadata_object();
    metadata.insert(
        "runner_result_synchronization".to_string(),
        json!({
            "state": if terminalized { "projected" } else { "candidate_preserved" },
            "runner_job_status": "failed",
            "source": "typed_runner_job_error",
            "event_sequence": event_sequence,
        }),
    );
    if !terminalized {
        return;
    }
    metadata.insert(
        "phase".to_string(),
        json!(RUNNER_PRE_PROVIDER_FAILURE_PHASE),
    );
    metadata.insert(
        "phase_activity".to_string(),
        json!("runner job failed before provider execution"),
    );
    metadata.insert("provider_state".to_string(), json!("failed"));
    metadata.insert(
        "terminal_transport_recovery".to_string(),
        json!("persisted_runner_job_error"),
    );
    metadata.insert(
        "managed_recovery".to_string(),
        json!({
            "action": "agent_task_retry",
            "command": format!("homeboy agent-task retry {run_id} --run"),
            "reason": RUNNER_PRE_PROVIDER_FAILURE_PHASE,
        }),
    );
}

/// A detached runner reports its terminal result through reconciliation rather
/// than the synchronous offload return path. Preserve the same canonical
/// placement outcome before writing the controller record.
fn record_verified_lab_placement_outcome(record: &mut AgentTaskRunRecord) -> Result<()> {
    let Some(decision) = record.execution_placement_decision().cloned() else {
        return Ok(());
    };
    // A submission stamp is a placeholder authored in the absence of routing.
    // Reconciliation holds no routing decision of its own, so it has nothing to
    // supersede the stamp with — and verifying a Lab result against a
    // placeholder that says "local" would manufacture a contradiction out of
    // missing evidence. Skip exactly as this did before the stamp existed.
    if decision.is_submission_stamp() {
        return Ok(());
    }
    let runner_id = record.runner_id().map(str::to_string).ok_or_else(|| {
        Error::validation_invalid_argument(
            "execution_placement_outcome",
            "terminal Lab runner result has no runner identity",
            Some(record.run_id.clone()),
            None,
        )
    })?;
    let outcome = decision
        .outcome(
            homeboy_lab_contract::EffectiveExecutionPlacement::Lab,
            Some(runner_id),
        )
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "execution_placement_outcome",
                "terminal Lab runner result contradicts the canonical placement decision",
                Some(record.run_id.clone()),
                None,
            )
        })?;
    record.ensure_metadata_object().insert(
        "execution_placement_outcome".to_string(),
        serde_json::to_value(outcome).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize execution placement outcome".to_string()),
            )
        })?,
    );
    Ok(())
}

/// Compare the transport snapshots and stored references by content identity,
/// without reading evidence blobs during reconciliation.
fn matches_committed_runner_aggregate(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    aggregate: &AgentTaskAggregate,
) -> bool {
    use homeboy_core::observation::store::metadata_payloads::normalize_runner_evidence_refs;

    let Ok(mut stored) = lifecycle_store.read_aggregate(run_id) else {
        return false;
    };
    let mut incoming = aggregate.clone();
    for outcome in stored.outcomes.iter_mut().chain(&mut incoming.outcomes) {
        normalize_runner_evidence_refs(&mut outcome.metadata);
    }
    stored == incoming
}

fn projected_runner_aggregate(
    record: &AgentTaskRunRecord,
    aggregate: &AgentTaskAggregate,
) -> AgentTaskAggregate {
    let mut aggregate = aggregate.clone();
    crate::agent_task_lifecycle::project_runner_evidence_refs(record, &mut aggregate);
    aggregate
}

fn preserve_terminal_runner_identity(
    record: &mut AgentTaskRunRecord,
    event: &crate::agent_task_lifecycle::agent_task_lifecycle_event::AgentTaskRunPlanLifecycleEvent,
) -> Result<()> {
    let identity = &event.identity;
    // An accepted Lab handoff owns the identity of a handed-off run; metadata
    // records it only for runs without one.
    if CookRunState::accepted_lab_handoff(record)
        || identity.runner_id.trim().is_empty()
        || identity.runner_job_id.trim().is_empty()
        || identity.run_id.as_deref() != Some(record.run_id.as_str())
        || identity.persisted_run_id.as_deref() != Some(record.run_id.as_str())
    {
        return Ok(());
    }

    let metadata = record.ensure_metadata_object();
    if metadata
        .get("runner_id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        metadata.insert("runner_id".to_string(), json!(identity.runner_id));
    }
    if metadata
        .get("runner_job_id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        metadata.insert("runner_job_id".to_string(), json!(identity.runner_job_id));
    }
    Ok(())
}

fn merge_live_provider_handles(
    record: &mut AgentTaskRunRecord,
    events: &[homeboy_core::api_jobs::JobEvent],
) {
    for handle in events.iter().filter_map(|event| {
        event
            .data
            .as_ref()
            .and_then(|data| {
                data.pointer("/metadata/provider_handle")
                    .or_else(|| data.get("provider_handle"))
            })
            .and_then(provider_handle_from_value)
    }) {
        if record
            .provider_handles
            .iter()
            .any(|existing| existing.provider_run_id == handle.run_id)
        {
            continue;
        }
        record.provider_handles.push(AgentTaskRunProviderHandle {
            kind: handle.kind,
            task_id: handle.task_id,
            backend: handle.backend,
            provider_run_id: handle.run_id,
            stream_uri: handle.stream_uri,
            state: Some(ControlPlaneState::Running),
            metadata: handle.metadata,
        });
    }
}

pub(crate) fn validate_runner_job_snapshot(
    record: &AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
) -> Result<()> {
    // Build the canonical run/runner/job identity the controller expects, so
    // this validator names the same tuple as every other handoff-identity site
    // (`validate_terminal_child_identity`, `accepted_lab_runner_handoff_identity`,
    // …). This is a snapshot-scoped check: only the `runner_job_id` field is
    // compared against the daemon snapshot; the run/runner fields are carried
    // for diagnostics and mismatch descriptions.
    let expected = homeboy_core::lab_contract::RunnerJobIdentity::new(
        record.run_id.as_str(),
        record.runner_id().unwrap_or_default(),
        record.runner_job_id().unwrap_or_default(),
    );
    // Distinguish "controller job identity not yet established" from a genuine
    // mismatch. When the controller has never persisted an accepted runner job
    // id, the job field is empty and comparing a valid runner snapshot UUID
    // against it would spuriously reject it as a mismatch (issue #9240: "runner
    // snapshot job <uuid> does not match controller job " — the blank trailing
    // value is the missing-identity signal, not a mismatch). This is scoped to
    // the runner-job field alone (matching the pre-migration `runner_job_id()`
    // guard); callers must bind or propagate the accepted Lab job id before
    // validation, so the absence is surfaced as its own diagnostic instead of
    // being presented as a runner mismatch and classified non-retryable.
    if expected.runner_job_id.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            "runner_job_id",
            format!(
                "controller run has no accepted runner job identity to validate runner snapshot job {} against; \
                 the accepted Lab handoff job id must be bound before snapshot validation",
                snapshot.job.id
            ),
            Some(record.run_id.clone()),
            None,
        ));
    }
    if expected.runner_job_id == snapshot.job.id.to_string() {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        "runner_job_id",
        format!(
            "runner snapshot job {} does not match controller job {}",
            snapshot.job.id, expected.runner_job_id
        ),
        Some(record.run_id.clone()),
        None,
    ))
}

fn validate_terminal_child_identity(
    record: &AgentTaskRunRecord,
    snapshot: &homeboy_core::api_jobs::RunnerJobLogSnapshot,
    event: &crate::agent_task_lifecycle::agent_task_lifecycle_event::AgentTaskRunPlanLifecycleEvent,
) -> Result<()> {
    validate_terminal_child_event_identity(record, event)?;
    if snapshot.job.id.to_string() == record.runner_job_id().unwrap_or_default() {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        "runner_lifecycle_identity",
        "terminal runner child lifecycle event does not match its controller run, persisted run, runner, and job identity",
        Some(record.run_id.clone()),
        None,
    ))
}

fn validate_terminal_child_event_identity(
    record: &AgentTaskRunRecord,
    event: &crate::agent_task_lifecycle::agent_task_lifecycle_event::AgentTaskRunPlanLifecycleEvent,
) -> Result<()> {
    // Canonical run/runner/job identity the controller expects, and the identity
    // the terminal event carries (built from its *persisted* run id). Comparing
    // via the shared `RunnerJobIdentity` keeps the runner/job/run tuple check in
    // lockstep with every other handoff-identity site.
    let expected = homeboy_core::lab_contract::RunnerJobIdentity::new(
        record.run_id.as_str(),
        record.runner_id().unwrap_or_default(),
        record.runner_job_id().unwrap_or_default(),
    );
    let event_identity = homeboy_core::lab_contract::RunnerJobIdentity::new(
        event.identity.persisted_run_id.clone().unwrap_or_default(),
        event.identity.runner_id.clone(),
        event.identity.runner_job_id.clone(),
    );
    // Beyond the run/runner/job tuple, the terminal event must also agree on the
    // raw transport run id (not just the persisted run id).
    if expected.matches(&event_identity)
        && event.identity.run_id.as_deref() == Some(record.run_id.as_str())
    {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        "runner_lifecycle_identity",
        "terminal runner child lifecycle event does not match its controller run, persisted run, runner, and job identity",
        Some(record.run_id.clone()),
        None,
    ))
}

pub(crate) fn aggregate_projection_plan(
    plan: &AgentTaskPlan,
    aggregate: &AgentTaskAggregate,
) -> AgentTaskPlan {
    if aggregate.outcomes.iter().all(|outcome| {
        plan.tasks
            .iter()
            .any(|task| task.task_id == outcome.task_id)
    }) {
        return plan.clone();
    }
    aggregate_projection_plan_from_outcomes(aggregate)
}

fn aggregate_projection_plan_from_outcomes(aggregate: &AgentTaskAggregate) -> AgentTaskPlan {
    let tasks = aggregate
        .outcomes
        .iter()
        .map(|outcome| AgentTaskRequest {
            schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
            task_id: outcome.task_id.clone(),
            group_key: Some("runner-child".to_string()),
            parent_plan_id: None,
            executor: AgentTaskExecutor {
                backend: outcome
                    .metadata
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("runner-child")
                    .to_string(),
                selector: None,
                runtime_selection: None,
                required_capabilities: Vec::new(),
                secret_env: Vec::new(),
                model: None,
                config: Value::Null,
            },
            instructions: outcome.summary.clone().unwrap_or_default(),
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
            metadata: outcome.metadata.clone(),
        })
        .collect();
    AgentTaskPlan::new(&aggregate.plan_id, tasks)
}
