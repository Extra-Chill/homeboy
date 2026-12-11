//! Re-placing a queued gate off a saturated runner (#20563).
//!
//! A live Cook driver whose gate job sits queued on a Lab runner has started
//! nothing there. [`queued_lab_gate`] is the one decision that the attempt's
//! live gate is still queued; [`request_gate_replacement_in_store`] is the one
//! writer of the operator's new placement, committed through the typed
//! [`AgentTaskAdvance::GateReplacement`] transition; and
//! [`gate_placement_override`] is what the driver's gate supervision reads to
//! withdraw the queued job and run the gate at the new placement on the same
//! attempt, with no provider re-run.
//!
//! [`AgentTaskAdvance::GateReplacement`]: super::AgentTaskAdvance::GateReplacement

use homeboy_control_plane_contract::ControlPlaneGatePlacement;
use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};

use super::{live_gate_owner, AgentTaskRunRecord, LiveGateOwner};

pub const GATE_REPLACEMENT_SCHEMA: &str = "homeboy/agent-task-gate-replacement/v1";

/// Durable receipt of an operator's re-placement of an attempt's gates.
/// Every gate of the attempt that has not started runs at `placement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateReplacement {
    pub schema: String,
    pub placement: ControlPlaneGatePlacement,
    /// The queued Lab job the re-placement withdraws.
    pub withdrawn_runner_job_id: String,
    pub requested_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The attempt's live gate while its Lab job still waits for runner capacity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueuedLabGate {
    pub runner_job_id: String,
    /// What the queued job waits for (`queued_for_runner_capacity`, …).
    pub waiting_for: String,
    pub owner: LiveGateOwner,
}

/// Where the attempt's not-yet-started gates run, when an operator re-placed
/// them.
pub fn gate_placement_override(record: &AgentTaskRunRecord) -> Option<ControlPlaneGatePlacement> {
    record
        .gate_replacement()
        .map(|replacement| replacement.placement.clone())
}

/// What a live driver's gate supervision reads, on every poll, for the
/// placement of `run_id`'s gates.
pub fn gate_placement_override_source(
    lifecycle_store: &super::AgentTaskLifecycleStore,
    run_id: &str,
) -> std::sync::Arc<dyn Fn() -> Option<ControlPlaneGatePlacement> + Send + Sync> {
    let lifecycle_store = lifecycle_store.clone();
    let run_id = run_id.to_string();
    std::sync::Arc::new(move || {
        lifecycle_store
            .read_record(&run_id)
            .ok()
            .and_then(|record| gate_placement_override(&record))
    })
}

/// The attempt's live gate when its accepted Lab job is still queued: the
/// driver's latest heartbeat names the job and the admission it waits for.
pub fn queued_lab_gate(record: &AgentTaskRunRecord) -> Option<QueuedLabGate> {
    let owner = live_gate_owner(record)?;
    let progress = record.metadata.get("promotion_progress")?;
    let runner_job_id = progress["runner_job_id"].as_str()?.to_string();
    let waiting_for = progress["admission_wait"]["waiting_for"]
        .as_str()?
        .to_string();
    Some(QueuedLabGate {
        runner_job_id,
        waiting_for,
        owner,
    })
}

/// Record that `run_id`'s queued gate moves to `placement`. Refused, naming
/// why and what is allowed instead, unless the attempt's live gate is still
/// queued on a Lab runner. `cook_id` names the commands the refusal offers.
pub fn request_gate_replacement_in_store(
    lifecycle_store: &super::AgentTaskLifecycleStore,
    run_id: &str,
    cook_id: &str,
    placement: ControlPlaneGatePlacement,
    reason: Option<String>,
) -> Result<GateReplacement> {
    let record = lifecycle_store.read_record(run_id)?;
    let quoted = homeboy_core::error::posix_quote_arg(cook_id);
    let watch = format!("homeboy agent-task status {quoted} --watch");
    let cancel = format!("homeboy agent-task cancel {quoted}");
    let refuse = |message: String, next: Vec<String>| {
        let mut error = Error::validation_invalid_argument(
            "placement",
            message,
            Some(run_id.to_string()),
            Some(next.clone()),
        );
        error.details["next_command"] = serde_json::Value::String(next[0].clone());
        error
    };
    let Some(queued) = queued_lab_gate(&record) else {
        let message = match live_gate_owner(&record) {
            Some(owner) => format!(
                "the gate already started ({}); a started gate cannot be re-placed. Wait for its verdict or cancel the Cook",
                owner.describe()
            ),
            None => format!(
                "attempt `{run_id}` has no live gate queued on a Lab runner to re-place"
            ),
        };
        return Err(refuse(message, vec![watch, cancel]));
    };
    if record.gate_replacement().map(|r| &r.placement) == Some(&placement) {
        // Replaying the same request is already satisfied.
        return Ok(record.gate_replacement().cloned().expect("replacement"));
    }
    let replacement = GateReplacement {
        schema: GATE_REPLACEMENT_SCHEMA.to_string(),
        placement,
        withdrawn_runner_job_id: queued.runner_job_id,
        requested_at: super::now_timestamp(),
        reason,
    };
    lifecycle_store.advance_when(
        run_id,
        super::AgentTaskAdvance::GateReplacement,
        |record, write| {
            record.set_gate_replacement(write, replacement.clone());
            true
        },
    )?;
    Ok(replacement)
}
