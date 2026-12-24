//! v32 data repairs: rewrite legacy attempt payloads (4), then drop dead
//! runner execution event arrays (5), then move Cook identity into the typed
//! `cook_membership` field (6), submission identity into `submission` (7),
//! Cook delivery into `cook_delivery` (8), the evidence accepting a candidate
//! depends on into `candidate_acceptance` (9), what ending or recovering a run
//! left behind into `terminal_evidence` (10), what the controller recorded
//! about its provider into `runner_observation.provider_execution` (11), the
//! source it was materialized from into `materialization` (12), what the
//! Cook's controller last reported into `cook_progress` (13), the ledger of
//! provider runs into `provider_executions` (14), and what the controller
//! decides from about the run into `controller_record` (15).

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
const COOK_MEMBERSHIP_VERSION: i64 = 6;
const SUBMISSION_VERSION: i64 = 7;
const DELIVERY_VERSION: i64 = 8;
const ACCEPTANCE_VERSION: i64 = 9;
const EVIDENCE_VERSION: i64 = 10;
const EXECUTION_VERSION: i64 = 11;
const MATERIALIZATION_VERSION: i64 = 12;
const PROGRESS_VERSION: i64 = 13;
const LEDGER_VERSION: i64 = 14;
pub(super) const REPAIRED_VERSION: i64 = 15;
const LEGACY_EVENTS: &str = "runner_job_events";
const TERMINAL: &str = "runner_job_terminal";
const RUN: &str = "$.agent_task_run";
/// Run metadata keys and the `submission` field that replaced each.
const SUBMISSION_KEYS: [(&str, &str); 4] = [
    ("controller_identity", "controller_identity"),
    ("cook_repository_identity", "repository"),
    ("fanout", "fanout"),
    ("control_plane_submission", "control_plane"),
];
/// Run metadata keys and the `cook_delivery` field that replaced each. The old
/// `cook_delivery` record filled three of them.
const DELIVERY_KEYS: [(&str, &str); 6] = [
    ("cook_delivery", "delivery"),
    ("cook_delivery", "artifacts"),
    ("cook_delivery", "outcome"),
    ("partial_delivery", "partial_delivery"),
    ("publication_identity", "publication_identity"),
    ("recovery_review_form", "recovery_review_form"),
];
/// Run metadata keys and the `candidate_acceptance` field that replaced each.
const ACCEPTANCE_KEYS: [(&str, &str); 3] = [
    ("candidate_adoption_replacements", "adoption_replacements"),
    ("candidate_preserved", "candidate_preserved"),
    ("cook_dispatch_acceptance_receipts", "dispatch_receipts"),
];
/// Run metadata keys and the `terminal_evidence` field that replaced each. An
/// interrupted owner was also copied into `INTERRUPTED_OWNER_COPIES`.
const EVIDENCE_KEYS: [(&str, &str); 6] = [
    ("interrupted_owner", "interrupted_owner"),
    ("artifact_projection", "artifact_projection"),
    (
        "recovered_controller_disconnect",
        "recovered_controller_disconnect",
    ),
    ("pre_execution_recovery", "pre_execution_recovery"),
    ("cancelled_stale_running", "cancelled_stale_running"),
    (
        "detached_cook_handoff_cancellation",
        "detached_handoff_cancellation",
    ),
];
const INTERRUPTED_OWNER_COPIES: [(&str, &str); 3] = [
    ("terminal_phase", "interrupted_owner"),
    ("terminal_failure_classification", "interrupted_owner"),
    ("stop_reason", "interrupted_owner"),
];
const PROVIDER_EXECUTION: &str = "runner_observation.provider_execution";
/// Run metadata keys and the `PROVIDER_EXECUTION` field that replaced each. The
/// last three have none: the run's plan holds the route of its first provider,
/// which the rotation repeated, and its provider handles hold their run ids.
const EXECUTION_KEYS: [(&str, &str); 9] = [
    ("provider_state", "state"),
    ("runner_queue", "runner_queue"),
    ("runner_job_last_seen_at", "runner_job_last_seen_at"),
    ("local_provider_ownership", "local_ownership"),
    ("runner_execution_context", "execution_context"),
    ("runner_execution_runtime", "execution_runtime"),
    ("active_provider", "active_provider"),
    ("provider_rotation", "provider_rotation"),
    ("provider_run_ids", "provider_run_ids"),
];
/// Run metadata keys and the `materialization` field that replaced each. The
/// last three have none, as nothing read them: two never varied, and hydration
/// job ids are also in the staging receipt and hydration plan step.
const MATERIALIZATION_KEYS: [(&str, &str); 4] = [
    ("source_checkout", "source_checkout"),
    ("materialization_execution_ids", "execution_ids"),
    ("materialization_owner", "owner"),
    ("materialization_resume", "resume"),
];
/// Run metadata keys and the `cook_progress` field that replaced each. Only
/// the first has one: the run's plan holds the same provision, Cook operations
/// have been claimed in the control-plane outbox since before this repair, and
/// `refs/homeboy/attempt-reset/<run>` still holds what a reset replaced.
const PROGRESS_KEYS: [(&str, &str); 4] = [
    ("cook_progress", "current"),
    ("worktree_provision", "worktree_provision"),
    ("cook_operation_claims", "cook_operation_claims"),
    (
        "fresh_attempt_workspace_reset",
        "fresh_attempt_workspace_reset",
    ),
];
pub(super) const LEDGER: &str = "provider_executions";
/// The run metadata key and the `LEDGER` field that replaced it.
pub(super) const LEDGER_KEYS: [(&str, &str); 1] = [("provider_executions", "entries")];
pub(super) const CONTROLLER: &str = "controller_record";
/// Run metadata keys and the `CONTROLLER` field that replaced each. The staging
/// job and its runner are one binding, read from the first of them.
pub(super) const CONTROLLER_KEYS: [(&str, &str); 8] = [
    ("cook_controller_failure", "failure"),
    ("runner_result_projection", "result_projection"),
    ("lab_staging_controller_job_id", "staging_job"),
    ("lab_staging_controller_runner_id", "staging_runner"),
    ("remote_command", "remote_command"),
    ("recovered_by", "recovered_by"),
    ("client_context", "client"),
    ("control_plane_references", "references"),
];
/// The runner observation of a run that has none, with every field an older
/// process requires.
const EMPTY_OBSERVATION: &str =
    r#"{"status":null,"disconnected":false,"execution":null,"synchronization":null}"#;
