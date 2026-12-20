use super::promotion_state::{
    GateRestarts, PromotionGateJob, PromotionGateKey, PublicationReverificationProgress,
};
use super::PromotionProgress;
use super::SealedWrite;
use super::*;
use homeboy_control_plane_contract::{
    ControlPlaneError, ControlPlaneErrorClass, ControlPlaneEventAppendRequest,
    ControlPlaneEventSource, RunId, TaskId, CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA,
    CONTROL_PLANE_EVENT_DATA_MAX_BYTES,
};
use homeboy_core::cook_status::GateVerdict;
use homeboy_core::observation::PreparedControlPlaneEventAppend;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const PROMOTION_PROGRESS_OUTPUT_TAIL_MAX_BYTES: usize = 8 * 1024;

pub(crate) fn prepared_unreceipted_action_events(
    record: &AgentTaskRunRecord,
    store: &homeboy_core::observation::ObservationStore,
    receipts: &BTreeSet<String>,
    ledger: &[homeboy_control_plane_contract::ControlPlaneEvent],
) -> Result<Vec<PreparedControlPlaneEventAppend>> {
    let run = RunId::new(&record.run_id).map_err(|error| {
        Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(record.run_id.clone()),
            None,
        )
    })?;
    let mut events = Vec::new();
    let claims = record
        .metadata
        .get("cook_operation_claims")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|claim| {
            claim["operation_key"]
                .as_str()
                .is_some_and(|key| key.starts_with("control-plane-action:"))
        });
    for claim in claims {
        let operation_key = claim["operation_key"].as_str().expect("filtered claim key");
        // Action ownership outlives the retained event payloads.
        if let Some((_, effect_id)) = operation_key
            .strip_prefix("control-plane-action:")
            .and_then(|key| key.split_once(':'))
        {
            if store
                .control_plane_effect_status(&homeboy_control_plane_contract::EffectId(
                    effect_id.to_string(),
                ))?
                .is_some_and(|effect| effect.intent.resource.run == run)
            {
                continue;
            }
        }
        if canonical_action_events_own_operation(operation_key, ledger) {
            continue;
        }
        // New leases have a durable identity; historical claims keep their old
        // receipt keys so migration does not duplicate already recorded actions.
        let event_identity = claim["event_identity"]
            .as_str()
            .map(|identity| format!("{}\0{operation_key}\0{identity}", record.run_id))
            .unwrap_or_else(|| operation_key.to_string());
        let accepted_key =
            crate::orchestration::action_event_idempotency_key(&event_identity, "action.accepted");
        if !receipts.contains(&homeboy_engine_primitives::content_hash::sha256_hex(
            accepted_key.as_bytes(),
        )) {
            events.push(prepare_request(
                &run,
                record,
                action_claim_request(
                    &event_identity,
                    "action.accepted",
                    claim["leased_at"].as_str().map(str::to_string),
                    homeboy_core::redaction::redact_json(&json!({
                        "operation_key": claim["operation_key"],
                        "request": claim["intent"],
                    })),
                )?,
            )?);
        }
        let Some(result) = claim.get("result") else {
            continue;
        };
        let kind = match result["outcome"].as_str() {
            Some("already_satisfied") => "action.already_satisfied",
            Some("failed") => "action.failed",
            _ => "action.succeeded",
        };
        let terminal_key =
            crate::orchestration::action_event_idempotency_key(&event_identity, kind);
        if receipts.contains(&homeboy_engine_primitives::content_hash::sha256_hex(
            terminal_key.as_bytes(),
        )) {
            continue;
        }
        let mut terminal_data = result.clone();
        if let Some(data) = terminal_data.as_object_mut() {
            data.insert("operation_key".to_string(), json!(operation_key));
        }
        events.push(prepare_request(
            &run,
            record,
            action_claim_request(
                &event_identity,
                kind,
                claim["completed_at"].as_str().map(str::to_string),
                homeboy_core::redaction::redact_json(&terminal_data),
            )?,
        )?);
    }
    Ok(events)
}

pub(crate) fn prepared_progress_events(
    record: &AgentTaskRunRecord,
    aggregate: Option<&AgentTaskAggregate>,
) -> Result<Vec<PreparedControlPlaneEventAppend>> {
    let run = RunId::new(&record.run_id).map_err(|error| {
        Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(record.run_id.clone()),
            None,
        )
    })?;
    let mut events = Vec::new();
    if aggregate.is_none() {
        for task in &record.tasks {
            events.push(prepare_request(
                &run,
                record,
                progress_request(
                    &format!("submit\0{}\0{}", record.run_id, task.task_id),
                    "task.state_changed",
                    "agent-task",
                    Some(task.task_id.as_str()),
                    None,
                    json!({
                        "state": ControlPlaneState::Queued,
                        "message": "task submitted",
                        "progress": { "attempt": 1 },
                        "source_schema": AGENT_TASK_AGGREGATE_SCHEMA,
                    }),
                )?,
            )?);
        }
    }
    if let Some(executions) = record
        .metadata
        .get("provider_executions")
        .and_then(Value::as_array)
    {
        for execution in executions {
            if let Some(request) = provider_execution_request(record, execution)? {
                events.push(prepare_request(&run, record, request)?);
            }
        }
    }
    if let Some(aggregate) = aggregate {
        for (index, event) in aggregate.events.iter().enumerate() {
            events.push(prepare_request(
                &run,
                record,
                progress_request(
                    &aggregate_event_identity(&record.run_id, &aggregate.events, index),
                    "task.state_changed",
                    "agent-task",
                    Some(event.task_id.as_str()),
                    None,
                    json!({
                        "state": event.state,
                        "message": event.message.clone().map(|message| bounded_event_message(
                            message,
                            "aggregate message",
                            "the run aggregate",
                        )),
                        "progress": { "attempt": event.attempt },
                        "source_schema": AGENT_TASK_AGGREGATE_SCHEMA,
                    }),
                )?,
            )?);
        }
    }
    // Runner events come from the snapshot this write projects; the record
    // stores only their bounded terminal projection (#20498).
    for event in record.observed_runner_job_events() {
        if let Some(request) = runner_job_event_request(record, event)? {
            events.push(prepare_request(&run, record, request)?);
        }
    }
    for request in gate_lifecycle_requests(record)? {
        events.push(prepare_request(&run, record, request)?);
    }
    // The receipt is minted only by the commit that cancels the run; the
    // single write path refuses provenance on any other state (#15718).
    if let Some(provenance) = record
        .metadata
        .get("cancellation_provenance")
        .and_then(Value::as_object)
        .filter(|_| record.state() == RunExecutionState::Cancelled)
    {
        events.push(prepare_provenance_event(
            &run,
            record,
            "run.cancelled",
            "cancellation",
            provenance,
        )?);
    }
    Ok(events)
}

