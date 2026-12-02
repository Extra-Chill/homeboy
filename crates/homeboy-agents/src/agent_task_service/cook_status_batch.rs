//! Batch Cook status (#19789): one compact row per Cook for polling loops.
//!
//! `agent-task status --all` and `agent-task status <id> <id> ...` answer from
//! one bounded read of the durable lifecycle store. No row contacts a runner,
//! the Lab, GitHub or a provider, so a batch of Cooks costs one store query
//! however many Cooks it covers. The single-Cook `status` read stays the
//! detailed surface each row's `next_action` points at.

use std::collections::{BTreeMap, HashMap};

use homeboy_core::Result;
use serde::Serialize;
use serde_json::Value;

use super::cook_summary::cook_summary_with_attempts;
use super::CookDelivery;
use super::{cook_recovery_command_prefix_for_record, cook_recovery_command_with_prefix};
use crate::agent_task_lifecycle::{AgentTaskLifecycleStore, AgentTaskRunRecord, CookRunState};

/// Schema of the report [`cook_status_batch`] returns.
pub const COOK_STATUS_BATCH_SCHEMA: &str = "homeboy/agent-task-cook-status-batch/v1";

/// Records the single store read decodes, newest first. A batch watches
/// current work; an id outside this window reports `not_found` and points at
/// the single-Cook status, which reads any record.
const COOK_STATUS_BATCH_SCAN_LIMIT: usize = 250;

/// A settled Cook stays in `--all` for this long after its last update.
const COOK_STATUS_RECENT_HOURS: i64 = 24;

/// Which Cooks a batch status reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CookStatusBatchSelection {
    /// Every in-flight Cook, plus Cooks updated within the recent window.
    ActiveAndRecent,
    /// These Cook or attempt ids, in the order given.
    Ids(Vec<String>),
}

/// One Cook's compact status row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CookStatusRow {
    /// The Cook id, or the requested id when no record matched it.
    pub cook_id: String,
    /// The Cook's latest attempt run id; null when no record matched.
    pub run_id: Option<String>,
    /// The Cook status label (`running`, `review_ready`, `gate_failed`, ...),
    /// or `not_found` when no recent record matched the requested id.
    pub state: String,
    /// The Cook run lifecycle phase.
    pub phase: String,
    /// Why delivery stopped, when it did.
    pub blocker_code: Option<String>,
    pub pr_url: Option<String>,
    /// The command to run next; null when the Cook needs nothing.
    pub next_action: Option<String>,
}

/// The batch status report.
#[derive(Debug, Clone, Serialize)]
pub struct CookStatusBatch {
    pub schema: &'static str,
    pub count: usize,
    pub rows: Vec<CookStatusRow>,
}

/// [`cook_status_batch_in_store`] against the environment's store.
pub fn cook_status_batch(selection: &CookStatusBatchSelection) -> Result<CookStatusBatch> {
    cook_status_batch_in_store(&AgentTaskLifecycleStore::from_environment()?, selection)
}

/// Answer a batch status from one bounded read of `store`, with no runner,
/// Lab or network probe for any row.
pub fn cook_status_batch_in_store(
    store: &AgentTaskLifecycleStore,
    selection: &CookStatusBatchSelection,
) -> Result<CookStatusBatch> {
    let (records, _) = store.read_records_with_health_bounded(COOK_STATUS_BATCH_SCAN_LIMIT)?;
    let latest = latest_attempt_per_cook(&records);
    let rows: Vec<CookStatusRow> = match selection {
        CookStatusBatchSelection::ActiveAndRecent => {
            let cutoff = chrono::Utc::now() - chrono::Duration::hours(COOK_STATUS_RECENT_HOURS);
            // `records` is newest first; keep each Cook's latest attempt there.
            records
                .iter()
                .filter(|record| {
                    cook_id(record)
                        .and_then(|id| latest.get(id))
                        .is_some_and(|latest| std::ptr::eq(*latest, *record))
                })
                .filter(|record| {
                    !CookRunState::of(record).terminal || updated_since(record, cutoff)
                })
                .map(row)
                .collect()
        }
        CookStatusBatchSelection::Ids(ids) => {
            let by_run = records
                .iter()
                .map(|record| (record.run_id.as_str(), record))
                .collect::<HashMap<_, _>>();
            ids.iter()
                .map(|id| {
                    latest
                        .get(id.as_str())
                        .or_else(|| by_run.get(id.as_str()))
                        .copied()
                        .map(row)
                        .unwrap_or_else(|| not_found(id))
                })
                .collect()
        }
    };
    Ok(CookStatusBatch {
        schema: COOK_STATUS_BATCH_SCHEMA,
        count: rows.len(),
        rows,
    })
}

fn cook_id(record: &AgentTaskRunRecord) -> Option<&str> {
    record.metadata.get("cook_id").and_then(Value::as_str)
}

fn cook_attempt(record: &AgentTaskRunRecord) -> u64 {
    record
        .metadata
        .get("cook_attempt")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Each Cook's latest attempt: the highest attempt number, then the latest
/// submission.
fn latest_attempt_per_cook(records: &[AgentTaskRunRecord]) -> BTreeMap<&str, &AgentTaskRunRecord> {
    let mut latest: BTreeMap<&str, &AgentTaskRunRecord> = BTreeMap::new();
    for record in records {
        let Some(cook_id) = cook_id(record) else {
            continue;
        };
        let newer = latest.get(cook_id).is_none_or(|current| {
            (cook_attempt(record), &record.submitted_at)
                > (cook_attempt(current), &current.submitted_at)
        });
        if newer {
            latest.insert(cook_id, record);
        }
    }
    latest
}

fn updated_since(record: &AgentTaskRunRecord, cutoff: chrono::DateTime<chrono::Utc>) -> bool {
    let at = record.updated_at.as_deref().unwrap_or(&record.submitted_at);
    chrono::DateTime::parse_from_rfc3339(at).is_ok_and(|at| at >= cutoff)
}

fn row(record: &AgentTaskRunRecord) -> CookStatusRow {
    let summary = cook_summary_with_attempts(record, &[]);
    let state = CookRunState::of(record);
    let cook_id = cook_id(record).unwrap_or(&record.run_id).to_string();
    let command = |args: &[&str]| {
        cook_recovery_command_with_prefix(&cook_recovery_command_prefix_for_record(record), args)
    };
    let in_flight = !state.terminal || summary.phase == "continuing";
    let next_action = if in_flight {
        Some(command(&["status", &cook_id, "--watch"]))
    } else if summary.pr_url.is_some() {
        None
    } else if state.recoverable {
        Some(command(&["recover", &cook_id]))
    } else {
        Some(command(&["diagnose", &cook_id]))
    };
    CookStatusRow {
        run_id: Some(record.run_id.clone()),
        state: summary.status,
        phase: summary.phase,
        blocker_code: CookDelivery::from_run_metadata(&record.metadata)
            .and_then(|delivery| delivery.blocker_code())
            .map(|code| code.as_str().to_string()),
        pr_url: summary.pr_url,
        next_action,
        cook_id,
    }
}

fn not_found(id: &str) -> CookStatusRow {
    CookStatusRow {
        cook_id: id.to_string(),
        run_id: None,
        state: "not_found".to_string(),
        phase: "unknown".to_string(),
        blocker_code: None,
        pr_url: None,
        next_action: Some(cook_recovery_command_with_prefix(
            "homeboy",
            &["status", id],
        )),
    }
}

#[cfg(test)]
#[path = "cook_status_batch_tests.rs"]
mod tests;
