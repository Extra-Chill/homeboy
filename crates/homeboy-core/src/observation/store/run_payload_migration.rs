//! v32 data repair 4: rewrite the three superseded attempt payload shapes.

use rusqlite::params;
use serde_json::Value;

use super::cook_scheduler_migration::{inline_reference, mark_repaired, needs_repair};
use super::metadata_payloads::resolve_metadata_payload;
use super::{begin_control_plane_write, sqlite_error, ObservationStore};
use crate::api_jobs::{record_runner_guard_diagnostic, JobEvent, RunnerJobTerminal};
use crate::{Error, Result};

const OPERATION: &str = "rewrite legacy run payloads";
const BATCH_SIZE: usize = 32;
const LEGACY_EVENTS: &str = "runner_job_events";
const TERMINAL: &str = "runner_job_terminal";

impl ObservationStore {
    pub(super) fn migrate_legacy_run_payloads(&self) -> Result<()> {
        let mut after = String::new();
        loop {
            // Keep any newly published blobs live until the row commits. Both
            // locks are released between batches, including on error.
            let _payload_guard = self.metadata_payload_lock(false)?;
            let tx = begin_control_plane_write(&self.connection, OPERATION)?;
            if !needs_repair(&tx).map_err(sqlite_error(OPERATION))? {
                return Ok(());
            }
            let rows = {
                // Page by the stable primary key, including non-attempts in
                // the limit so sparse matches cannot extend the writer hold.
                let mut stmt = tx
                    .prepare(
                        "SELECT id, CASE WHEN kind = 'agent-task' THEN metadata_json END
                         FROM runs WHERE id > ?1 ORDER BY id LIMIT ?2",
                    )
                    .map_err(sqlite_error(OPERATION))?;
                let rows = stmt
                    .query_map(params![after, BATCH_SIZE], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                    })
                    .map_err(sqlite_error(OPERATION))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(sqlite_error(OPERATION))?
            };
            let done = rows.len() < BATCH_SIZE;
            for (id, raw) in rows {
                after = id;
                let Some(raw) = raw else { continue };
                let mut document = serde_json::from_str(&raw)
                    .map_err(|e| Error::internal_json(e.to_string(), Some(after.clone())))?;
                if self.rewrite_legacy_run_payloads(&mut document)? {
                    tx.execute(
                        "UPDATE runs SET metadata_json = ?1 WHERE id = ?2",
                        params![self.serialize_with_payloads(&document)?, after],
                    )
                    .map_err(sqlite_error(OPERATION))?;
                }
            }
            if done {
                // If interrupted before this commit, replaying earlier batches
                // is safe: only documents still containing legacy data change.
                mark_repaired(&tx)?;
            }
            tx.commit().map_err(sqlite_error(OPERATION))?;
            if done {
                return Ok(());
            }
        }
    }

    fn rewrite_legacy_run_payloads(&self, document: &mut Value) -> Result<bool> {
        inline_reference(self, document)?;
        let mut changed = self.rewrite_run_runner_evidence(document)?;
        let has_aggregate = document
            .get("agent_task_aggregate")
            .is_some_and(|v| !v.is_null());
        let Some(record) = document.get_mut("agent_task_run") else {
            return Ok(changed);
        };
        inline_reference(self, record)?;
        let pending = matches!(
            record
                .pointer("/lifecycle/execution/state")
                .or_else(|| record.get("state"))
                .and_then(Value::as_str),
            Some("queued" | "running")
        );
        let Some(metadata) = record.get_mut("metadata") else {
            return Ok(changed);
        };
        inline_reference(self, metadata)?;
        let recoverable_disconnect = matches!(
            metadata
                .pointer("/pre_execution_failure/error_code")
                .and_then(Value::as_str),
            Some("runner.controller_disconnected" | "runner.job_lost")
        );
        // Until projection commits an aggregate, recovery may still need the
        // full result, just as it does for a newly observed terminal result.
        let terminal = take_terminal(
            self,
            metadata,
            !has_aggregate && (pending || recoverable_disconnect),
        )?;
        for key in ["retry_origin", "live_cancellation"] {
            if let Some(evidence) = metadata.get_mut(key) {
                inline_reference(self, evidence)?;
                if let Some(projection) = take_terminal(self, evidence, false)? {
                    if evidence[TERMINAL].is_null() {
                        evidence[TERMINAL] = projection;
                    }
                    changed = true;
                }
            }
        }
        changed |= self.rewrite_finalization_receipt(metadata)?;
        if let Some(projection) = terminal {
            if record[TERMINAL].is_null() {
                record[TERMINAL] = projection;
            }
            changed = true;
        }
        Ok(changed)
    }
}

fn take_terminal(
    store: &ObservationStore,
    metadata: &mut Value,
    preserve_result: bool,
) -> Result<Option<Value>> {
    let Some(raw) = metadata.get_mut(LEGACY_EVENTS) else {
        return Ok(None);
    };
    let events = resolve_metadata_payload(raw, &store.artifact_root()?)?;
    let Some(array) = events.as_array() else {
        return Ok(None);
    };
    let terminal = if let Ok(events) = serde_json::from_value::<Vec<JobEvent>>(events.clone()) {
        if preserve_result {
            RunnerJobTerminal::from_events(&events)
        } else {
            RunnerJobTerminal::compact_from_events(&events)
        }
    } else {
        // Early untyped entries can carry terminal facts, but prove no job identity.
        let events: Vec<_> = array.iter().filter_map(lenient_event).collect();
        let mut terminal = RunnerJobTerminal::compact_from_events(&events);
        terminal.runner_job_id = None;
        terminal.event_count = array.len();
        terminal
    };
    let metadata = metadata
        .as_object_mut()
        .expect("events are an object field");
    metadata.remove(LEGACY_EVENTS);
    record_runner_guard_diagnostic(metadata, &events);
    Ok(Some(
        serde_json::to_value(terminal).expect("serializable runner terminal"),
    ))
}

fn lenient_event(raw: &Value) -> Option<JobEvent> {
    Some(JobEvent {
        sequence: raw["sequence"].as_u64().unwrap_or(0),
        job_id: raw["job_id"]
            .as_str()
            .and_then(|job_id| uuid::Uuid::parse_str(job_id).ok())
            .unwrap_or_else(uuid::Uuid::nil),
        kind: serde_json::from_value(raw.get("kind")?.clone()).ok()?,
        timestamp_ms: raw["timestamp_ms"].as_u64().unwrap_or(0),
        message: raw["message"].as_str().map(str::to_string),
        data: raw.get("data").cloned(),
    })
}