/// SQL for a typed field of the run document `new`, which replaces `old`.
pub(super) type Restore = fn(&str, &str) -> String;
/// Until #20917 a gate that failed as its base did had a status, and a candidate
/// it stopped a blocker, of its own. Both were gate failures, and the report in
/// the artifacts still tells them apart.
const RETIRED_DELIVERY_VALUES: [(&str, &str); 2] = [
    (
        r#""state":"accepted_inherited_failure""#,
        r#""state":"failed""#,
    ),
    (r#""code":"gate_baseline_red""#, r#""code":"gate_failed""#),
];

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
                .execute_batch(&typed_field_triggers())
                .map_err(sqlite_error(OPERATION))?;
        }
        self.migrate_run_payload_batches(COOK_MEMBERSHIP_VERSION, "agent-task", |document| {
            self.move_cook_membership(document)
        })?;
        self.migrate_run_payload_batches(SUBMISSION_VERSION, "agent-task", |document| {
            self.move_submission(document)
        })?;
        self.migrate_run_payload_batches(DELIVERY_VERSION, "agent-task", |document| {
            self.move_whole(document, "cook_delivery", &DELIVERY_KEYS, cook_delivery_sql)
        })?;
        self.migrate_run_payload_batches(ACCEPTANCE_VERSION, "agent-task", |document| {
            self.move_whole(
                document,
                "candidate_acceptance",
                &ACCEPTANCE_KEYS,
                candidate_acceptance_sql,
            )
        })?;
        let evidence = [&EVIDENCE_KEYS[..], &INTERRUPTED_OWNER_COPIES[..]].concat();
        self.migrate_run_payload_batches(EVIDENCE_VERSION, "agent-task", |document| {
            self.move_whole(
                document,
                "terminal_evidence",
                &evidence,
                terminal_evidence_sql,
            )
        })?;
        self.migrate_run_payload_batches(EXECUTION_VERSION, "agent-task", |document| {
            self.move_whole(
                document,
                PROVIDER_EXECUTION,
                &EXECUTION_KEYS,
                provider_execution_sql,
            )
        })?;
        self.migrate_run_payload_batches(MATERIALIZATION_VERSION, "agent-task", |document| {
            self.move_whole(
                document,
                "materialization",
                &MATERIALIZATION_KEYS,
                materialization_sql,
            )
        })?;
        self.migrate_run_payload_batches(PROGRESS_VERSION, "agent-task", |document| {
            self.move_whole(document, "cook_progress", &PROGRESS_KEYS, cook_progress_sql)
        })?;
        self.migrate_run_payload_batches(LEDGER_VERSION, "agent-task", |document| {
            self.move_whole(document, LEDGER, &LEDGER_KEYS, provider_ledger_sql)
        })?;
        self.migrate_run_payload_batches(REPAIRED_VERSION, "agent-task", |document| {
            self.move_whole(
                document,
                CONTROLLER,
                &CONTROLLER_KEYS,
                controller_record_sql,
            )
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

    fn move_submission(&self, document: &mut Value) -> Result<bool> {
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
        // The triggers' own expression reads the old keys, so both accept the
        // same values. The run stands in for the row it replaces: what a newer
        // writer already bound wins over the old keys.
        let run = json!({ "agent_task_run": {
            "metadata": &record["metadata"],
            "submission": record.get("submission"),
        }});
        let submission: Option<String> = self
            .connection
            .query_row(
                &format!("SELECT {}", submission_sql("?1", "?1")),
                [run.to_string()],
                |row| row.get(0),
            )
            .map_err(sqlite_error(OPERATION))?;
        let Some(submission) = submission else {
            return Ok(false);
        };
        let submission: Value = serde_json::from_str(&submission)
            .map_err(|e| Error::internal_json(e.to_string(), None))?;
        let mut changed = record.get("submission") != Some(&submission);
        if !in_use {
            if let Some(metadata) = record["metadata"].as_object_mut() {
                for (key, field) in SUBMISSION_KEYS {
                    // A value that did not parse stays, and is still refused.
                    let moved = submission.get(field).is_some_and(|value| value != "");
                    changed |= moved && metadata.remove(key).is_some();
                }
            }
        }
        record["submission"] = submission;
        Ok(changed)
    }

    /// Move `keys` into the typed `target`, a path inside the run, together, or
    /// not at all when one of them cannot be read.
    pub(super) fn move_whole(
        &self,
        document: &mut Value,
        target: &str,
        keys: &[(&str, &str)],
        restore: Restore,
    ) -> Result<bool> {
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
        for (key, field) in keys {
            if let Some(value) = metadata.get_mut(*key) {
                if target == CONTROLLER {
                    // Decisions read inside these, down to a command's words.
                    *value = resolve_metadata_payload(value, &self.artifact_root()?)?;
                    continue;
                }
                inline_reference(self, value)?;
                // Large reports inside stay references: the typed field holds
                // them as such.
                if let Some(value) = value.get_mut(*field) {
                    inline_reference(self, value)?;
                }
            }
        }
        if let Some((parent, _)) = target.split_once('.') {
            if let Some(parent) = record.get_mut(parent) {
                inline_reference(self, parent)?;
            }
        }
        let pointer = format!("/{}", target.replace('.', "/"));
        // As for the submission, the run stands in for the row it replaces.
        let mut run = json!({ "agent_task_run": {
            "metadata": &record["metadata"],
            "provider_handles": record.get("provider_handles"),
        }});
        *field_at(&mut run["agent_task_run"], target) = json!(record.pointer(&pointer));
        let typed: Option<String> = self
            .connection
            .query_row(
                &format!("SELECT {}", restore("?1", "?1")),
                [run.to_string()],
                |row| row.get(0),
            )
            .map_err(sqlite_error(OPERATION))?;
        // A run with a value that did not parse keeps its keys, and is refused.
        let Some(typed) = typed else {
            return Ok(false);
        };
        let typed: Value =
            serde_json::from_str(&typed).map_err(|e| Error::internal_json(e.to_string(), None))?;
        let mut changed = record.pointer(&pointer) != Some(&typed);
        if !in_use {
            if let Some(metadata) = record["metadata"].as_object_mut() {
                for (key, _) in keys {
                    changed |= metadata.remove(*key).is_some();
                }
            }
        }
        if target == PROVIDER_EXECUTION && record["runner_observation"].is_null() {
            record["runner_observation"] =
                serde_json::from_str(EMPTY_OBSERVATION).expect("constant JSON");
        }
        *field_at(record, target) = typed;
        Ok(changed)
    }
}

/// The value at the dotted `path` inside `record`, created when missing.
fn field_at<'a>(record: &'a mut Value, path: &str) -> &'a mut Value {
    path.split('.').fold(record, |value, key| &mut value[key])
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
/// run. It reads identity only from the old keys, so they stay beside the
/// typed fields. A Cook keeps running gates and publishing after its attempt
/// ends, so a run written in the last day counts too.
fn may_have_older_process(record: &Value) -> bool {
    is_pending(record)
        || record["updated_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| chrono::Utc::now().signed_duration_since(at).num_days() < 1)
}

/// An older process drops the typed fields it does not know from every record
/// it writes. SQLite restores them inside that same write, from the old keys or
/// else from the row being replaced, so no reader needs a fallback. Only
/// repaired stores carry these triggers. They can go once no process that old
/// can still be writing.
pub(super) fn typed_field_triggers() -> String {
    let fields: [(&str, Restore); 10] = [
        ("cook_membership", cook_membership_sql),
        ("submission", submission_sql),
        ("cook_delivery", cook_delivery_sql),
        ("candidate_acceptance", candidate_acceptance_sql),
        ("terminal_evidence", terminal_evidence_sql),
        (PROVIDER_EXECUTION, provider_execution_sql),
        ("materialization", materialization_sql),
        ("cook_progress", cook_progress_sql),
        (LEDGER, provider_ledger_sql),
        (CONTROLLER, controller_record_sql),
    ];
    let mut triggers = String::new();
    for (field, restore) in fields {
        let trigger = field.rsplit('.').next().expect("a field name");
        let document = if field == PROVIDER_EXECUTION {
            format!(
                "json_insert(metadata_json, '{RUN}.runner_observation', json('{EMPTY_OBSERVATION}'))"
            )
        } else {
            "metadata_json".to_string()
        };
        for (name, event, replaced) in [
            ("insert", "INSERT", "NULL"),
            ("update", "UPDATE OF metadata_json", "OLD.metadata_json"),
        ] {
            let restored = restore("NEW.metadata_json", replaced);
            triggers.push_str(&format!(
                "CREATE TRIGGER IF NOT EXISTS runs_keep_{trigger}_on_{name}
                 AFTER {event} ON runs
                 WHEN NEW.kind = 'agent-task'
                   AND json_type(NEW.metadata_json, '{RUN}.run_id') = 'text'
                   AND json_type(NEW.metadata_json, '{RUN}.{field}') IS NULL
                   AND {restored} IS NOT NULL
                 BEGIN
                   UPDATE runs
                   SET metadata_json = json_set({document}, '{RUN}.{field}', json({restored}))
                   WHERE id = NEW.id;
                 END;"
            ));
        }
    }
    triggers
}

/// SQL for the `cook_membership` of the run document `new`, which replaces `old`.
fn cook_membership_sql(new: &str, old: &str) -> String {
    format!(
        "(CASE WHEN json_type({new}, '{RUN}.metadata.cook_id') = 'text'
          THEN json_object(
            'cook_id', json_extract({new}, '{RUN}.metadata.cook_id'),
            'attempt', json_extract({new}, '{RUN}.metadata.cook_attempt'))
          ELSE json_extract({old}, '{RUN}.cook_membership') END)"
    )
}

