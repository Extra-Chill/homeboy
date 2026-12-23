//! v32 data repairs: rewrite legacy attempt payloads (4), then drop dead
//! runner execution event arrays (5), then move Cook identity into the typed
//! `cook_membership` field (6).

use rusqlite::params;
use serde_json::{json, Value};

use super::cook_scheduler_migration::{data_version, inline_reference, mark_version};
use super::metadata_payloads::resolve_metadata_payload;
use super::{begin_control_plane_write, sqlite_error, ObservationStore};
use crate::api_jobs::{record_runner_guard_diagnostic, JobEvent, RunnerJobTerminal};
use crate::{Error, Result};

const OPERATION: &str = "rewrite legacy run payloads";
const BATCH_SIZE: usize = 32;
const ATTEMPT_PAYLOAD_VERSION: i64 = 4;
const RUNNER_EVENTS_VERSION: i64 = 5;
pub(super) const REPAIRED_VERSION: i64 = 6;
const LEGACY_EVENTS: &str = "runner_job_events";
const TERMINAL: &str = "runner_job_terminal";

impl ObservationStore {
    pub(super) fn migrate_run_payloads(&self) -> Result<()> {
        self.migrate_run_payload_batches(ATTEMPT_PAYLOAD_VERSION, "agent-task", |document| {
            self.rewrite_legacy_run_payloads(document)
        })?;
        self.migrate_run_payload_batches(RUNNER_EVENTS_VERSION, "runner_execution", |document| {
            // Rendering and recovery use runner_terminal_projection. Never
            // hydrate the events themselves, even when stored as a blob.
            inline_reference(self, document)?;
            Ok(document
                .as_object_mut()
                .is_some_and(|object| object.remove(LEGACY_EVENTS).is_some()))
        })?;
        if data_version(&self.connection).map_err(sqlite_error(OPERATION))? < REPAIRED_VERSION {
            // Before the first batch, so no older writer can slip in behind it.
            self.connection
                .execute_batch(&membership_triggers())
                .map_err(sqlite_error(OPERATION))?;
        }
        self.migrate_run_payload_batches(REPAIRED_VERSION, "agent-task", |document| {
            self.move_cook_membership(document)
        })
    }