/// Where a gate process sits in its promotion round: `gate 2/3` of the
/// declared gates, and whether it is the immutable-base replay of a failed
/// gate rather than the candidate's own run (#19676).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PromotionGatePosition {
    /// One-based position among the declared gates, when the command is one.
    pub ordinal: Option<usize>,
    /// Number of declared gates in the round.
    pub total: usize,
    /// The process replays a failed gate on the immutable base.
    pub base_replay: bool,
}

pub fn record_promotion_progress_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    phase: &str,
    gate: Option<&str>,
    detail: Option<&str>,
    output_tail: Option<&str>,
) -> Result<()> {
    write_promotion_progress_in_store(
        lifecycle_store,
        run_id,
        phase,
        gate,
        detail,
        output_tail,
        None,
        None,
        None,
    )
}

/// Open `run_id`'s promotion progress as a publication re-verification of
/// the candidate on the moved target `target_sha`, placed on `lab_runner`.
/// The gate progress that follows carries it until the gates close it.
pub(crate) fn begin_publication_reverification_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    target_sha: &str,
    lab_runner: Option<&str>,
) -> Result<()> {
    record_promotion_progress_in_store(
        lifecycle_store,
        run_id,
        "reverification",
        None,
        Some("re-verifying gates on the moved target"),
        None,
    )?;
    let reverification = PublicationReverificationProgress {
        target_sha: target_sha.to_owned(),
        lab_runner: lab_runner.map(str::to_owned),
        started_at: now_timestamp(),
    };
    lifecycle_store.advance_when(
        run_id,
        AgentTaskAdvance::PromotionProgress,
        |record, write| {
            let Some(progress) = record
                .promotion_progress_mut(write)
                .filter(|progress| progress.active)
            else {
                return false;
            };
            progress.publication_reverification = Some(reverification.clone());
            true
        },
    )?;
    Ok(())
}

/// Whether `record` is settled while its promotion progress still reads
/// active although no live owner carries it (#20411): its promotion owner is
/// dead or no longer recorded, and no live continuation claims it. Nothing carries that
/// promotion any more, so its progress is closed: on the terminal transition
/// that settles the run, and by the sweep that finds a settled run whose
/// owner died later.
pub(crate) fn orphaned_promotion_progress(record: &AgentTaskRunRecord) -> bool {
    // The live-phase verdict owns "is anything carrying this": a live
    // continuation claim, or a live promotion or runner owner.
    record.state().is_terminal()
        && record.active_promotion_progress().is_some()
        && super::cook_live_phase(record).is_some_and(|live| !live.owner_live)
}

/// Mark `record`'s active promotion progress ended with `detail`. Returns
/// whether it was active.
pub(crate) fn close_promotion_progress(
    record: &mut AgentTaskRunRecord,
    write: &SealedWrite,
    detail: &str,
) -> bool {
    let Some(progress) = record
        .promotion_progress_mut(write)
        .filter(|progress| progress.active)
    else {
        return false;
    };
    progress.active = false;
    progress.phase = "terminal".into();
    progress.detail = Some(detail.to_owned());
    progress.updated_at = Some(now_timestamp());
    true
}

/// Close `run_id`'s active promotion progress when `ended` holds for the
/// stored record. Returns whether it closed anything.
pub(crate) fn end_promotion_progress_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    detail: &str,
    ended: impl Fn(&AgentTaskRunRecord) -> bool,
) -> Result<bool> {
    let closed = lifecycle_store.advance_when(
        run_id,
        AgentTaskAdvance::PromotionProgress,
        |record, write| {
            if !ended(record) || !close_promotion_progress(record, write, detail) {
                return false;
            }
            record.updated_at = Some(now_timestamp());
            true
        },
    )?;
    Ok(closed.is_some())
}

/// Run `operation` under `supervision`, whose callbacks record `run_id`'s
/// durable promotion progress, and close that progress however the operation
/// ends: passed, failed or cancelled (#20411). Progress another process took
/// over since is left to that process.
pub(crate) fn with_durable_promotion_progress<T>(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    supervision: crate::agent_task_gate::GateSupervision,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let store = lifecycle_store.clone();
    let owner = run_id.to_owned();
    let submitted = std::rc::Rc::new(move |runner: &str, job: &str, child: &str| {
        store.advance_when(&owner, AgentTaskAdvance::PromotionProgress, |record, _| {
            record.owned_gate_jobs.insert(
                job.to_owned(),
                super::records::OwnedGateJob {
                    runner_id: runner.to_owned(),
                    child_run_id: child.to_owned(),
                },
            );
            true
        })?;
        Ok(())
    });
    let result =
        crate::agent_task_gate::execution_start::with_owned_job_submission(submitted, || {
            crate::agent_task_promotion::with_gate_supervision(supervision, operation)
        });
    let detail = match &result {
        Ok(_) => "promotion gates finished".to_string(),
        Err(error) => format!("promotion gates stopped: {}", error.message),
    };
    let closed = end_promotion_progress_in_store(lifecycle_store, run_id, &detail, |record| {
        record
            .run_owner(super::RunOwnerRole::Promotion)
            .and_then(super::StoredRunOwner::pid)
            == Some(std::process::id())
    });
    let value = result?;
    closed?;
    Ok(value)
}