/// SQL for the `submission` of the run document `new`, which replaces `old`, or
/// NULL when neither names one. A key `new` leaves as it was says nothing new,
/// so the typed value in `old` wins over it; a changed key is an older
/// process's own rebinding. Only values the typed field can hold are read.
fn submission_sql(new: &str, old: &str) -> String {
    let value = |path: &str| format!("json_extract({new}, '{RUN}.metadata.{path}')");
    let kind = |path: &str| format!("json_type({new}, '{RUN}.metadata.{path}')");
    let text = |path: &str| format!("{} = 'text'", kind(path));
    // `json_type` names a JSON boolean by its own literal.
    let registered = format!(
        "COALESCE({}, 'false')",
        kind("cook_repository_identity.component_registered")
    );
    let request = |field: &str| format!("control_plane_submission.{field}");
    let texts = ["idempotency_key", "actor", "accepted_at", "plan_sha256"];
    let queue_only = kind(&request("queue_only"));
    let parsed = [
        format!(
            "CASE WHEN {} THEN {} END",
            text("controller_identity"),
            value("controller_identity")
        ),
        format!(
            "CASE WHEN {} AND {registered} IN ('true', 'false') THEN json_object(
               'component_id', {}, 'component_registered', json({registered})) END",
            text("cook_repository_identity.component_id"),
            value("cook_repository_identity.component_id")
        ),
        format!(
            "CASE WHEN {} THEN NULLIF({}, '') END",
            text("fanout.id"),
            value("fanout.id")
        ),
        format!(
            "CASE WHEN {} AND {queue_only} IN ('true', 'false') THEN json_object(
               {}, 'queue_only', json({queue_only})) END",
            texts.map(|field| text(&request(field))).join(" AND "),
            texts
                .map(|field| format!("'{field}', {}", value(&request(field))))
                .join(", ")
        ),
    ];
    let mut columns = Vec::new();
    for ((key, field), parsed) in SUBMISSION_KEYS.into_iter().zip(parsed) {
        let typed = format!("NULLIF(json_extract({old}, '{RUN}.submission.{field}'), '')");
        columns.push(format!(
            "COALESCE(
               CASE WHEN {} IS json_extract({old}, '{RUN}.metadata.{key}') THEN {typed} END,
               {parsed}, {typed}) AS {field}",
            value(key)
        ));
    }
    // Patching an empty object leaves out the fields that are NULL.
    format!(
        "(SELECT json_patch('{{}}', json_object(
            'controller_identity', COALESCE(controller_identity, ''),
            'repository', json(repository),
            'fanout', fanout,
            'control_plane', json(control_plane)))
          FROM (SELECT {})
          WHERE COALESCE(controller_identity, repository, fanout, control_plane) IS NOT NULL)",
        columns.join(", ")
    )
}

