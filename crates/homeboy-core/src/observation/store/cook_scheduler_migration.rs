//! Repair v32 lifecycle payloads in place. Repair 1 rewrites the payloads
//! written before #19981 removed `Scheduled`. Repair 2 closes the promotion
//! progress of settled agent-task runs whose promotion owner is dead, which
//! builds before #20411 left active forever. Repair 3 stamps `metadata.cook_id`
//! on runs a Cook recipe declares, so a Cook attempt resolves its recipe
//! without scanning every recipe (#16368). These are data repairs, not schema
//! upgrades or lifecycle transitions.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::metadata_payloads::{load_metadata_reference, REFERENCE};
use super::run_payload_migration::REPAIRED_VERSION;
use super::{begin_control_plane_write, sqlite_error, ObservationStore};
use crate::api_jobs::JobStatus;
use crate::process::{recorded_process_identity_state, ProcessIdentityState, ProcessStartIdentity};
use crate::{Error, Result};

// The schema version lives in schema_migrations. Reserve user_version for
// within-schema data repairs, which must commit with their rewritten rows.
const COOK_SCHEDULER_VERSION: i64 = 3;
const OPERATION: &str = "repair legacy agent-task lifecycle payloads";

pub(super) fn mark_repaired(connection: &Connection) -> Result<()> {
    mark_version(connection, REPAIRED_VERSION)
}

pub(super) fn needs_repair(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(data_version(connection)? < REPAIRED_VERSION)
}

pub(super) fn mark_version(connection: &Connection, version: i64) -> Result<()> {
    connection
        .pragma_update(None, "user_version", version)
        .map_err(sqlite_error(OPERATION))
}

pub(super) fn data_version(connection: &Connection) -> rusqlite::Result<i64> {
    connection.pragma_query_value(None, "user_version", |row| row.get(0))
}

impl ObservationStore {
    pub(super) fn migrate_lifecycle_payloads(&self) -> Result<()> {
        if !needs_repair(&self.connection).map_err(sqlite_error(OPERATION))?
            || !super::schema::is_current_schema(&self.connection)?
        {
            return Ok(());
        }
        self.migrate_cook_schedulers()?;
        self.migrate_run_payloads()
    }