/// How often a running gate's heartbeat reaches the lifecycle store. A
/// durable heartbeat is liveness evidence read against
/// [`super::cook_liveness::COOK_CONTINUATION_STALL_SECONDS`]; the gate
/// supervisor ticks every few seconds to watch its own deadlines. Persisting
/// every tick rewrote the whole run record under the store lock and appended
/// an event, so a few dozen concurrent Cooks serialized every lifecycle
/// writer, `status` included, behind their heartbeats.
pub(crate) const PROMOTION_HEARTBEAT_PERSIST_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(60);
const _: () = assert!(
    PROMOTION_HEARTBEAT_PERSIST_INTERVAL.as_secs() * 2
        < super::cook_liveness::COOK_CONTINUATION_STALL_SECONDS
);

/// Decides which supervisor heartbeats of one promotion persist: the first,
/// one per [`PROMOTION_HEARTBEAT_PERSIST_INTERVAL`], and any that names a
/// newly accepted runner job, so status still shows the job at once.
#[derive(Debug, Default)]
pub(crate) struct PromotionHeartbeatThrottle {
    last: Option<(std::time::Instant, Option<String>)>,
}

impl PromotionHeartbeatThrottle {
    pub(crate) fn due(&mut self, runner_job_id: Option<&str>, now: std::time::Instant) -> bool {
        let due = self.last.as_ref().is_none_or(|(at, job)| {
            job.as_deref() != runner_job_id
                || now.saturating_duration_since(*at) >= PROMOTION_HEARTBEAT_PERSIST_INTERVAL
        });
        if due {
            self.last = Some((now, runner_job_id.map(str::to_string)));
        }
        due
    }
}

/// Supervision under the declared gate budgets that records each gate start
/// and throttled heartbeat, with its Lab job and admission wait, as `run_id`'s
/// durable promotion progress. It cancels nothing; callers that own a
/// cancellation signal replace `is_cancelled`.
pub(crate) fn durable_progress_gate_supervision(
    store: &AgentTaskLifecycleStore,
    gates: &crate::agent_task_gate::VerifyGateOptions,
    run_id: &str,
) -> crate::agent_task_gate::GateSupervision {
    let mut supervision = gates.declared_supervision();
    supervision.on_spawn = std::sync::Arc::new({
        let run_id = run_id.to_string();
        let store = store.clone();
        let gates = gates.clone();
        move |_, command| {
            record_promotion_gate_start_in_store(
                &store,
                &run_id,
                command,
                gates.gate_position(command),
            )
        }
    });
    supervision.on_heartbeat = std::sync::Arc::new({
        let run_id = run_id.to_string();
        let store = store.clone();
        let throttle = std::sync::Mutex::new(PromotionHeartbeatThrottle::default());
        move |status| {
            let due = throttle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .due(status.runner_job_id.as_deref(), std::time::Instant::now());
            if !due {
                return Ok(());
            }
            record_promotion_gate_heartbeat_in_store(&store, &run_id, status)
        }
    });
    supervision
}

/// Record a gate heartbeat with its accepted Lab job, if any.
pub(crate) fn record_promotion_gate_heartbeat_in_store(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    status: &crate::agent_task_gate::AgentTaskGateLiveStatus,
) -> Result<()> {
    write_promotion_progress_in_store(
        store,
        run_id,
        "gate",
        None,
        Some(&status.progress_detail()),
        Some(&status.output_tail),
        None,
        status
            .runner_job_id
            .as_deref()
            .map(|job| (job, status.lab_run_id.as_deref())),
        status.admission_wait.as_ref(),
    )
}