/// SQL for the `cook_delivery` of the run document `new`, which replaces `old`.
fn cook_delivery_sql(new: &str, old: &str) -> String {
    let kind = |path: &str| format!("json_type({new}, '{RUN}.metadata.{path}')");
    let all = |paths: &[&str], expected: &str| {
        let kinds: Vec<_> = paths
            .iter()
            .map(|path| format!("{} IS '{expected}'", kind(path)))
            .collect();
        kinds.join(" AND ")
    };
    let readable = |key: &str| {
        match key {
        "cook_delivery" => format!(
            "json_extract({new}, '{RUN}.metadata.cook_delivery.schema') IS 'homeboy/cook-delivery/v2'
             AND {}",
            ["delivery", "artifacts", "outcome"]
                .map(|field| format!(
                    "COALESCE({}, 'null') IN ('object', 'null')",
                    kind(&format!("cook_delivery.{field}"))
                ))
                .join(" AND ")
        ),
        "partial_delivery" => format!(
            "{} AND COALESCE({}, 'null') IN ('text', 'null')",
            all(
                &[
                    "partial_delivery.remaining_scope",
                    "partial_delivery.source"
                ],
                "text",
            ),
            kind("partial_delivery.follow_up_url")
        ),
        "publication_identity" => all(&[key], "text"),
        _ => format!(
            "{} AND {}",
            all(&["recovery_review_form.submission.form"], "object"),
            all(
                &["tool", "model", "operator"]
                    .map(|field| format!("recovery_review_form.submission.{field}"))
                    .each_ref()
                    .map(String::as_str),
                "text",
            )
        ),
    }
    };
    let columns = DELIVERY_KEYS.map(|(key, field)| {
        let part = json_text(new, &format!("{RUN}.metadata.{key}.{field}"));
        let value = match field {
            "delivery" => RETIRED_DELIVERY_VALUES
                .iter()
                .fold(part, |sql, (old, new)| {
                    format!("replace({sql}, '{old}', '{new}')")
                }),
            "artifacts" | "outcome" => part,
            _ => json_text(new, &format!("{RUN}.metadata.{key}")),
        };
        MovedKey {
            key,
            field,
            value,
            readable: readable(key),
        }
    });
    moved_keys_sql(new, old, "cook_delivery", &columns)
}

/// SQL for the `candidate_acceptance` of the run document `new`, which replaces
/// `old`.
fn candidate_acceptance_sql(new: &str, old: &str) -> String {
    // Every entry of the list at `key` holds, at each path, one of these JSON
    // types; `absent` stands for a missing value.
    let entries = |key: &str, shape: &[(&str, &str)]| {
        let mismatches: Vec<_> = shape
            .iter()
            .map(|(path, kinds)| {
                format!(
                    "COALESCE(json_type({new}, entry.fullkey || '.{path}'), 'absent') NOT IN ({kinds})"
                )
            })
            .collect();
        format!(
            "json_type({new}, '{RUN}.metadata.{key}') IS 'array' AND NOT EXISTS (
               SELECT 1 FROM json_each({new}, '{RUN}.metadata.{key}') AS entry WHERE {})",
            mismatches.join(" OR ")
        )
    };
    const TEXT: &str = "'text'";
    const OPTIONAL_TEXT: &str = "'text', 'null', 'absent'";
    const OPTIONAL_INTEGER: &str = "'integer', 'null', 'absent'";
    let columns = ACCEPTANCE_KEYS.map(|(key, field)| MovedKey {
        key,
        field,
        value: json_text(new, &format!("{RUN}.metadata.{key}")),
        readable: match key {
            "candidate_preserved" => {
                format!("json_type({new}, '{RUN}.metadata.{key}') IN ('true', 'false')")
            }
            "cook_dispatch_acceptance_receipts" => entries(
                key,
                &[
                    ("schema", TEXT),
                    ("operation_key", TEXT),
                    ("accepted_at", TEXT),
                    ("receipt.accepted_by", TEXT),
                    ("receipt.runner_id", TEXT),
                    ("receipt.runner_job_id", TEXT),
                ],
            ),
            _ => entries(
                key,
                &[
                    ("candidate_sha", TEXT),
                    ("ai_model", TEXT),
                    ("state", TEXT),
                    ("phase", TEXT),
                    ("active_gate", TEXT),
                    ("started_at", TEXT),
                    ("updated_at", TEXT),
                    ("heartbeat_at", TEXT),
                    ("terminal_error", OPTIONAL_TEXT),
                    ("completed_at", OPTIONAL_TEXT),
                    ("resume_count", "'integer', 'absent'"),
                    ("gate_last_progress_ms_ago", OPTIONAL_INTEGER),
                    ("gate_process_group", OPTIONAL_INTEGER),
                    ("gate_timeout_seconds", OPTIONAL_INTEGER),
                    ("gate_started_at", OPTIONAL_TEXT),
                    ("gate_output_tail", "'text', 'absent'"),
                    ("remediation_run_id", OPTIONAL_TEXT),
                    ("remediation_status_command", OPTIONAL_TEXT),
                    ("superseded_recovery_intent", OPTIONAL_TEXT),
                ],
            ),
        },
    });
    moved_keys_sql(new, old, "candidate_acceptance", &columns)
}

