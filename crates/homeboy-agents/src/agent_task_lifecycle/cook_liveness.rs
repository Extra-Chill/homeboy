//! What a running Cook is doing right now, and whether it stopped making
//! progress (#19676).
//!
//! A Cook gating in its terminal continuation records durable progress on
//! every gate start and heartbeat (`promotion_progress`) and on every
//! controller phase change (`cook_progress`). [`cook_live_phase_at`] is the
//! one projection of those records that `status`, `diagnose` and `recover`
//! read, and [`cook_continuation_stall_at`] is the one stall decision: status
//! reports it, diagnose names it as the root cause, recover takes the
//! continuation over when it holds, and the daemon sweep enforces it once the
//! pass is past its execution deadline
//! ([`enforce_cook_continuation_deadline_in_store`], #20227).

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::run_owner::{live_run_owner_pid, RunOwnerRole};
use super::{AgentTaskRunRecord, CookRunState};

pub const COOK_LIVE_PHASE_SCHEMA: &str = "homeboy/cook-live-phase/v1";
pub const COOK_CONTINUATION_STALL_SCHEMA: &str = "homeboy/cook-continuation-stall/v1";
/// Live phase of a driver re-verifying its candidate on a moved target.
pub const PUBLICATION_REVERIFYING_PHASE: &str = "reverifying";

/// How long a continuation owner may go without recording progress before it
/// reads as stalled. Defaults to the gate no-progress timeout: a gate that
/// stays silent this long is already terminated by its own supervisor.
pub const COOK_CONTINUATION_STALL_SECONDS: u64 = 5 * 60;

/// Execution limit for continuation passes without a declared budget.
/// Time spent in an admission queue does not count (#20227).
pub const DEFAULT_COOK_CONTINUATION_DEADLINE_SECONDS: u64 = 3 * 60 * 60;

/// The phase a running Cook is in, from its durable progress records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CookLivePhase {
    pub schema: &'static str,
    /// `gating`, `preparing_gates`, `finalizing`, `base_gates`, or the
    /// controller phase.
    pub phase: String,
    /// `gating: gate 2/3 npm test, base replay (4.2m)`
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_ordinal: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_total: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub base_replay: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_elapsed_seconds: Option<u64>,
    /// When the continuation's current promotion pass started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_elapsed_seconds: Option<u64>,
    /// Execution budget of the current pass, excluding admission waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_deadline_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_progress: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_progress_at: Option<String>,
    /// Seconds since the last recorded progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    pub owner_live: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_wait: Option<crate::agent_task_gate::GateAdmissionWait>,
    /// `gate queued on homeboy-lab 151m: held by homeboy-lab pressure (…)`
    /// while the gate waits for daemon admission (#20561).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_wait_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runner_job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_retry: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_retry_limit: Option<u32>,
    /// The pre-agent base gate the Cook is on, when it is in base gating.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_gate: Option<super::CookBaseGate>,
    /// Gate runner jobs replaced for this pass (#20227).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_restart_count: Option<u64>,
    /// The latest `gate_restarted` record: attempt, old and new runner job,
    /// and reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_gate_restart: Option<Value>,
}

/// Why a continuation reads as stalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CookStallReason {
    /// No progress was recorded within [`COOK_CONTINUATION_STALL_SECONDS`].
    NoProgress,
    /// The pass outlived its effective execution budget.
    DeadlineExceeded,
}

/// A live continuation owner that stopped making progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CookContinuationStall {
    pub schema: &'static str,
    pub reason: CookStallReason,
    pub threshold_seconds: u64,
    pub message: String,
    pub next_action: String,
    pub live_phase: CookLivePhase,
}

/// [`cook_live_phase_at`] now.
pub fn cook_live_phase(record: &AgentTaskRunRecord) -> Option<CookLivePhase> {
    cook_live_phase_at(record, Utc::now())
}