    fn migrate_cook_schedulers(&self) -> Result<()> {
        if data_version(&self.connection).map_err(sqlite_error(OPERATION))?
            >= COOK_SCHEDULER_VERSION
        {
            return Ok(());
        }
        // Keep payloads published by the rewrite safe from the sweeper until
        // the transaction that references them has committed.
        let _payload_guard = self.metadata_payload_lock(false)?;
        let tx = begin_control_plane_write(&self.connection, OPERATION)?;
        if data_version(&tx).map_err(sqlite_error(OPERATION))? < COOK_SCHEDULER_VERSION {
            let mut candidates = tx.prepare(
                "SELECT id, metadata_json FROM runs WHERE kind = 'agent-task' AND (
                    json_extract(metadata_json, '$.agent_task_run.cook_continuation.scheduler.status') = 'scheduled'
                    OR json_type(metadata_json, '$.metadata_payload') IS NOT NULL
                    OR json_type(metadata_json, '$.agent_task_run.metadata_payload') IS NOT NULL
                    OR json_type(metadata_json, '$.agent_task_run.cook_continuation.metadata_payload') IS NOT NULL
                    OR json_type(metadata_json, '$.agent_task_run.cook_continuation.scheduler.metadata_payload') IS NOT NULL
                    OR (
                        json_extract(metadata_json, '$.agent_task_run.metadata.promotion_progress.active') = 1
                        AND json_extract(metadata_json, '$.agent_task_run.state') NOT IN ('queued', 'running')
                    )
                )",
            ).map_err(sqlite_error(OPERATION))?;
            let mut rows = candidates.query([]).map_err(sqlite_error(OPERATION))?;
            // Stage only the replacements. Updating runs while traversing its
            // indexes could otherwise cause the cursor to skip or repeat rows.
            let mut replacements = Vec::new();
            while let Some(row) = rows.next().map_err(sqlite_error(OPERATION))? {
                let id: String = row.get(0).map_err(sqlite_error(OPERATION))?;
                let raw: String = row.get(1).map_err(sqlite_error(OPERATION))?;
                let mut metadata = serde_json::from_str(&raw)
                    .map_err(|error| Error::internal_json(error.to_string(), Some(id.clone())))?;
                let scheduler = repair_scheduler(self, &tx, &mut metadata)?;
                if close_orphaned_promotion(self, &mut metadata)? || scheduler {
                    replacements.push((id, self.serialize_with_payloads(&metadata)?));
                }
            }
            for (id, cook_id) in recipe_attempt_owners(self)? {
                let raw: Option<String> = tx
                    .query_row(
                        "SELECT metadata_json FROM runs WHERE id = ?1 AND kind = 'agent-task'",
                        [&id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(sqlite_error(OPERATION))?;
                let Some(raw) = raw else { continue };
                let staged = replacements
                    .iter()
                    .position(|(staged, _)| *staged == id)
                    .map(|index| replacements.swap_remove(index).1);
                let mut metadata: Value = serde_json::from_str(staged.as_deref().unwrap_or(&raw))
                    .map_err(|error| {
                    Error::internal_json(error.to_string(), Some(id.clone()))
                })?;
                let stamped = stamp_cook_id(self, &mut metadata, &cook_id)?;
                if stamped || staged.is_some() {
                    replacements.push((id, self.serialize_with_payloads(&metadata)?));
                }
            }
            for (id, metadata) in replacements {
                tx.execute(
                    "UPDATE runs SET metadata_json = ?1 WHERE id = ?2",
                    params![metadata, id],
                )
                .map_err(sqlite_error(OPERATION))?;
            }
            mark_version(&tx, COOK_SCHEDULER_VERSION)?;
        }
        tx.commit().map_err(sqlite_error(OPERATION))
    }
}

pub(super) fn inline_reference(store: &ObservationStore, value: &mut Value) -> Result<()> {
    if value.get(REFERENCE).is_some() {
        if let Some(payload) = load_metadata_reference(value, &store.artifact_root()?)? {
            *value = (*payload).clone();
        }
    }
    Ok(())
}

/// Every `run_id -> cook_id` that a durable Cook recipe declares. Unreadable
/// recipes declare nothing.
fn recipe_attempt_owners(store: &ObservationStore) -> Result<Vec<(String, String)>> {
    let Some(root) = store.data_root().map(|root| root.join("agent-task-cooks")) else {
        return Ok(Vec::new());
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Ok(Vec::new());
    };
    let mut owners = Vec::new();
    for entry in entries.flatten() {
        let Ok(raw) = std::fs::read_to_string(entry.path().join("recipe.json")) else {
            continue;
        };
        let Ok(recipe) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(cook_id) = recipe["cook_id"].as_str() else {
            continue;
        };
        for attempt in recipe["attempts"].as_array().into_iter().flatten() {
            if let Some(run_id) = attempt["run_id"].as_str() {
                owners.push((run_id.to_string(), cook_id.to_string()));
            }
        }
    }
    Ok(owners)
}

/// Record the declaring Cook on a run whose record carries no `cook_id`.
fn stamp_cook_id(store: &ObservationStore, metadata: &mut Value, cook_id: &str) -> Result<bool> {
    inline_reference(store, metadata)?;
    let Some(record) = metadata.get_mut("agent_task_run") else {
        return Ok(false);
    };
    inline_reference(store, record)?;
    let Some(record_metadata) = record.get_mut("metadata") else {
        return Ok(false);
    };
    inline_reference(store, record_metadata)?;
    let Some(record_metadata) = record_metadata.as_object_mut() else {
        return Ok(false);
    };
    if record_metadata.contains_key("cook_id") {
        return Ok(false);
    }
    record_metadata.insert("cook_id".into(), json!(cook_id));
    Ok(true)
}

fn repair_scheduler(
    store: &ObservationStore,
    connection: &Connection,
    metadata: &mut Value,
) -> Result<bool> {
    inline_reference(store, metadata)?;
    let Some(record) = metadata.get_mut("agent_task_run") else {
        return Ok(false);
    };
    inline_reference(store, record)?;
    let Some(continuation) = record.get_mut("cook_continuation") else {
        return Ok(false);
    };
    inline_reference(store, continuation)?;
    let Some(scheduler) = continuation.get_mut("scheduler") else {
        return Ok(false);
    };
    inline_reference(store, scheduler)?;
    if scheduler["status"] != "scheduled" {
        return Ok(false);
    }
    let job_id = scheduler["job_id"]
        .as_str()
        .and_then(|id| id.parse::<uuid::Uuid>().ok());
    let status = job_id
        .map(|id| {
            connection
                .query_row(
                    "SELECT status FROM daemon_jobs WHERE job_id = ?1",
                    [id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(sqlite_error(OPERATION))
        })
        .transpose()?
        .flatten();
    if status.as_deref() == Some(JobStatus::Failed.as_str()) {
        *scheduler = json!({
            "status": "failed",
            "error_code": "continuation_scheduler_job_failed",
            "message": format!("Cook continuation scheduler job {} failed", scheduler["job_id"].as_str().unwrap_or_default()),
        });
    } else {
        continuation
            .as_object_mut()
            .expect("scheduler is an object field")
            .remove("scheduler");
    }
    if let (Some(job_id), Some(status)) = (job_id, status.as_deref()) {
        if status == JobStatus::Queued.as_str() || status == JobStatus::Running.as_str() {
            // #19981's StoredRunOwner wire shape. Never replace a scheduler
            // already bound by a newer writer or disturb any other role.
            let owners = record
                .as_object_mut()
                .expect("continuation is an object field")
                .entry("run_owners")
                .or_insert_with(|| json!([]));
            inline_reference(store, owners)?;
            let owners = owners.as_array_mut().ok_or_else(|| {
                Error::internal_unexpected(
                    "Cannot migrate Cook continuation scheduler: run_owners is not an array",
                )
            })?;
            if !owners
                .iter()
                .any(|owner| owner["role"] == "continuation_scheduler")
            {
                owners.push(json!({"role": "continuation_scheduler", "job_id": job_id}));
            }
        }
    }
    Ok(true)
}

/// Close the active promotion progress of a settled run whose promotion owner
/// process is dead or not recorded. Every progress write records its process
/// as the promotion owner, so a missing owner carries nothing. A live owner, a
/// claimed continuation, or a run still queued or running, is left untouched.
fn close_orphaned_promotion(store: &ObservationStore, metadata: &mut Value) -> Result<bool> {
    inline_reference(store, metadata)?;
    let Some(record) = metadata.get_mut("agent_task_run") else {
        return Ok(false);
    };
    inline_reference(store, record)?;
    if matches!(record["state"].as_str(), Some("queued" | "running") | None)
        || record["metadata"]["promotion_progress"]["active"] != true
        || record["cook_continuation"]["work"]["state"] == "claimed"
    {
        return Ok(false);
    }
    let owner = record["run_owners"]
        .as_array()
        .and_then(|owners| owners.iter().find(|owner| owner["role"] == "promotion"));
    let owner_dead = owner.is_none()
        || owner
            .and_then(|owner| {
                let pid = u32::try_from(owner["pid"].as_u64()?).ok()?;
                let start_identity =
                    serde_json::from_value::<ProcessStartIdentity>(owner["start_identity"].clone())
                        .ok();
                Some(matches!(
                    recorded_process_identity_state(
                        pid,
                        start_identity.as_ref(),
                        owner["boot_id"].as_str()
                    ),
                    ProcessIdentityState::Dead | ProcessIdentityState::IdentityMismatch
                ))
            })
            .unwrap_or(false);
    if !owner_dead {
        return Ok(false);
    }
    let detail = "promotion owner is gone";
    let progress = &mut record["metadata"]["promotion_progress"];
    progress["active"] = json!(false);
    progress["phase"] = json!("terminal");
    progress["detail"] = json!(detail);
    progress["last_progress"] = json!(detail);
    progress["updated_at"] = json!(chrono::Utc::now().to_rfc3339());
    Ok(true)
}