/// SQL for the `terminal_evidence` of the run document `new`, which replaces
/// `old`.
fn terminal_evidence_sql(new: &str, old: &str) -> String {
    let kind =
        |path: &str| format!("COALESCE(json_type({new}, '{RUN}.metadata.{path}'), 'absent')");
    let value = |path: &str| format!("json_extract({new}, '{RUN}.metadata.{path}')");
    let texts = |key: &str, fields: &[&str]| {
        let checks: Vec<_> = fields
            .iter()
            .map(|field| format!("{} = 'text'", kind(&format!("{key}.{field}"))))
            .collect();
        checks.join(" AND ")
    };
    let flag = |path: &str| format!("{} IN ('true', 'false')", kind(path));
    let pids = |path: &str, kinds: &str| {
        format!(
            "{} IN ({kinds}) AND NOT EXISTS (
               SELECT 1 FROM json_each({new}, '{RUN}.metadata.{path}') AS pid
               WHERE pid.type <> 'integer' OR pid.value NOT BETWEEN 0 AND {})",
            kind(path),
            u32::MAX
        )
    };
    let columns = EVIDENCE_KEYS.map(|(key, field)| MovedKey {
        key,
        field,
        value: json_text(new, &format!("{RUN}.metadata.{key}")),
        readable: match key {
            "interrupted_owner" => format!(
                "{} AND {} IN ('harvested', 'unavailable') AND {} AND {}
                 AND {} = 'integer' AND {} >= 0",
                texts(key, &["schema", "cause", "stop_reason", "candidate_status"]),
                value("interrupted_owner.candidate_status"),
                flag("interrupted_owner.provider_budget_consumed"),
                flag("interrupted_owner.in_flight_work_may_be_duplicated"),
                kind("interrupted_owner.provider_executions_consumed"),
                value("interrupted_owner.provider_executions_consumed"),
            ),
            "artifact_projection" => format!(
                "({status} IS 'complete' OR ({status} IN ('pending', 'failed') AND {}))",
                texts(
                    key,
                    &["error", "recovery_action.kind", "recovery_action.command"]
                ),
                status = value("artifact_projection.status"),
            ),
            "recovered_controller_disconnect" => format!("{} = 'object'", kind(key)),
            "pre_execution_recovery" => texts(key, &["schema", "reason", "recovered_at"]),
            "cancelled_stale_running" => flag(key),
            _ => format!(
                "{} AND {} = 'integer' AND {} BETWEEN 0 AND {} AND {} AND {} AND {}",
                texts(key, &["signal"]),
                kind("detached_cook_handoff_cancellation.child_pid"),
                value("detached_cook_handoff_cancellation.child_pid"),
                u32::MAX,
                pids(
                    "detached_cook_handoff_cancellation.signalled_pids",
                    "'array'"
                ),
                pids(
                    "detached_cook_handoff_cancellation.killed_pids",
                    "'array', 'absent'"
                ),
                pids(
                    "detached_cook_handoff_cancellation.surviving_pids",
                    "'array', 'absent'"
                ),
            ),
        },
    });
    // A copy that says something else is a fact this cannot place.
    let copies = INTERRUPTED_OWNER_COPIES.map(|(copy, _)| {
        let owner = if copy == "stop_reason" {
            value("interrupted_owner.stop_reason")
        } else {
            format!(
                "CASE WHEN {} = 'object' THEN 'interrupted_owner' END",
                kind("interrupted_owner")
            )
        };
        format!("({0} IS NULL OR {0} IS {owner})", value(copy))
    });
    format!(
        "(CASE WHEN json_type({old}, '{RUN}.terminal_evidence') IS 'object' OR ({}) THEN {} END)",
        copies.join(" AND "),
        moved_keys_sql(new, old, "terminal_evidence", &columns)
    )
}

/// SQL for the `PROVIDER_EXECUTION` of the run document `new`, which replaces
/// `old`.
fn provider_execution_sql(new: &str, old: &str) -> String {
    let kind =
        |path: &str| format!("COALESCE(json_type({new}, '{RUN}.metadata.{path}'), 'absent')");
    let value = |path: &str| format!("json_extract({new}, '{RUN}.metadata.{path}')");
    let optional_text = |path: &str| format!("{} IN ('text', 'null', 'absent')", kind(path));
    // Patching an empty object leaves out the fields that are NULL.
    let object = |key: &str, fields: &[&str]| {
        let fields: Vec<_> = fields
            .iter()
            .map(|field| format!("'{field}', {}", value(&format!("{key}.{field}"))))
            .collect();
        format!("json_patch('{{}}', json_object({}))", fields.join(", "))
    };
    let columns = EXECUTION_KEYS.map(|(key, field)| MovedKey {
        key,
        field,
        value: match key {
            // The ordering and eligibility recorded beside it never varied.
            "runner_queue" => object(key, &["state", "owner_runner_id"]),
            "active_provider" | "provider_rotation" | "provider_run_ids" => "NULL".to_string(),
            _ => json_text(new, &format!("{RUN}.metadata.{key}")),
        },
        readable: match key {
            "provider_state" => format!(
                "{} IN ('pending', 'queued', 'active', 'synchronizing', 'failed')",
                value(key)
            ),
            "runner_queue" => format!(
                "{} IN ('waiting_for_capacity', 'claimed') AND {}
                 AND COALESCE({}, 'fifo') = 'fifo'
                 AND COALESCE({}, 'runner_capacity_lease') = 'runner_capacity_lease'",
                value("runner_queue.state"),
                optional_text("runner_queue.owner_runner_id"),
                value("runner_queue.ordering"),
                value("runner_queue.dispatch_eligibility"),
            ),
            "runner_job_last_seen_at" => format!("{} = 'text'", kind(key)),
            "local_provider_ownership" => format!(
                "{} IN ('owner_dead', 'provider_failed', 'provider_cancelled')
                 AND {} = 'text' AND {} = 'array' AND NOT EXISTS (
                   SELECT 1 FROM json_each({new}, '{RUN}.metadata.{key}.recovery_identity') AS owner
                   WHERE owner.type NOT IN ('text', 'null'))",
                value("local_provider_ownership.state"),
                kind("local_provider_ownership.reconciled_at"),
                kind("local_provider_ownership.recovery_identity"),
            ),
            // Its reader still checks the digest.
            "runner_execution_context" => format!(
                "{} = 'text' AND {} = 'text' AND {} = 'object'",
                kind("runner_execution_context.schema"),
                kind("runner_execution_context.content_sha256"),
                kind("runner_execution_context.context"),
            ),
            "provider_run_ids" => format!(
                "{} = 'array' AND NOT EXISTS (
                   SELECT 1 FROM json_each({new}, '{RUN}.metadata.{key}') AS id
                   WHERE NOT EXISTS (
                     SELECT 1 FROM json_each({new}, '{RUN}.provider_handles') AS handle
                     WHERE json_extract(handle.value, '$.provider_run_id') IS id.value))",
                kind(key)
            ),
            _ => format!("{} = 'object'", kind(key)),
        },
    });
    moved_keys_sql(new, old, PROVIDER_EXECUTION, &columns)
}

