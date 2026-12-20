//! `agent-task recover --regate --placement` on a Cook whose live driver's
//! gate is still queued on a Lab runner (#20563): the queued job is withdrawn
//! and the live driver runs the gate at the new placement on the same attempt,
//! with no new attempt and no provider re-run.

use homeboy_core::Result;
use serde_json::{json, Value};

use crate::agent_task_lifecycle;

pub const GATE_REPLACEMENT_REPORT_SCHEMA: &str = "homeboy/agent-task-gate-replacement-report/v1";

/// Re-place the live driver's queued gate when `regate` asks only for a new
/// placement. `None` when the attempt has no live gate, so the ordinary regate
/// decision applies; a live gate that already started is refused, naming
/// what is allowed instead.
pub fn replace_live_gate(
    id: &str,
    regate: &super::CookRegateInputs,
    reason: Option<String>,
) -> Result<Option<Value>> {
    regate.validate_placement()?;
    let Some(placement) = regate.placement.clone() else {
        return Ok(None);
    };
    if regate.gates.is_some()
        || regate.gate_timeout_seconds.is_some()
        || regate.gate_no_progress_timeout_seconds.is_some()
        || regate.external_proof.is_some()
    {
        return Ok(None);
    }
    let run_id = super::resolve_cook_continuation_run_id(id).unwrap_or_else(|_| id.to_string());
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let Ok(record) = store.read_record(&run_id) else {
        return Ok(None);
    };
    if agent_task_lifecycle::live_gate_owner(&record).is_none() {
        return Ok(None);
    }
    let cook_id = record.metadata["cook_id"]
        .as_str()
        .unwrap_or(id)
        .to_string();
    let replacement = agent_task_lifecycle::request_gate_replacement_in_store(
        &store,
        &run_id,
        &cook_id,
        placement.clone(),
        reason,
    )?;
    let target = match &placement {
        homeboy_control_plane_contract::ControlPlaneGatePlacement::Local => {
            "this controller".to_string()
        }
        homeboy_control_plane_contract::ControlPlaneGatePlacement::Lab { runner_id } => {
            format!("Lab runner `{runner_id}`")
        }
    };
    let watch = format!(
        "homeboy agent-task status {} --watch",
        homeboy_core::error::posix_quote_arg(&cook_id)
    );
    Ok(Some(json!({
        "schema": GATE_REPLACEMENT_REPORT_SCHEMA,
        "cook_id": cook_id,
        "run_id": run_id,
        "status": "gate_replacement_requested",
        "message": format!(
            "The live driver withdraws queued Lab job `{}` and runs the gate on {target} on attempt `{run_id}`; no new attempt or provider run.",
            replacement.withdrawn_runner_job_id
        ),
        "result": { "gate_replacement": replacement },
        "next_actions": [watch],
    })))
}