/// The phase `record` is in while an owner still carries it, or `None` once it
/// settled or when it recorded no progress.
pub fn cook_live_phase_at(
    record: &AgentTaskRunRecord,
    now: DateTime<Utc>,
) -> Option<CookLivePhase> {
    let claim_owner = continuation_owner_pid(record);
    let driver = pending_driver_pid(record);
    let continuation_owner = claim_owner.or(driver);
    let promotion = record
        .metadata
        .get("promotion_progress")
        .filter(|progress| progress["active"] == true);
    if continuation_owner.is_none()
        && promotion.is_none()
        && !CookRunState::of(record).phase.is_in_flight()
    {
        return None;
    }
    let cook = record
        .metadata
        .get("cook_progress")
        .filter(|progress| progress.is_object());
    let empty = Value::Null;
    let source = promotion.or(cook).or(continuation_owner.map(|_| &empty))?;
    let text = |progress: &Value, key: &str| {
        progress[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let raw_phase = text(source, "phase").unwrap_or_else(|| "continuing".into());
    let base_gate = promotion
        .is_none()
        .then(|| super::cook_base_gate(record))
        .flatten();
    let phase = match (promotion.is_some(), raw_phase.as_str()) {
        (false, _) if driver.is_some() => "waiting_for_cook_driver".to_string(),
        (false, _) if base_gate.is_some() => super::BASE_GATES_PHASE.to_string(),
        (true, "gate") => "gating".to_string(),
        (true, "hydration" | "gate_materialization") => "preparing_gates".to_string(),
        (true, "apply") => "applying".to_string(),
        (true, "finalization") => "finalizing".to_string(),
        (true, "cleanup") => "cleaning_up".to_string(),
        _ => raw_phase,
    };
    let gate = promotion.and_then(|progress| text(progress, "gate"));
    let position = promotion.map(|progress| &progress["gate_position"]);
    let gate_ordinal = position.and_then(|position| position["ordinal"].as_u64());
    let gate_total = position.and_then(|position| position["total"].as_u64());
    let base_replay = position.is_some_and(|position| position["base_replay"] == true);
    let phase_started_at = text(source, "phase_started_at");
    // Claiming advances the record timestamp before promotion can report
    // progress, including while reconstructing the attempt request.
    let claim_progress = claim_owner.and(record.updated_at.as_ref());
    let continuation_started_at = promotion
        .and_then(|progress| text(progress, "started_at"))
        .or_else(|| claim_progress.cloned());
    // The pass deadline reads execution time: admission-queue intervals the
    // promotion recorded never count (#20227).
    let execution_clock: homeboy_core::execution_clock::RecordedExecutionClock = promotion
        .and_then(|progress| serde_json::from_value(progress["execution_clock"].clone()).ok())
        .unwrap_or_default();
    let continuation_elapsed_seconds = continuation_started_at
        .as_deref()
        .and_then(parse)
        .map(|started| execution_clock.elapsed_seconds(started, now));
    let last_progress_at = [promotion, cook]
        .into_iter()
        .flatten()
        .filter_map(|progress| text(progress, "updated_at"))
        .chain(claim_progress.filter(|_| promotion.is_none()).cloned())
        .max_by_key(|at| parse(at));
    let last_progress = text(source, "detail");
    let owner = record
        .run_owner(RunOwnerRole::Promotion)
        .or_else(|| record.run_owner(RunOwnerRole::Runner));
    let owner_pid = continuation_owner.or_else(|| owner.and_then(super::StoredRunOwner::pid));
    let owner_live = continuation_owner.is_some()
        || owner.is_some_and(|owner| owner.liveness() == super::run_owner::OwnerLiveness::Live);
    let phase_elapsed_seconds = seconds_since(phase_started_at.as_deref(), now);
    let admission_wait: Option<crate::agent_task_gate::GateAdmissionWait> = promotion
        .and_then(|progress| serde_json::from_value(progress["admission_wait"].clone()).ok());
    // A publication re-verification names its runner, target and queue
    // time instead of a generic gate phase (#20562).
    let reverifying = super::cook_run_state::publication_reverification_at(record, now);
    let phase = match &reverifying {
        Some(_) => PUBLICATION_REVERIFYING_PHASE.to_string(),
        None => phase,
    };
    let mut summary = match (
        base_gate.as_ref().filter(|_| driver.is_none()),
        &reverifying,
    ) {
        (Some(base_gate), _) => base_gate.summary(now),
        (None, Some(reverifying)) => reverifying.describe(),
        (None, None) => live_phase_summary(
            &phase,
            gate.as_deref(),
            gate_ordinal.zip(gate_total),
            base_replay,
            phase_elapsed_seconds,
        ),
    };
    let admission_wait_summary = admission_wait.as_ref().map(|wait| wait.status_line(now));
    if let (Some(wait), Some(line)) = (&admission_wait, &admission_wait_summary) {
        summary.push_str(&format!("; {line} (check by {})", wait.next_check_at));
    }
    let restarts = promotion
        .map(|progress| &progress["gate_restarts"])
        .filter(|restarts| restarts["count"].as_u64().unwrap_or(0) > 0);
    let gate_restart_count = restarts.and_then(|restarts| restarts["count"].as_u64());
    let last_gate_restart = restarts
        .map(|restarts| restarts["last"].clone())
        .filter(|last| !last.is_null());
    if let (Some(count), Some(last)) = (gate_restart_count, &last_gate_restart) {
        summary.push_str(&format!(
            "; gate restarted {count}x, last: {}",
            last["message"].as_str().unwrap_or("runner job replaced")
        ));
    }
    Some(CookLivePhase {
        schema: COOK_LIVE_PHASE_SCHEMA,
        phase,
        summary,
        gate,
        gate_ordinal,
        gate_total,
        base_replay,
        continuation_elapsed_seconds,
        continuation_deadline_seconds: continuation_started_at
            .as_ref()
            .map(|_| record.cook_continuation_deadline_seconds()),
        continuation_started_at,
        phase_started_at,
        phase_elapsed_seconds,
        idle_seconds: seconds_since(last_progress_at.as_deref(), now),
        last_progress,
        last_progress_at,
        owner_pid,
        owner_live,
        admission_wait,
        admission_wait_summary,
        runner_job_id: if let Some(progress) = promotion {
            text(progress, "runner_job_id")
        } else if let Some(base_gate) = &base_gate {
            base_gate.runner_job_id.clone()
        } else if continuation_owner.is_none() {
            record.runner_job_id().map(str::to_string)
        } else {
            None
        },
        continuation_retry: continuation_owner
            .and_then(|_| record.cook_continuation_work())
            .map(|work| work.retries),
        continuation_retry_limit: continuation_owner
            .map(|_| crate::agent_task_service::MAX_CONTINUATION_RETRIES),
        base_gate,
        gate_restart_count,
        last_gate_restart,
    })
}

/// [`cook_continuation_stall_at`] now.
pub fn cook_continuation_stall(record: &AgentTaskRunRecord) -> Option<CookContinuationStall> {
    cook_continuation_stall_at(record, Utc::now())
}

/// The stall of `record`'s continuation: its owner is alive but recorded no
/// progress for [`COOK_CONTINUATION_STALL_SECONDS`], or the pass outlived
/// its execution budget. A dead owner is not a stall; its
/// abandoned claim is recovered as such.
pub fn cook_continuation_stall_at(
    record: &AgentTaskRunRecord,
    now: DateTime<Utc>,
) -> Option<CookContinuationStall> {
    let live = cook_live_phase_at(record, now)?;
    if !live.owner_live
        || (live.continuation_started_at.is_none() && live.phase != "waiting_for_cook_driver")
    {
        return None;
    }
    // An exceeded deadline is enforced, so it outranks a quiet owner.
    let exceeded = live
        .continuation_deadline_seconds
        .zip(live.continuation_elapsed_seconds)
        .filter(|(deadline, elapsed)| elapsed > deadline);
    let (reason, threshold_seconds) = if let Some((deadline, _)) = exceeded {
        (CookStallReason::DeadlineExceeded, deadline)
    } else if live
        .idle_seconds
        .is_some_and(|idle| idle > COOK_CONTINUATION_STALL_SECONDS)
    {
        (CookStallReason::NoProgress, COOK_CONTINUATION_STALL_SECONDS)
    } else {
        return None;
    };
    let cook_id = record
        .metadata
        .get("cook_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .unwrap_or(&record.run_id);
    let next_action = format!("homeboy agent-task recover {cook_id}");
    let mut message = match reason {
        CookStallReason::NoProgress => format!(
            "Cook continuation stalled: no progress for {} (threshold {}) while {}",
            minutes(live.idle_seconds.unwrap_or_default()),
            minutes(threshold_seconds),
            live.summary
        ),
        CookStallReason::DeadlineExceeded => format!(
            "Cook continuation exceeded its {} execution deadline after {} while {}",
            minutes(threshold_seconds),
            minutes(live.continuation_elapsed_seconds.unwrap_or_default()),
            live.summary
        ),
    };
    if let (Some(detail), Some(at)) = (&live.last_progress, &live.last_progress_at) {
        message.push_str(&format!("; last progress `{detail}` at {at}"));
    }
    if let Some(pid) = live.owner_pid {
        message.push_str(&format!("; owner pid {pid}"));
    }
    if let Some(job) = &live.runner_job_id {
        message.push_str(&format!(", runner job {job}"));
    }
    message.push_str(&format!(
        ". Next: `{next_action}` fences the stale owner and resumes delivery of the retained candidate."
    ));
    Some(CookContinuationStall {
        schema: COOK_CONTINUATION_STALL_SCHEMA,
        reason,
        threshold_seconds,
        message,
        next_action,
        live_phase: live,
    })
}

/// Lockfile contents alone are diagnostic. Only identify a driver that also
/// matches this attempt's live, identity-checked runner process.
fn pending_driver_pid(record: &AgentTaskRunRecord) -> Option<u32> {
    let work = record.cook_continuation_work()?;
    if !matches!(work.stage, super::CookContinuationStage::Pending { .. }) {
        return None;
    }
    let pid = live_run_owner_pid(record, RunOwnerRole::Runner)?;
    let store = crate::agent_task_service::CookRecipeStore::from_current_data_root().ok()?;
    let holder = store.foreign_cook_driver(&work.cook_id).ok()??;
    (holder.trim().parse::<u32>().ok() == Some(pid)).then_some(pid)
}

fn continuation_owner_pid(record: &AgentTaskRunRecord) -> Option<u32> {
    record
        .cook_continuation_work()
        .filter(|work| work.live_claim())
        .and_then(|work| work.owner_pid())
}

fn live_phase_summary(
    phase: &str,
    gate: Option<&str>,
    position: Option<(u64, u64)>,
    base_replay: bool,
    elapsed_seconds: Option<u64>,
) -> String {
    let mut parts = Vec::new();
    match (gate, position) {
        (Some(gate), Some((ordinal, total))) => {
            parts.push(format!("gate {ordinal}/{total} {gate}"))
        }
        (Some(gate), None) => parts.push(format!("gate {gate}")),
        (None, _) => {}
    }
    if base_replay {
        parts.push("base replay".to_string());
    }
    let mut summary = phase.to_string();
    if !parts.is_empty() {
        summary.push_str(": ");
        summary.push_str(&parts.join(", "));
    }
    if let Some(elapsed) = elapsed_seconds {
        summary.push_str(&format!(" ({})", minutes(elapsed)));
    }
    summary
}

fn minutes(seconds: u64) -> String {
    format!("{:.1}m", seconds as f64 / 60.0)
}

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn seconds_since(at: Option<&str>, now: DateTime<Utc>) -> Option<u64> {
    let at = parse(at?)?;
    Some((now - at).num_seconds().max(0) as u64)
}

/// Fence a stalled continuation owner so recovery can take the continuation
/// over (#19676). Re-reads `run_id`, and only when its continuation is still
/// stalled terminates the owner's process tree and closes its promotion
/// progress with the stall as its detail. The claim it leaves behind is abandoned, so the ordinary
/// continuation recovery resumes from the gated candidate.
pub fn fence_stalled_cook_continuation_in_store(
    lifecycle_store: &super::AgentTaskLifecycleStore,
    run_id: &str,
) -> homeboy_core::Result<Option<CookContinuationStall>> {
    fence_cook_continuation_in_store(lifecycle_store, run_id, "recover", |_| true)
}

/// Error code of the failure the deadline enforcer records.
pub const COOK_DEADLINE_EXCEEDED_CODE: &str = "deadline_exceeded";

/// The one enforcer of the continuation execution deadline (#20227). When
/// [`cook_continuation_stall_at`] reads `run_id` as past its execution
/// deadline, fence its owner through the same path `recover` uses, fail the
/// fenced continuation, and record a `deadline_exceeded` controller failure
/// naming the one `recover` command. The candidate stays retained: recover
/// rearms the failed continuation and resumes its delivery.
pub fn enforce_cook_continuation_deadline_in_store(
    lifecycle_store: &super::AgentTaskLifecycleStore,
    run_id: &str,
) -> homeboy_core::Result<Option<CookContinuationStall>> {
    let Some(stall) = fence_cook_continuation_in_store(
        lifecycle_store,
        run_id,
        "the deadline enforcer",
        |stall| stall.reason == CookStallReason::DeadlineExceeded,
    )?
    else {
        return Ok(None);
    };
    let failure = serde_json::json!({
        "error_code": COOK_DEADLINE_EXCEEDED_CODE,
        "message": stall.message,
        "next_action": stall.next_action,
        "candidate_retained": true,
        "details": { "stall": stall },
    });
    let record = lifecycle_store.read_record(run_id)?;
    if record.cook_continuation_work().is_none() {
        super::record_cook_controller_failure_in_store(lifecycle_store, run_id, &failure)?;
        return Ok(Some(stall));
    }
    let diagnostic = format!("{COOK_DEADLINE_EXCEEDED_CODE}: {}", stall.message);
    lifecycle_store.advance_cook_continuation(run_id, |record, continuation, _| {
        if let Some(work) = continuation
            .work
            .as_mut()
            .filter(|work| matches!(work.stage, super::CookContinuationStage::Claimed { .. }))
        {
            work.stage = super::CookContinuationStage::Failed {
                diagnostic: diagnostic.clone(),
            };
        }
        record
            .ensure_metadata_object()
            .insert("cook_controller_failure".to_string(), failure.clone());
        true
    })?;
    Ok(Some(stall))
}

fn fence_cook_continuation_in_store(
    lifecycle_store: &super::AgentTaskLifecycleStore,
    run_id: &str,
    fenced_by: &str,
    enforce: impl FnOnce(&CookContinuationStall) -> bool,
) -> homeboy_core::Result<Option<CookContinuationStall>> {
    let mut record = lifecycle_store.read_record(run_id)?;
    // A settled run whose promotion owner died is recovered by closing the
    // promotion nothing carries any more (#20411).
    if super::orphaned_promotion_progress(&record)
        && super::end_promotion_progress_in_store(
            lifecycle_store,
            run_id,
            "promotion owner is gone",
            super::orphaned_promotion_progress,
        )?
    {
        record = lifecycle_store.read_record(run_id)?;
    }
    let Some(stall) = cook_continuation_stall(&record).filter(enforce) else {
        return Ok(None);
    };
    let owners = [
        stall
            .live_phase
            .owner_pid
            .filter(|_| stall.live_phase.owner_live),
        live_run_owner_pid(&record, RunOwnerRole::Promotion),
    ];
    for pid in owners.into_iter().flatten() {
        if pid == std::process::id() {
            continue;
        }
        let termination = homeboy_core::process::terminate_process_tree(
            pid,
            homeboy_core::process::PROCESS_TREE_SIGTERM_GRACE,
        )?;
        if !termination.surviving_pids.is_empty() {
            return Err(homeboy_core::Error::validation_invalid_argument(
                "run_id",
                format!(
                    "stalled Cook continuation owner pid {pid} survived termination: {:?}",
                    termination.surviving_pids
                ),
                Some(run_id.to_string()),
                None,
            ));
        }
    }
    super::record_promotion_progress_in_store(
        lifecycle_store,
        run_id,
        "terminal",
        None,
        Some(&format!(
            "stalled continuation owner fenced by {fenced_by}: {}",
            stall.message
        )),
        None,
    )?;
    Ok(Some(stall))
}