/// SQL for the `materialization` of the run document `new`, which replaces
/// `old`.
fn materialization_sql(new: &str, old: &str) -> String {
    let kind =
        |path: &str| format!("COALESCE(json_type({new}, '{RUN}.metadata.{path}'), 'absent')");
    let value = |path: &str| format!("json_extract({new}, '{RUN}.metadata.{path}')");
    // Every one of these `source_checkout` fields holds one of `kinds`.
    let checkout = |fields: &[&str], kinds: &str| {
        let checks: Vec<_> = fields
            .iter()
            .map(|field| format!("{} IN ({kinds})", kind(&format!("source_checkout.{field}"))))
            .collect();
        checks.join(" AND ")
    };
    const TEXT: &str = "'text'";
    const OPTIONAL_TEXT: &str = "'text', 'null', 'absent'";
    let texts = |path: &str| {
        format!(
            "NOT EXISTS (SELECT 1 FROM json_each({new}, '{RUN}.metadata.{path}') AS item
               WHERE item.type <> 'text')"
        )
    };
    let observed = format!(
        "{} IS 'homeboy/lab-source-checkout/v1' AND {} AND {} AND {}",
        value("source_checkout.schema"),
        checkout(&["local_path"], TEXT),
        checkout(&["git_branch", "git_sha", "git_remote"], OPTIONAL_TEXT),
        checkout(&["dirty"], "'true', 'false', 'null', 'absent'"),
    );
    const EXCEPTIONS: &str = "source_checkout.repository_integrity_evidence.symlink_exceptions";
    let exceptions = ["path", "reason", "target_base64"]
        .map(|field| format!("json_type({new}, item.fullkey || '.{field}') IS NOT 'text'"));
    let evidence = format!(
        "({} OR ({} AND {} = 'array' AND NOT EXISTS (
           SELECT 1 FROM json_each({new}, '{RUN}.metadata.{EXCEPTIONS}') AS item WHERE {})))",
        checkout(&["repository_integrity_evidence"], "'null', 'absent'"),
        checkout(
            &[
                "repository_integrity_evidence.origin",
                "repository_integrity_evidence.sha256",
            ],
            TEXT,
        ),
        kind(EXCEPTIONS),
        exceptions.join(" OR "),
    );
    let synced = format!(
        "{} AND {} AND {} AND {} AND {} AND {} AND {} AND {} AND {evidence}",
        checkout(&["schema"], "'absent'"),
        checkout(
            &["runner_id", "sync_mode", "snapshot_hash", "synced_at"],
            TEXT
        ),
        checkout(&["dirty"], "'true', 'false'"),
        checkout(
            &[
                "local_path",
                "remote_path",
                "workspace_root",
                "git_branch",
                "git_sha",
                "workspace_snapshot_identity",
                "prepared_workspace_original_snapshot_identity",
                "synthetic_checkout_commit",
                "synthetic_checkout_ref",
                "synthetic_checkout_tree",
            ],
            OPTIONAL_TEXT,
        ),
        checkout(&["sync_excludes"], "'array'"),
        texts("source_checkout.sync_excludes"),
        checkout(&["prepared_workspace_update_lineage"], "'array', 'absent'"),
        texts("source_checkout.prepared_workspace_update_lineage"),
    );
    let columns = MATERIALIZATION_KEYS.map(|(key, field)| MovedKey {
        key,
        field,
        value: match key {
            "source_checkout" => json_text(new, &format!("{RUN}.metadata.{key}")),
            _ => "NULL".to_string(),
        },
        readable: match key {
            "source_checkout" => format!("(({observed}) OR ({synced}))"),
            "materialization_execution_ids" => {
                format!("{} = 'array' AND {}", kind(key), texts(key))
            }
            "materialization_owner" => format!("{} IS 'controller_job'", value(key)),
            _ => format!("{} = 'text'", kind(key)),
        },
    });
    moved_keys_sql(new, old, "materialization", &columns)
}

/// SQL for the `cook_progress` of the run document `new`, which replaces `old`.
fn cook_progress_sql(new: &str, old: &str) -> String {
    let kind =
        |path: &str| format!("COALESCE(json_type({new}, '{RUN}.metadata.{path}'), 'absent')");
    let value = |path: &str| format!("json_extract({new}, '{RUN}.metadata.{path}')");
    let every = |fields: &[&str], kinds: &str| {
        let checks: Vec<_> = fields
            .iter()
            .map(|field| format!("{} IN ({kinds})", kind(field)))
            .collect();
        checks.join(" AND ")
    };
    let columns = PROGRESS_KEYS.map(|(key, field)| MovedKey {
        key,
        field,
        value: match key {
            // How the Cook ended is part of its delivery.
            "cook_progress" => format!(
                "json_remove({}, '$.terminal_status', '$.terminal_success', '$.exit_code')",
                json_text(new, &format!("{RUN}.metadata.{key}"))
            ),
            _ => "NULL".to_string(),
        },
        readable: match key {
            "cook_progress" => format!(
                "{} AND {} AND {} AND COALESCE({}, 0) BETWEEN 0 AND {}
                 AND COALESCE({}, 0) >= 0",
                every(
                    &["cook_progress.phase", "cook_progress.updated_at"],
                    "'text'"
                ),
                every(
                    &[
                        "cook_progress.detail",
                        "cook_progress.phase_started_at",
                        "cook_progress.wait_owner",
                        "cook_progress.activity_observed_at",
                    ],
                    "'text', 'null', 'absent'",
                ),
                every(
                    &["cook_progress.attempt", "cook_progress.elapsed_ms"],
                    "'integer', 'null', 'absent'",
                ),
                value("cook_progress.attempt"),
                u32::MAX,
                value("cook_progress.elapsed_ms"),
            ),
            "worktree_provision" => every(
                &["worktree_provision.handle", "worktree_provision.kind"],
                "'text'",
            ),
            "fresh_attempt_workspace_reset" => format!("{} = 'object'", kind(key)),
            // One that never settled may still own its operation.
            _ => format!(
                "{} = 'array' AND NOT EXISTS (
                   SELECT 1 FROM json_each({new}, '{RUN}.metadata.{key}') AS claim
                   WHERE COALESCE(json_extract({new}, claim.fullkey || '.state'), '')
                     NOT IN ('completed', 'failed'))",
                kind(key)
            ),
        },
    });
    moved_keys_sql(new, old, "cook_progress", &columns)
}