/// Record a gate process start with its position in the round, so status
/// can say `gate 2/3 npm test, base replay` while the gate runs (#19676).
pub fn record_promotion_gate_start_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    command: &str,
    position: PromotionGatePosition,
) -> Result<()> {
    write_promotion_progress_in_store(
        lifecycle_store,
        run_id,
        "gate",
        Some(command),
        Some("gate process started"),
        None,
        Some(position),
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_promotion_progress_in_store(
    lifecycle_store: &AgentTaskLifecycleStore,
    run_id: &str,
    phase: &str,
    gate: Option<&str>,
    detail: Option<&str>,
    output_tail: Option<&str>,
    position: Option<PromotionGatePosition>,
    runner_job: Option<(&str, Option<&str>)>,
    admission_wait: Option<&crate::agent_task_gate::GateAdmissionWait>,
) -> Result<()> {
    let output_tail = output_tail.map(bound_promotion_progress_output);
    let mut gate_restarted = None;
    let record = lifecycle_store
        .advance_when(
            run_id,
            AgentTaskAdvance::PromotionProgress,
            |record, write| {
                let now = now_timestamp();
                let previous = record.active_promotion_progress();
                // A heartbeat continues the gate its phase last started.
                let continued = previous.filter(|progress| progress.phase == phase);
                let gate = gate
                    .map(str::to_owned)
                    .or_else(|| continued.and_then(|p| p.gate.clone()));
                let gate_started = position.is_some();
                let same_gate = continued.filter(|p| p.gate == gate);
                let position = position.or_else(|| same_gate.and_then(|p| p.gate_position));
                let phase_started_at = same_gate
                    .filter(|p| !gate_started && p.gate_position == position)
                    .and_then(|p| p.phase_started_at.clone())
                    .unwrap_or_else(|| now.clone());
                let started_at = previous
                    .and_then(|p| p.started_at.clone())
                    .unwrap_or_else(|| now.clone());
                // The pass deadline counts execution only (#20227).
                let mut execution_clock = previous
                    .map(|p| p.execution_clock.clone())
                    .unwrap_or_default();
                execution_clock.observe(admission_wait.is_some(), chrono::Utc::now());
                let (runner_job_id, lab_run_id) = runner_job.unzip();
                let (gate_job, restarts, restarted) = observe_gate_runner_job(
                    previous,
                    PromotionGateKey {
                        command: gate.clone(),
                        position,
                        lab_run_id: lab_run_id.flatten().map(str::to_owned),
                    },
                    gate_started,
                    runner_job_id,
                    &now,
                );
                gate_restarted = restarted;
                let progress = PromotionProgress {
                    active: phase != "terminal",
                    phase: phase.to_owned(),
                    gate,
                    gate_position: position,
                    runner_job_id: runner_job_id.map(str::to_owned),
                    admission_wait: admission_wait.cloned(),
                    detail: detail.map(str::to_owned),
                    output_tail: output_tail.clone(),
                    started_at: Some(started_at),
                    phase_started_at: Some(phase_started_at),
                    updated_at: Some(now.clone()),
                    execution_clock,
                    gate_runner_job: Some(gate_job),
                    gate_restarts: restarts,
                    publication_reverification: previous
                        .and_then(|p| p.publication_reverification.clone()),
                };
                record.set_promotion_progress(write, Some(progress));
                record.hand_run_owner_to_current_process(write, super::RunOwnerRole::Promotion);
                record.updated_at = Some(now);
                true
            },
        )?
        .ok_or_else(|| Error::internal_unexpected("promotion progress record was unchanged"))?;
    let run = RunId::new(&record.run_id).map_err(|error| {
        Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(record.run_id.clone()),
            None,
        )
    })?;
    let kind = if phase == "gate" && detail == Some("gate process started") {
        "gate.started"
    } else if phase == "gate" {
        "gate.heartbeat"
    } else {
        "promotion.progress"
    };
    let request = progress_request(
        &format!("promotion\0{}\0{}\0{}", record.run_id, kind, Uuid::new_v4()),
        kind,
        "agent-task-promotion",
        record.tasks.first().map(|task| task.task_id.as_str()),
        None,
        json!({
            "state": ControlPlaneState::Running,
            "message": detail,
            "phase": phase,
            "gate": gate.or_else(|| {
                record
                    .promotion_progress()
                    .and_then(|p| p.gate.as_deref())
            }),
            "heartbeat_at": record.updated_at,
            "output_tail": output_tail,
        }),
    )?;
    let mut requests = vec![request];
    if let Some(restart) = gate_restarted {
        requests.push(progress_request(
            &format!(
                "promotion\0{}\0gate.restarted\0{}",
                record.run_id, restart["new_runner_job_id"]
            ),
            "gate.restarted",
            "agent-task-promotion",
            record.tasks.first().map(|task| task.task_id.as_str()),
            None,
            json!({
                "state": ControlPlaneState::Running,
                "message": restart["message"],
                "gate_restarted": restart,
            }),
        )?);
    }
    let observation = lifecycle_store.open_observation_initialized()?;
    for request in requests {
        let prepared = prepare_request(&run, &record, request)?;
        observation
            .append_control_plane_event(
                &run,
                &prepared.request,
                &prepared.idempotency_digest,
                &prepared.request_digest,
            )
            .map_err(|error| Error::internal_unexpected(error.to_string()))?;
    }
    Ok(())
}

/// The runner job carrying the current gate, and the one `gate_restarted`
/// record when a different job replaces it for the same gate of the same
/// pass (#20227). A gate is its command and its position, so a base replay
/// is a different gate rather than a restart. Returns the job to carry, the
/// pass's restart summary, and the restart this observation records.
fn observe_gate_runner_job(
    previous: Option<&PromotionProgress>,
    gate: PromotionGateKey,
    gate_started: bool,
    runner_job_id: Option<&str>,
    now: &str,
) -> (PromotionGateJob, GateRestarts, Option<Value>) {
    let mut restarts = previous
        .map(|p| p.gate_restarts.clone())
        .unwrap_or_default();
    let carried = previous
        .and_then(|p| p.gate_runner_job.as_ref())
        .filter(|job| job.gate == gate);
    let old_job = carried.and_then(|job| job.job_id.as_deref());
    let attempt = carried.map_or(1, |job| job.attempt);
    let rerun = carried.is_some_and(|job| job.rerun || gate_started);
    // A known Lab submission is the logical execution. Following its
    // successor is neither a new execution nor a restart. Distinct Lab
    // submissions (another gate, base replay or retry) never share this key.
    let restarted = match (old_job, runner_job_id) {
        (_, _) if gate.lab_run_id.is_some() => None,
        (Some(old), Some(new)) if old != new => {
            let (reason, cause) = if rerun {
                (
                    "gate_rerun",
                    "the gate started again in the same promotion pass",
                )
            } else {
                (
                    "runner_job_replaced",
                    "the runner job changed while the gate ran",
                )
            };
            let label = gate.command.as_deref().unwrap_or("deterministic gate");
            Some(json!({
                "event": "gate_restarted",
                "attempt": attempt + 1,
                "gate": gate.command,
                "gate_position": gate.position,
                "old_runner_job_id": old,
                "new_runner_job_id": new,
                "reason": reason,
                "message": format!(
                    "gate `{label}` restarted (attempt {}): runner job {old} -> {new}; {cause}",
                    attempt + 1
                ),
                "at": now,
            }))
        }
        _ => None,
    };
    if let Some(restart) = &restarted {
        restarts.count += 1;
        restarts.last = Some(restart.clone());
    }
    // `rerun` remembers a gate restart until the next job is observed.
    let job_id = runner_job_id.or(old_job).map(str::to_owned);
    let job = PromotionGateJob {
        gate,
        attempt: attempt + u64::from(restarted.is_some()),
        rerun: restarted.is_none() && (job_id.is_none() || old_job.is_some()) && rerun,
        job_id,
    };
    (job, restarts, restarted)
}

/// Control-plane event data is bounded at 64 KiB. Gate subprocess capture is
/// bounded independently, but a long final line can still fill that budget
/// once the heartbeat envelope is added. Keep the durable heartbeat useful
/// without allowing diagnostic output to abort the gate itself.
fn bound_promotion_progress_output(output: &str) -> String {
    if output.len() <= PROMOTION_PROGRESS_OUTPUT_TAIL_MAX_BYTES {
        return output.to_string();
    }
    let start = output.len() - PROMOTION_PROGRESS_OUTPUT_TAIL_MAX_BYTES;
    let start = output
        .char_indices()
        .find(|(index, _)| *index >= start)
        .map(|(index, _)| index)
        .unwrap_or(0);
    format!("[output truncated]\n{}", &output[start..])
}

/// The phase that failed a run is absent from its own log whenever a
/// promotion runs deterministic gates: the recorded promotion reports were
/// durable evidence, but no gate start, per-gate result, or terminal event
/// ever reached the control-plane event stream (#14735). Every promotion
/// checkpoint that reached the gate phase is projected here, so `agent-task
/// logs` carries the same gate lifecycle regardless of whether promotion ran
/// inline or was resumed later.
fn gate_lifecycle_requests(
    record: &AgentTaskRunRecord,
) -> Result<Vec<ControlPlaneEventAppendRequest>> {
    let promotions: Vec<Value> =
        match crate::agent_task_service::recorded_promotion_history(&record.metadata)?
            .filter(|promotions| !promotions.is_empty())
        {
            Some(promotions) => promotions,
            None => crate::agent_task_service::recorded_promotion_report(&record.metadata)?
                .into_iter()
                .collect(),
        };
    let task_id = record
        .tasks
        .first()
        .map(|task| task.task_id.clone())
        .filter(|task_id| !task_id.is_empty());
    let mut requests = Vec::new();
    for (index, promotion) in promotions.iter().enumerate() {
        requests.extend(gate_lifecycle_requests_for_promotion(
            record,
            promotion,
            index,
            task_id.as_deref(),
        )?);
    }
    Ok(requests)
}

fn gate_lifecycle_requests_for_promotion(
    record: &AgentTaskRunRecord,
    promotion: &Value,
    promotion_index: usize,
    task_id: Option<&str>,
) -> Result<Vec<ControlPlaneEventAppendRequest>> {
    let Some(status) = promotion.get("status").and_then(Value::as_str) else {
        return Ok(Vec::new());
    };
    // A gate phase never ran for these statuses: the patch was never applied
    // (`dry_run`) or verification has not completed yet (`verification_pending`).
    if matches!(status, "dry_run" | "verification_pending") {
        return Ok(Vec::new());
    }
    let Some(gates) = promotion
        .get("deterministic_gates")
        .or_else(|| promotion.get("gate_results"))
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let task_id = task_id
        .or_else(|| promotion.pointer("/source/task_id").and_then(Value::as_str))
        .unwrap_or("promotion");
    let mut requests = Vec::new();
    // An empty gate list has not started any gate execution.
    if !gates.is_empty() {
        requests.push(progress_request(
            &format!("gate\0{}\0{promotion_index}\0started", record.run_id),
            "gate.started",
            "agent-task-gate",
            Some(task_id),
            None,
            json!({
                "state": ControlPlaneState::Running,
                "message": format!("running {} deterministic gate(s)", gates.len()),
                "progress": { "attempt": promotion_index as u32 + 1 },
                "promotion_index": promotion_index,
                "gate_count": gates.len(),
            }),
        )?);
    }
    for (gate_index, gate) in gates.iter().enumerate() {
        let gate_status = gate.get("status").and_then(Value::as_str).unwrap_or("");
        let gate_passed = matches!(gate_status, "succeeded" | "passed" | "skipped");
        let gate_name = gate_display_name(gate);
        requests.push(progress_request(
            &format!(
                "gate\0{}\0{promotion_index}\0result\0{gate_index}",
                record.run_id
            ),
            "gate.result",
            "agent-task-gate",
            Some(task_id),
            None,
            json!({
                "state": if gate_passed { ControlPlaneState::Running } else { ControlPlaneState::Failed },
                "message": format!("gate `{gate_name}` {gate_status}"),
                "progress": { "attempt": promotion_index as u32 + 1 },
                "promotion_index": promotion_index,
                "gate_index": gate_index,
                "gate": gate_name,
                "status": gate_status,
                "output": gate_output_reference(gate),
            }),
        )?);
    }
    // Typed, so both historical spellings of a no-patch gate failure count.
    use crate::agent_task_promotion::AgentTaskPromotionStatus as Status;
    let gate_phase_failed = matches!(
        serde_json::from_value(Value::String(status.to_string())),
        Ok(Status::Gate(GateVerdict::GateFailed) | Status::Gate(GateVerdict::NoChangesGateFailed))
    );
    requests.push(progress_request(
        &format!("gate\0{}\0{promotion_index}\0terminal", record.run_id),
        if gate_phase_failed {
            "gate.failed"
        } else {
            "gate.completed"
        },
        "agent-task-gate",
        Some(task_id),
        None,
        json!({
            "state": if gate_phase_failed { ControlPlaneState::Failed } else { ControlPlaneState::Succeeded },
            "message": format!("deterministic gate phase {status}"),
            "progress": { "attempt": promotion_index as u32 + 1 },
            "promotion_index": promotion_index,
            "status": status,
        }),
    )?);
    Ok(requests)
}

/// Best-effort human name for a gate report: its recorded reviewer-facing
/// `label` (see `agent_task_gate::gate_label`), else its positional `id`.
/// The real `AgentTaskGateReport` has no `name` field, only `id` and a
/// `command` array, with any failure detail nested under `failure_evidence`.
fn gate_display_name(gate: &Value) -> String {
    gate.get("label")
        .and_then(Value::as_str)
        .or_else(|| gate.get("id").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| gate.get("name").and_then(Value::as_str).map(str::to_string))
        .or_else(|| {
            gate.pointer("/failure_evidence/command")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            gate.get("command").and_then(|command| match command {
                Value::String(command) => Some(command.clone()),
                Value::Array(parts) => {
                    let joined = parts
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ");
                    (!joined.is_empty()).then_some(joined)
                }
                _ => None,
            })
        })
        .unwrap_or_else(|| "deterministic gate".to_string())
}

/// A resolvable reference to the gate's own output: bounded excerpts rather
/// than the full transcript, since events are retained durably.
fn gate_output_reference(gate: &Value) -> Value {
    const MAX_EXCERPT: usize = 4096;
    let bounded = |value: &Value| -> Option<String> {
        value.as_str().map(|text| {
            if text.len() > MAX_EXCERPT {
                format!("{}…", &text[..text.floor_char_boundary(MAX_EXCERPT)])
            } else {
                text.to_string()
            }
        })
    };
    json!({
        "command": gate.pointer("/failure_evidence/command").or_else(|| gate.get("command")),
        "exit_code": gate.pointer("/failure_evidence/exit_code").or_else(|| gate.get("exit_code")),
        "summary": gate.pointer("/failure_evidence/summary"),
        "stdout_tail": gate.pointer("/failure_evidence/stdout_tail").and_then(bounded)
            .or_else(|| gate.get("stdout").and_then(bounded)),
        "stderr_tail": gate.pointer("/failure_evidence/stderr_tail").and_then(bounded)
            .or_else(|| gate.get("stderr").and_then(bounded)),
    })
}

fn prepare_request(
    run: &RunId,
    record: &AgentTaskRunRecord,
    request: ControlPlaneEventAppendRequest,
) -> Result<PreparedControlPlaneEventAppend> {
    crate::orchestration::prepare_control_plane_event_append(run, record, &request)
        .map_err(map_append_error)
}

/// The `run.transitioned` event a typed transition appends in the same
/// transaction as its compare-and-swap write. Its identity is the committed
/// revision, so each transition is recorded exactly once (#15718).
pub(crate) fn prepared_transition_event(
    record: &AgentTaskRunRecord,
    from: RunExecutionState,
    transition: &str,
) -> Result<PreparedControlPlaneEventAppend> {
    let run = RunId::new(&record.run_id).map_err(|error| {
        Error::validation_invalid_argument(
            "run_id",
            error.to_string(),
            Some(record.run_id.clone()),
            None,
        )
    })?;
    prepare_request(
        &run,
        record,
        progress_request(
            &format!("transition\0{}\0{}", record.run_id, record.revision),
            "run.transitioned",
            "agent-task",
            None,
            None,
            json!({
                "transition": transition,
                "from": from,
                "to": record.state(),
                "revision": record.revision,
                "message": format!("run transitioned to {:?}", record.state()),
            }),
        )?,
    )
}

fn prepare_provenance_event(
    run: &RunId,
    record: &AgentTaskRunRecord,
    kind: &str,
    identity: &str,
    provenance: &serde_json::Map<String, Value>,
) -> Result<PreparedControlPlaneEventAppend> {
    let actor = provenance
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("controller");
    let timestamp = provenance
        .get("timestamp")
        .and_then(Value::as_str)
        .map(str::to_string);
    prepare_request(
        run,
        record,
        ControlPlaneEventAppendRequest {
            schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
            idempotency_key: crate::orchestration::progress_event_idempotency_key(
                kind,
                &format!("{identity}\0{}", record.run_id),
            ),
            actor: actor.to_string(),
            kind: kind.to_string(),
            source: ControlPlaneEventSource {
                component: "agent-task".to_string(),
                instance: None,
            },
            occurred_at: timestamp,
            task: None,
            attempt: None,
            execution: None,
            data: json!({
                "state": ControlPlaneState::Cancelled,
                "message": provenance.get("reason").and_then(Value::as_str).unwrap_or(kind),
                "provenance": provenance,
            }),
            artifacts: Vec::new(),
            evidence: Vec::new(),
        },
    )
}

fn provider_execution_request(
    record: &AgentTaskRunRecord,
    execution: &Value,
) -> Result<Option<ControlPlaneEventAppendRequest>> {
    let state = match execution.get("state").and_then(Value::as_str) {
        Some("running") => ControlPlaneState::Running,
        Some("cancelled") => ControlPlaneState::Cancelled,
        Some("timed_out") => ControlPlaneState::TimedOut,
        Some("failed") => ControlPlaneState::Failed,
        Some("succeeded") => ControlPlaneState::Succeeded,
        _ => return Ok(None),
    };
    let Some(task_id) = execution
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let attempt = execution
        .get("attempt")
        .and_then(Value::as_u64)
        .unwrap_or(1) as u32;
    let state_name = execution["state"].as_str().unwrap_or("unknown");
    Ok(Some(progress_request(
        &format!(
            "provider-execution\0{}\0{task_id}\0{attempt}\0{state_name}",
            record.run_id
        ),
        "task.state_changed",
        "agent-task",
        Some(task_id.as_str()),
        None,
        json!({
            "state": state,
            "message": format!("provider execution {state_name}"),
            "progress": { "attempt": attempt },
            "source_schema": AGENT_TASK_AGGREGATE_SCHEMA,
        }),
    )?))
}

fn runner_job_event_request(
    record: &AgentTaskRunRecord,
    event: &homeboy_core::api_jobs::JobEvent,
) -> Result<Option<ControlPlaneEventAppendRequest>> {
    let sequence = event.sequence;
    let job_id = event.job_id.to_string();
    if sequence == 0 {
        return Ok(None);
    }
    let data = event.data.clone().unwrap_or(Value::Null);
    use homeboy_core::api_jobs::JobEventKind;
    let kind = match event.kind {
        JobEventKind::Status => "status",
        JobEventKind::Stdout => "stdout",
        JobEventKind::Stderr => "stderr",
        JobEventKind::Progress => "progress",
        JobEventKind::Result => "result",
        JobEventKind::Error => "error",
    };
    let timestamp_ms = i64::try_from(event.timestamp_ms).ok();
    let occurred_at = timestamp_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|value| value.to_rfc3339());
    Ok(Some(progress_request(
        &format!("runner-job\0{}\0{job_id}\0{sequence}", record.run_id),
        &format!("runner.{kind}"),
        "lab-runner",
        None,
        occurred_at,
        json!({
            "state": ControlPlaneState::Running,
            "message": event
                .message
                .clone()
                .or_else(|| string_field(&data, "message"))
                .map(bounded_runner_message),
            "provider": string_field(&data, "provider")
                .or_else(|| string_field(&data, "backend")),
            "phase": string_field(&data, "phase"),
            "activity": string_field(&data, "activity")
                .or_else(|| string_field(&data, "status_note"))
                .or_else(|| string_field(&data, "progress")),
            "heartbeat_at_ms": matches!(kind, "progress" | "status")
                .then_some(timestamp_ms)
                .flatten(),
            "progress": { "attempt": 0 },
            "transport": bounded_runner_transport(data),
        }),
    )?))
}