    fn migrate_run_payload_batches(
        &self,
        version: i64,
        kind: &str,
        rewrite: impl Fn(&mut Value) -> Result<bool>,
    ) -> Result<()> {
        if data_version(&self.connection).map_err(sqlite_error(OPERATION))? >= version {
            return Ok(());
        }
        let mut after = String::new();
        loop {
            // Keep any newly published blobs live until the row commits. Both
            // locks are released between batches, including on error.
            let _payload_guard = self.metadata_payload_lock(false)?;
            let tx = begin_control_plane_write(&self.connection, OPERATION)?;
            if data_version(&tx).map_err(sqlite_error(OPERATION))? >= version {
                return Ok(());
            }
            let rows = {
                // Page by the stable primary key, including other kinds in
                // the limit so sparse matches cannot extend the writer hold.
                let mut stmt = tx
                    .prepare(
                        "SELECT id, CASE WHEN kind = ?3 THEN metadata_json END
                         FROM runs WHERE id > ?1 ORDER BY id LIMIT ?2",
                    )
                    .map_err(sqlite_error(OPERATION))?;
                let rows = stmt
                    .query_map(params![after, BATCH_SIZE, kind], |row| {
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
                if rewrite(&mut document)? {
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
                mark_version(&tx, version)?;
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
        let pending = is_pending(record);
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
        changed |= self.rewrite_finalization_receipt(metadata)?;
        if let Some(projection) = terminal {
            if record[TERMINAL].is_null() {
                record[TERMINAL] = projection;
            }
            changed = true;
        }
        Ok(changed)
    }

    fn move_cook_membership(&self, document: &mut Value) -> Result<bool> {
        inline_reference(self, document)?;
        let Some(record) = document.get_mut("agent_task_run") else {
            return Ok(false);
        };
        inline_reference(self, record)?;
        let in_use = may_have_older_process(record);
        let Some(metadata) = record.get_mut("metadata") else {
            return Ok(false);
        };
        inline_reference(self, metadata)?;
        let Some(cook_id) = metadata["cook_id"].as_str().map(str::to_string) else {
            return Ok(false);
        };
        let attempt = metadata["cook_attempt"].as_u64();
        if !in_use {
            let metadata = metadata.as_object_mut().expect("cook_id is a field");
            metadata.remove("cook_id");
            metadata.remove("cook_attempt");
        }
        let mut changed = !in_use;
        // A newer writer may already have named the Cook, without its attempt.
        let membership = &mut record["cook_membership"];
        if membership.is_null() {
            *membership = json!({ "cook_id": cook_id });
            changed = true;
        }
        if let Some(attempt) = attempt {
            if membership["cook_id"] == cook_id && membership["attempt"].is_null() {
                membership["attempt"] = json!(attempt);
                changed = true;
            }
        }
        Ok(changed)
    }
}

fn is_pending(record: &Value) -> bool {
    matches!(
        record
            .pointer("/lifecycle/execution/state")
            .or_else(|| record.get("state"))
            .and_then(Value::as_str),
        Some("queued" | "running")
    )
}

/// Whether a process started before the upgrade may still be working on this
/// run. It finds the Cook only through the old keys, so they stay beside the
/// typed field. A Cook keeps running gates and publishing after its attempt
/// ends, so a run written in the last day counts too.
fn may_have_older_process(record: &Value) -> bool {
    is_pending(record)
        || record["updated_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| chrono::Utc::now().signed_duration_since(at).num_days() < 1)
}

/// An older process drops `cook_membership`, a field it does not know, from
/// every record it writes. SQLite restores it inside that same write, from the
/// old keys or else from the row being replaced, so no reader needs a fallback.
/// Only repaired stores carry these triggers; the next data repair drops them.
fn membership_triggers() -> String {
    const RUN: &str = "$.agent_task_run";
    [
        ("insert", "INSERT", "NULL"),
        ("update", "UPDATE OF metadata_json", "OLD.metadata_json"),
    ]
    .map(|(name, event, replaced)| {
        format!(
            "CREATE TRIGGER IF NOT EXISTS runs_keep_cook_membership_on_{name}
             AFTER {event} ON runs
             WHEN NEW.kind = 'agent-task'
               AND json_type(NEW.metadata_json, '{RUN}.run_id') = 'text'
               AND json_type(NEW.metadata_json, '{RUN}.cook_membership') IS NULL
               AND (json_type(NEW.metadata_json, '{RUN}.metadata.cook_id') = 'text'
                    OR json_type({replaced}, '{RUN}.cook_membership') = 'object')
             BEGIN
               UPDATE runs SET metadata_json = json_set(metadata_json, '{RUN}.cook_membership', json(
                 CASE WHEN json_type(NEW.metadata_json, '{RUN}.metadata.cook_id') = 'text'
                 THEN json_object(
                   'cook_id', json_extract(NEW.metadata_json, '{RUN}.metadata.cook_id'),
                   'attempt', json_extract(NEW.metadata_json, '{RUN}.metadata.cook_attempt'))
                 ELSE json_extract({replaced}, '{RUN}.cook_membership') END))
               WHERE id = NEW.id;
             END;"
        )
    })
    .concat()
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn opening_v4_repairs_only_top_level_runner_execution_events_once() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("observations.sqlite");
        drop(ObservationStore::open_initialized_at(&path).unwrap());
        let db = Connection::open(&path).unwrap();
        let metadata = json!({
            "runner_job_events": [{"sequence": 1}],
            "runner_terminal_projection": {"state": "terminal_checkpointed"},
            "evidence": {"runner_job_events": ["unrelated nested field"]},
        });
        db.pragma_update(None, "user_version", 4).unwrap();
        db.execute(
            "INSERT INTO runs(id, kind, started_at, status)
             VALUES ('execution', 'runner_execution', '2026-01-01T00:00:00Z', 'pass'),
                    ('other', 'agent-task', '2026-01-01T00:00:00Z', 'pass')",
            [],
        )
        .unwrap();
        db.execute("UPDATE runs SET metadata_json = ?1", [metadata.to_string()])
            .unwrap();

        let store = ObservationStore::open_initialized_at(&path).unwrap();
        let read_metadata =
            |store: &ObservationStore, id| store.get_run(id).unwrap().unwrap().metadata_json;
        let mut expected = metadata.clone();
        expected.as_object_mut().unwrap().remove(LEGACY_EVENTS);
        assert_eq!(read_metadata(&store, "execution"), expected);
        assert_eq!(read_metadata(&store, "other"), metadata);
        assert_eq!(data_version(&db).unwrap(), REPAIRED_VERSION);

        let change_count = || -> i64 {
            db.pragma_query_value(None, "data_version", |row| row.get(0))
                .unwrap()
        };
        let after_repair = change_count();
        let reopened = ObservationStore::open_initialized_at(&path).unwrap();
        assert_eq!(read_metadata(&reopened, "execution"), expected);
        assert_eq!(change_count(), after_repair, "a second open must not write");
    }
}