/// SQL for the provider execution `LEDGER` of the run document `new`, which
/// replaces `old`.
pub(super) fn provider_ledger_sql(new: &str, old: &str) -> String {
    let list = format!("{RUN}.metadata.provider_executions");
    let kind =
        |path: &str| format!("COALESCE(json_type({new}, entry.fullkey || '.{path}'), 'absent')");
    let value = |path: &str| format!("json_extract({new}, entry.fullkey || '.{path}')");
    let every = |paths: &[&str], kinds: &str| {
        let checks: Vec<_> = paths
            .iter()
            .map(|path| format!("{} IN ({kinds})", kind(path)))
            .collect();
        checks.join(" AND ")
    };
    // Every item of the list or object at `path`, if there is one, is a text.
    let texts = |path: &str| {
        format!(
            "NOT EXISTS (SELECT 1 FROM json_each({new}, entry.fullkey || '.{path}') AS item
               WHERE item.type <> 'text')"
        )
    };
    let count = |path: &str| {
        format!(
            "{} = 'integer' AND {} BETWEEN 0 AND {}",
            kind(path),
            value(path),
            u32::MAX
        )
    };
    const OPTIONAL_TEXT: &str = "'text', 'null', 'absent'";
    const OPTIONAL_LIST: &str = "'array', 'absent'";
    // The secret plan of a launch names its secrets and their sources, and
    // leaves everything else out.
    let context = format!(
        "{} AND {} AND {} AND {} AND {} AND {} AND {} AND {} AND {} AND {} AND {} AND {}
         AND NOT EXISTS (
           SELECT 1 FROM json_each({new}, entry.fullkey || '.launch_context') AS field
           WHERE field.key NOT IN (
             'schema', 'plan_id', 'run_id', 'task_id', 'attempt', 'provider_id', 'backend',
             'workspace_root', 'execution_cwd', 'inherited_env_names', 'public_env',
             'secret_env_plan', 'portable', 'portability_blockers'))
         AND NOT EXISTS (
           SELECT 1 FROM json_each({new}, entry.fullkey || '.launch_context.secret_env_plan') AS field
           WHERE field.key NOT IN ('schema', 'secret_env_names', 'status'))
         AND NOT EXISTS (
           SELECT 1
           FROM json_each({new}, entry.fullkey || '.launch_context.secret_env_plan.status') AS status
           WHERE json_type({new}, status.fullkey || '.name') IS NOT 'text'
             OR json_type({new}, status.fullkey || '.source') IS NOT 'text'
             OR COALESCE(json_type({new}, status.fullkey || '.configured'), 'absent')
               NOT IN ('true', 'false')
             OR json_type({new}, status.fullkey || '.source_env_name') NOT IN ('text', 'null')
             OR json_type({new}, status.fullkey || '.missing_source_env_names') <> 'array'
             OR EXISTS (
               SELECT 1 FROM json_each({new}, status.fullkey || '.missing_source_env_names') AS name
               WHERE name.type <> 'text'))",
        every(
            &[
                "launch_context.schema",
                "launch_context.plan_id",
                "launch_context.task_id",
                "launch_context.provider_id",
                "launch_context.backend",
            ],
            "'text'",
        ),
        count("launch_context.attempt"),
        every(
            &[
                "launch_context.run_id",
                "launch_context.workspace_root",
                "launch_context.execution_cwd",
            ],
            OPTIONAL_TEXT,
        ),
        every(
            &[
                "launch_context.inherited_env_names",
                "launch_context.portability_blockers",
                "launch_context.secret_env_plan.secret_env_names",
                "launch_context.secret_env_plan.status",
            ],
            OPTIONAL_LIST,
        ),
        texts("launch_context.inherited_env_names"),
        texts("launch_context.portability_blockers"),
        texts("launch_context.secret_env_plan.secret_env_names"),
        every(&["launch_context.public_env"], "'object', 'absent'"),
        texts("launch_context.public_env"),
        every(&["launch_context.secret_env_plan"], "'object'"),
        every(&["launch_context.secret_env_plan.schema"], "'text', 'absent'"),
        every(&["launch_context.portable"], "'true', 'false'"),
    );
    let entry = format!(
        "{} AND {} AND {} AND {} IN ('running', 'succeeded', 'candidate_recoverable', 'failed',
           'cancelled', 'timed_out', 'admission_refused')
         AND COALESCE({}, 'runtime_output') IN
           ('runtime_output', 'descendant_activity', 'workspace_activity')
         AND {} AND {}
         AND ({} OR ({context}))",
        every(
            &[
                "task_id",
                "backend",
                "state",
                "started_at",
                "owner_identity",
                "execution_identity",
            ],
            "'text'",
        ),
        count("attempt"),
        every(
            &[
                "model",
                "route",
                "finished_at",
                "heartbeat_at",
                "heartbeat_source",
            ],
            OPTIONAL_TEXT,
        ),
        value("state"),
        value("heartbeat_source"),
        every(&["runtime_evidence"], "'object', 'null', 'absent'"),
        every(
            &[
                "runtime_evidence.stdout",
                "runtime_evidence.stderr",
                "runtime_evidence.structured_progress",
            ],
            OPTIONAL_TEXT,
        ),
        every(&["launch_context"], "'null', 'absent'"),
    );
    let columns = LEDGER_KEYS.map(|(key, field)| MovedKey {
        key,
        field,
        // The task and attempt are the key. Nothing read the others: the run
        // names its owner's process, a heartbeat has the time of the activity
        // it saw, and the capture never varied.
        value: format!(
            "(SELECT json_group_array(json_remove({new} -> entry.fullkey, '$.key',
                '$.owner_pid', '$.owner_linux_starttime_ticks', '$.owner_state',
                '$.workspace_activity_observed_at', '$.post_provider_cleanup_elapsed_ms',
                '$.post_provider_cleanup_finished_at', '$.runtime_evidence.capture'))
              FROM json_each({new}, '{list}') AS entry)"
        ),
        // One entry per task and attempt is what makes a provider run once.
        readable: format!(
            "json_type({new}, '{list}') IS 'array'
             AND NOT EXISTS (SELECT 1 FROM json_each({new}, '{list}') AS entry
               WHERE ({entry}) IS NOT TRUE)
             AND NOT EXISTS (SELECT 1 FROM json_each({new}, '{list}') AS entry
               GROUP BY {}, {} HAVING COUNT(*) > 1)",
            value("task_id"),
            value("attempt"),
        ),
    });
    moved_keys_sql(new, old, LEDGER, &columns)
}

