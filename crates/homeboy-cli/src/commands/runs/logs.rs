//! Canonical durable events, independent of the observation store.

use clap::Args;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::CmdResult;

#[derive(Args, Debug, Clone)]
pub(crate) struct RunsLogsArgs {
    /// Durable run or Cook ID whose logs to retrieve.
    pub run_id: String,
    /// Resume events after this opaque cursor.
    #[arg(long, value_name = "CURSOR")]
    pub cursor: Option<String>,
    /// Start at the oldest retained event, then page forward with --cursor.
    #[arg(long, conflicts_with = "cursor")]
    pub from_start: bool,
    /// Show routine runner and gate heartbeats in addition to activity and transitions.
    #[arg(long)]
    pub include_heartbeats: bool,
}

/// Read the existing review observation payload without adding generic run metadata keys.
#[derive(Deserialize)]
struct ReviewLogSnapshot {
    progress: Option<Map<String, Value>>,
    stages: Option<Vec<Value>>,
    error: Option<String>,
}

pub(crate) fn logs(args: RunsLogsArgs) -> CmdResult<Value> {
    let store = homeboy::core::observation::ObservationStore::open_initialized()?;
    if let Some(report) = super::gate_output::report(&store, &args.run_id) {
        return Ok((
            serde_json::json!({
                "run_id": args.run_id,
                "stdout": report.get("stdout"),
                "stderr": report.get("stderr"),
                "artifact": report.pointer("/lab_receipt/artifact_ref"),
            }),
            0,
        ));
    }
    let cursor = args
        .cursor
        .as_deref()
        .map(homeboy_control_plane_contract::EventCursor::new)
        .transpose()
        .map_err(|error| {
            homeboy::core::Error::validation_invalid_argument(
                "cursor",
                error.to_string(),
                args.cursor.clone(),
                None,
            )
        })?;
    // Local review persists progress and the terminal diagnostic as an
    // observation, not as an agent-task event stream.
    if let Some(run) = store.get_run(&args.run_id)? {
        if run.metadata_json["schema"] == "homeboy/review-observation/v1" {
            if cursor.is_some() {
                return Err(homeboy::core::Error::validation_invalid_argument(
                    "cursor",
                    "local review logs are a snapshot and do not support cursors",
                    args.cursor,
                    None,
                ));
            }
            let snapshot = ReviewLogSnapshot::deserialize(&run.metadata_json)?;
            return Ok((
                serde_json::json!({
                    "run_id": run.id,
                    "status": run.status,
                    "progress": snapshot.progress,
                    "stages": snapshot.stages,
                    "error": snapshot.error,
                }),
                0,
            ));
        }
    }
    let events = homeboy::agents::agent_task_service::logs_from_cursor(
        &args.run_id,
        cursor.as_ref(),
        args.from_start,
        args.include_heartbeats,
    )?;
    Ok((serde_json::to_value(events).unwrap_or(Value::Null), 0))
}