/// Runner job event payloads are transport evidence owned by the runner job
/// log (`homeboy runner job logs`). Some carry whole staging envelopes, such
/// as a source package manifest, and grow with the repository. The ledger
/// keeps a bounded projection: payloads past a quarter of the event bound are
/// replaced by their size, digest and top-level field names, so the event always
/// appends and never masks the run's real outcome.
fn bounded_runner_transport(data: Value) -> Value {
    let bytes = serde_json::to_vec(&data).unwrap_or_default();
    if bytes.len() <= CONTROL_PLANE_EVENT_DATA_MAX_BYTES / 4 {
        return data;
    }
    json!({
        "omitted": "runner transport exceeds the control-plane event bound; read it from the runner job log",
        "bytes": bytes.len(),
        "sha256": homeboy_engine_primitives::content_hash::sha256_hex(&bytes),
        "fields": data
            .as_object()
            .map(|object| object.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default(),
    })
}

/// Runner job messages are captured output, not progress text: a remote
/// `agent-task run-plan` prints its whole aggregate as one stdout event, which
/// grows with the outcome's artifacts past the event bound. The ledger keeps
/// the head of an oversize message plus its size and digest; the full text
/// stays in the runner job log.
fn bounded_runner_message(message: String) -> String {
    bounded_event_message(message, "runner message", "the runner job log")
}

/// Bound only the ledger projection; authoritative evidence remains intact.
/// Budget JSON-escaped bytes as well as UTF-8 bytes so captured control
/// characters cannot expand the head past the event's bound on serialization.
fn bounded_event_message(message: String, label: &str, source: &str) -> String {
    let limit = CONTROL_PLANE_EVENT_DATA_MAX_BYTES / 4;
    let mut bytes = 0;
    let mut end = message.len();
    for (index, ch) in message.char_indices() {
        bytes += match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
            '\u{00}'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if bytes > limit {
            end = index;
            break;
        }
    }
    if end == message.len() {
        return message;
    }
    format!(
        "{}\n[{label} truncated: {} bytes, sha256 {}; read it from {source}]",
        &message[..end],
        message.len(),
        homeboy_engine_primitives::content_hash::sha256_hex(message.as_bytes()),
    )
}

pub(crate) fn canonical_action_events_own_operation(
    operation_key: &str,
    ledger: &[homeboy_control_plane_contract::ControlPlaneEvent],
) -> bool {
    let digest = homeboy_engine_primitives::content_hash::sha256_hex(operation_key.as_bytes());
    ledger.iter().any(|event| {
        event.kind.starts_with("action.")
            && event.data.get("operation_digest").and_then(Value::as_str) == Some(digest.as_str())
    })
}

fn action_claim_request(
    operation_key: &str,
    kind: &str,
    occurred_at: Option<String>,
    data: Value,
) -> Result<ControlPlaneEventAppendRequest> {
    Ok(ControlPlaneEventAppendRequest {
        schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
        idempotency_key: crate::orchestration::action_event_idempotency_key(operation_key, kind),
        actor: "controller".to_string(),
        kind: kind.to_string(),
        source: ControlPlaneEventSource {
            component: "control-plane".to_string(),
            instance: None,
        },
        occurred_at,
        task: None,
        attempt: None,
        execution: None,
        data,
        artifacts: Vec::new(),
        evidence: Vec::new(),
    })
}

fn progress_request(
    identity: &str,
    kind: &str,
    source: &str,
    task_id: Option<&str>,
    occurred_at: Option<String>,
    mut data: Value,
) -> Result<ControlPlaneEventAppendRequest> {
    let task = match task_id {
        Some(task_id) => {
            if let Some(object) = data.as_object_mut() {
                object.insert("task_id".to_string(), json!(task_id));
            }
            Some(TaskId::new(task_id).map_err(|error| {
                Error::validation_invalid_argument(
                    "task_id",
                    error.to_string(),
                    Some(task_id.to_string()),
                    None,
                )
            })?)
        }
        None => None,
    };
    // Gate results and Lab transport snapshots can be rebuilt on replay.
    // A sequence identifies a runner log slot, not an immutable projection:
    // replacement transport evidence must not reuse a key for different input.
    let identity = if matches!(source, "agent-task-gate" | "lab-runner") {
        let digest = homeboy_engine_primitives::content_hash::sha256_hex(
            &serde_json::to_vec(&json!([source, task, occurred_at, data]))
                .map_err(|error| Error::internal_unexpected(error.to_string()))?,
        );
        format!("{identity}\0{digest}")
    } else {
        identity.to_string()
    };
    Ok(ControlPlaneEventAppendRequest {
        schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
        idempotency_key: crate::orchestration::progress_event_idempotency_key(kind, &identity),
        actor: "controller".to_string(),
        kind: kind.to_string(),
        source: ControlPlaneEventSource {
            component: source.to_string(),
            instance: None,
        },
        occurred_at,
        task,
        attempt: None,
        execution: None,
        data,
        artifacts: Vec::new(),
        evidence: Vec::new(),
    })
}

fn aggregate_event_identity(
    run_id: &str,
    events: &[AgentTaskProgressEvent],
    index: usize,
) -> String {
    let event = &events[index];
    let content = json!([event.task_id, event.state, event.attempt, event.message]).to_string();
    let digest = homeboy_engine_primitives::content_hash::sha256_hex(content.as_bytes());
    let ordinal = events[..index]
        .iter()
        .filter(|other| {
            other.task_id == event.task_id
                && other.state == event.state
                && other.attempt == event.attempt
                && other.message == event.message
        })
        .count()
        + 1;
    format!("aggregate\0{run_id}\0{digest}\0{ordinal}")
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn map_append_error(error: ControlPlaneError) -> Error {
    match error.class {
        ControlPlaneErrorClass::InvalidArgument | ControlPlaneErrorClass::NotFound => {
            Error::validation_invalid_argument("control_plane_event", error.message, None, None)
        }
        _ => Error::internal_unexpected(error.message),
    }
}

#[cfg(test)]
mod promotion_heartbeat_throttle_tests {
    use super::{PromotionHeartbeatThrottle, PROMOTION_HEARTBEAT_PERSIST_INTERVAL};
    use std::time::{Duration, Instant};

    #[test]
    fn lab_job_id_changes_do_not_imply_a_gate_restart() {
        use super::observe_gate_runner_job;

        let scope = super::PromotionGateKey {
            command: Some("cargo test".into()),
            position: None,
            lab_run_id: Some("lab-gate-one".into()),
        };
        let (job, restarts, _) =
            observe_gate_runner_job(None, scope.clone(), false, Some("old"), "now");
        let previous = super::PromotionProgress {
            gate_runner_job: Some(job),
            gate_restarts: restarts,
            ..Default::default()
        };
        let other = super::PromotionGateKey {
            lab_run_id: Some("lab-gate-two".into()),
            ..scope.clone()
        };
        for submission in [scope, other] {
            let (job, restarts, restart) =
                observe_gate_runner_job(Some(&previous), submission, false, Some("new"), "now");
            assert_eq!(job.job_id.as_deref(), Some("new"));
            assert_eq!(restarts.count, 0);
            assert!(restart.is_none());
        }
    }

    #[test]
    fn heartbeats_persist_once_per_interval_or_when_a_runner_job_is_accepted() {
        let start = Instant::now();
        let mut throttle = PromotionHeartbeatThrottle::default();
        let tick = |seconds: u64| start + Duration::from_secs(seconds);
        let interval = PROMOTION_HEARTBEAT_PERSIST_INTERVAL.as_secs();
        for (at, job, due) in [
            (0, None, true),
            (5, None, false),
            (10, Some("job-1"), true),
            (15, Some("job-1"), false),
            (10 + interval - 1, Some("job-1"), false),
            (10 + interval, Some("job-1"), true),
        ] {
            assert_eq!(throttle.due(job, tick(at)), due, "at {at}s job {job:?}");
        }
    }
}

#[cfg(test)]
mod gate_output_reference_tests {
    use super::gate_output_reference;
    use serde_json::json;

    /// Gate transcripts carry multi-byte glyphs (test runners print `✓`). An
    /// excerpt bound that lands inside one must shorten to the previous
    /// character rather than panic the controller.
    #[test]
    fn excerpt_bound_inside_a_multibyte_character_shortens_to_a_char_boundary() {
        let stdout = format!("{}✓ passed", "a".repeat(4095));
        let reference = gate_output_reference(&json!({ "stdout": stdout }));

        let excerpt = reference["stdout_tail"].as_str().unwrap();
        assert_eq!(excerpt, format!("{}…", "a".repeat(4095)));
    }
}