/// SQL for the `CONTROLLER` record of the run document `new`, which replaces
/// `old`.
pub(super) fn controller_record_sql(new: &str, old: &str) -> String {
    let kind =
        |path: &str| format!("COALESCE(json_type({new}, '{RUN}.metadata.{path}'), 'absent')");
    let value = |path: &str| format!("json_extract({new}, '{RUN}.metadata.{path}')");
    let every = |paths: &[&str], kinds: &str| {
        let checks: Vec<_> = paths
            .iter()
            .map(|path| format!("{} IN ({kinds})", kind(path)))
            .collect();
        checks.join(" AND ")
    };
    const TEXT: &str = "'text'";
    const OPTIONAL_TEXT: &str = "'text', 'null', 'absent'";
    const REFERENCE_TEXTS: [&str; 6] = [
        "reference",
        "kind",
        "uri",
        "registered_at",
        "actor",
        "idempotency_digest",
    ];
    let staging = [
        "lab_staging_controller_job_id",
        "lab_staging_controller_runner_id",
    ];
    let columns = CONTROLLER_KEYS.map(|(key, field)| MovedKey {
        key,
        field,
        value: match key {
            "cook_controller_failure" => format!(
                "json_object('message', {}, 'promotion_pre_apply_refusal',
                   json(CASE {} WHEN 'true' THEN 'true' ELSE 'false' END),
                   'diagnostic', json({}))",
                value("cook_controller_failure.message"),
                kind("cook_controller_failure.details.promotion_pre_apply_refusal"),
                json_text(new, &format!("{RUN}.metadata.{key}")),
            ),
            "lab_staging_controller_job_id" => format!(
                "json_object('job_id', {}, 'runner_id', {})",
                value(staging[0]),
                value(staging[1])
            ),
            "lab_staging_controller_runner_id" => "NULL".to_string(),
            // A run nobody asked for by name has an empty one.
            "client_context" => format!(
                "NULLIF(json_patch('{{}}', json_object('caller_context', {}, 'requester', {})), '{{}}')",
                value("client_context.caller_context"),
                value("client_context.requester")
            ),
            _ => json_text(new, &format!("{RUN}.metadata.{key}")),
        },
        readable: match key {
            "cook_controller_failure" => format!(
                "{} = 'object' AND {}",
                kind(key),
                every(&["cook_controller_failure.message"], TEXT)
            ),
            "runner_result_projection" => format!(
                "{} AND {} AND {} AND COALESCE({}, 0) >= 0
                 AND COALESCE({}, 'daemon_replay') = 'daemon_replay'",
                every(&["runner_result_projection.reason"], TEXT),
                every(
                    &[
                        "runner_result_projection.message",
                        "runner_result_projection.source",
                    ],
                    OPTIONAL_TEXT,
                ),
                every(
                    &["runner_result_projection.stdout_bytes"],
                    "'integer', 'null', 'absent'",
                ),
                value("runner_result_projection.stdout_bytes"),
                value("runner_result_projection.source"),
            ),
            "remote_command" => format!(
                "{} = 'array' AND NOT EXISTS (
                   SELECT 1 FROM json_each({new}, '{RUN}.metadata.{key}') AS item
                   WHERE item.type <> 'text')",
                kind(key)
            ),
            "recovered_by" => every(&["recovered_by.run_id", "recovered_by.recovered_at"], TEXT),
            "client_context" => format!(
                "{} = 'object' AND {}",
                kind(key),
                every(
                    &["client_context.caller_context", "client_context.requester"],
                    OPTIONAL_TEXT,
                )
            ),
            "control_plane_references" => format!(
                "{} = 'array' AND NOT EXISTS (
                   SELECT 1 FROM json_each({new}, '{RUN}.metadata.{key}') AS entry
                   WHERE COALESCE(json_extract({new}, entry.fullkey || '.reference_type'), '')
                       NOT IN ('artifact', 'evidence', 'external_reference')
                     OR {}
                     OR EXISTS (SELECT 1 FROM json_each({new}, entry.fullkey) AS field
                       WHERE field.key NOT IN ('reference_type', {})))",
                kind(key),
                REFERENCE_TEXTS
                    .map(|name| format!(
                        "json_type({new}, entry.fullkey || '.{name}') IS NOT 'text'"
                    ))
                    .join(" OR "),
                REFERENCE_TEXTS.map(|name| format!("'{name}'")).join(", "),
            ),
            // The staging job and its runner are read together or not at all.
            _ => every(&staging, TEXT),
        },
    });
    moved_keys_sql(new, old, CONTROLLER, &columns)
}

/// One metadata key moving into a field of a typed object: SQL for the value it
/// holds as JSON text, and for whether the typed field can hold that value.
struct MovedKey {
    key: &'static str,
    field: &'static str,
    value: String,
    readable: String,
}

/// SQL for the JSON text at `path`, so that nulls inside recorded reports
/// survive.
fn json_text(document: &str, path: &str) -> String {
    format!("NULLIF({document} -> '{path}', 'null')")
}

/// SQL for the typed object `target` of the run document `new`, which replaces
/// `old`, or NULL when neither holds one or `new` holds a value that cannot be
/// read and `old` no typed one. As for the submission, an unchanged key says
/// nothing new and a changed one is an older process's own step; a key it
/// removed is one it cleared. Fields no key ever filled stay as they are.
fn moved_keys_sql(new: &str, old: &str, target: &str, columns: &[MovedKey]) -> String {
    let metadata = format!("{RUN}.metadata");
    let typed = format!("json_type({old}, '{RUN}.{target}') IS 'object'");
    let mut fields = Vec::new();
    let mut present = Vec::new();
    let mut unreadable = Vec::new();
    for MovedKey {
        key,
        field,
        value,
        readable,
    } in columns
    {
        let old_key = format!("{metadata}.{key}");
        let current = json_text(new, &old_key);
        let kept = json_text(old, &format!("{RUN}.{target}.{field}"));
        fields.push(format!(
            "SELECT '{field}' AS field, CASE
               WHEN {typed} AND ({current} IS {} OR json_type({new}, '{metadata}') IS NOT 'object'
                 OR json_type({new}, '{metadata}.metadata_payload') IS NOT NULL) THEN {kept}
               WHEN {current} IS NULL THEN NULL
               WHEN {readable} THEN {value}
               ELSE {kept} END AS value",
            json_text(old, &old_key)
        ));
        present.push(format!("{current} IS NOT NULL"));
        unreadable.push(format!("({current} IS NOT NULL AND NOT ({readable}))"));
    }
    let moved: Vec<_> = columns
        .iter()
        .map(|column| format!("'{}'", column.field))
        .collect();
    fields.push(format!(
        "SELECT key, {old} -> fullkey FROM json_each({old}, '{RUN}.{target}')
         WHERE key NOT IN ({})",
        moved.join(", ")
    ));
    format!(
        "(CASE WHEN {typed} OR (({}) AND NOT ({})) THEN
            (SELECT json_group_object(field, json(value)) FROM ({}) WHERE value IS NOT NULL)
          END)",
        present.join(" OR "),
        unreadable.join(" OR "),
        fields.join(" UNION ALL ")
    )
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
