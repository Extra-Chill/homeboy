//! SQLite-backed durable job store.
//!
//! The daemon's durable job queue lives in the observation store
//! (`homeboy-vN.sqlite`, opened through [`open_ledger`]) as one row per job,
//! one row per job event and one row per live submission key. A mutation
//! commits one SQLite transaction that writes only the rows whose content
//! changed, so appending an event to one job inserts one event row and leaves
//! every other job row untouched.
//!
//! `JobStoreInner` stays the in-memory view. [`SqlSyncState`] holds the
//! records this process last read or wrote, by pointer. A record the view
//! still shares with it is unchanged, so a commit neither reads nor serializes
//! it. A mutation of one job commits through [`commit_sql_job`];
//! [`commit_sql_store`] commits whatever the view changed.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use uuid::Uuid;

use super::persistence::{
    insert_tombstone, open_ledger, open_ledger_readonly, tombstone_error,
    JobStoreCompactionEvidence, ReplayTombstone, ReplayTombstoneKind,
};
use super::store::{
    ControllerJobSubmission, DurableJobStore, RemoteRunnerSubmission, Shared, StoredJob,
};
use super::types::{DaemonScope, JobEvent};
use crate::error::{Error, Result};

const REMOTE_RUNNER_KIND: &str = "remote_runner";
const CONTROLLER_KIND: &str = "controller";

/// What this process last read from or wrote to the SQL store. When the
/// database still reports `generation`, the in-memory snapshot is already
/// authoritative and a transaction skips the reload.
#[derive(Debug, Default)]
pub(super) struct SqlSyncState {
    pub(super) generation: Option<i64>,
    jobs: HashMap<Uuid, SyncedJob>,
    submission_keys: HashMap<String, Shared<RemoteRunnerSubmission>>,
    controller_submissions: HashMap<String, Shared<ControllerJobSubmission>>,
    compaction: Option<JobStoreCompactionEvidence>,
}

impl SqlSyncState {
    /// Baseline for an exact historical mutation; dropped again after commit.
    pub(super) fn include_job(&mut self, stored: &Shared<StoredJob>) -> Result<()> {
        self.jobs.insert(stored.job.id, SyncedJob::of(stored)?);
        Ok(())
    }

    /// Drop the baselines of history a rolled-back mutation had loaded: only
    /// `live` jobs remain.
    pub(super) fn retain_jobs(&mut self, live: &HashMap<Uuid, Shared<StoredJob>>) {
        self.jobs.retain(|id, _| live.contains_key(id));
    }

    /// Whether `durable` holds exactly the records of this baseline.
    fn matches(&self, durable: &DurableJobStore) -> bool {
        fn same<T>(a: &HashMap<String, Shared<T>>, b: &HashMap<String, Shared<T>>) -> bool {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| value.same(other)))
        }
        self.generation.is_some()
            && durable.expired_submission_keys.is_empty()
            && durable.expired_controller_submissions.is_empty()
            && self.compaction == durable.compaction
            && self.jobs.len() == durable.jobs.len()
            && durable.jobs.iter().all(|stored| {
                self.jobs
                    .get(&stored.job.id)
                    .is_some_and(|synced| synced.job.same(stored))
            })
            && same(&self.submission_keys, &durable.submission_keys)
            && same(
                &self.controller_submissions,
                &durable.controller_submissions,
            )
    }
}

/// A job as the database holds it.
#[derive(Debug)]
struct SyncedJob {
    job: Shared<StoredJob>,
    body_digest: u64,
}

impl SyncedJob {
    fn of(stored: &Shared<StoredJob>) -> Result<Self> {
        Ok(Self {
            job: stored.clone(),
            body_digest: digest(&job_row_body(stored)?),
        })
    }
}

#[cfg(test)]
thread_local! {
    /// Job and submission rows this thread serialized, so tests can bound the
    /// work of one commit.
    pub(super) static ROWS_SERIALIZED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn digest(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn serialize_error(error: serde_json::Error, what: &str) -> Error {
    Error::internal_json(error.to_string(), Some(format!("serialize {what}")))
}

fn store_error(path: &Path, operation: &str, error: rusqlite::Error) -> Error {
    tombstone_error(path, operation, error)
}

/// The row body of a job: the whole `StoredJob` except its events, which are
/// rows of their own.
fn job_row_body(stored: &StoredJob) -> Result<String> {
    row_body(stored, "daemon job row")
}

fn row_body<T: serde::Serialize>(row: &T, what: &str) -> Result<String> {
    #[cfg(test)]
    ROWS_SERIALIZED.with(|rows| rows.set(rows.get() + 1));
    serde_json::to_string(row).map_err(|error| serialize_error(error, what))
}

fn store_state_exists(connection: &Connection) -> rusqlite::Result<bool> {
    let table: Option<String> = connection
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'daemon_store_state'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if table.is_none() {
        return Ok(false);
    }
    Ok(connection
        .query_row("SELECT 1 FROM daemon_store_state WHERE id = 1", [], |_| {
            Ok(())
        })
        .optional()?
        .is_some())
}

/// Open the SQL store read-only without creating or initializing anything.
/// `None` means no job has been stored yet.
pub(super) fn open_sql_store_readonly(path: &Path) -> Result<Option<Connection>> {
    let Some(connection) = open_ledger_readonly(path)? else {
        return Ok(None);
    };
    let initialized = store_state_exists(&connection)
        .map_err(|error| store_error(path, "inspect daemon job store", error))?;
    Ok(initialized.then_some(connection))
}

pub(super) fn sql_store_initialized(path: &Path) -> Result<bool> {
    Ok(open_sql_store_readonly(path)?.is_some())
}

pub(super) fn read_store_generation(connection: &Connection) -> rusqlite::Result<Option<i64>> {
    connection
        .prepare_cached("SELECT generation FROM daemon_store_state WHERE id = 1")?
        .query_row([], |row| row.get(0))
        .optional()
}

/// Commit counter of the SQL store, `None` before its first open.
pub(crate) fn store_generation_at_path(path: &Path) -> Result<Option<i64>> {
    let Some(connection) = open_sql_store_readonly(path)? else {
        return Ok(None);
    };
    read_store_generation(&connection)
        .map_err(|error| store_error(path, "read daemon job store generation", error))
}

/// Schema the job store adds to the observation store when it first opens it.
pub(crate) const JOB_RETENTION_SCHEMA: &str = include_str!("job_retention.sql");
pub(crate) const TERMINAL_TOTALS_SCHEMA: &str = include_str!("terminal_totals.sql");

/// Open the SQL store for writing, creating its state row the first time.
pub(super) fn open_sql_store(path: &Path) -> Result<Connection> {
    let mut connection = open_ledger(path)?;
    let initialized = store_state_exists(&connection)
        .map_err(|error| store_error(path, "inspect daemon job store", error))?;
    if !initialized {
        connection
            .execute(
                "INSERT OR IGNORE INTO daemon_store_state (id, generation, compaction)
                 VALUES (1, 0, NULL)",
                [],
            )
            .map_err(|error| store_error(path, "initialize daemon job store", error))?;
    }
    connection
        .execute_batch(JOB_RETENTION_SCHEMA)
        .map_err(|error| store_error(path, "initialize daemon maintenance indexes", error))?;
    // Install and backfill atomically so a peer writer cannot leave the totals
    // out of sync between the initial count and trigger creation.
    let totals_exist: bool = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'daemon_terminal_totals')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| store_error(path, "inspect terminal totals", error))?;
    if !totals_exist {
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| store_error(path, "begin terminal totals backfill", error))?;
        tx.execute_batch(TERMINAL_TOTALS_SCHEMA)
            .map_err(|error| store_error(path, "initialize terminal totals", error))?;
        tx.commit()
            .map_err(|error| store_error(path, "commit terminal totals backfill", error))?;
    }
    Ok(connection)
}

/// Read live work and its sync baseline through the existing active index.
/// Terminal history remains in SQL until an explicit read or retention pass.
pub(super) fn load_sql_store(
    connection: &Connection,
    path: &Path,
) -> Result<(DurableJobStore, SqlSyncState)> {
    load_sql_store_view(connection, path, true)
}

pub(super) fn load_sql_store_for_prune(
    connection: &Connection,
    path: &Path,
) -> Result<(DurableJobStore, SqlSyncState)> {
    load_sql_store_view(connection, path, false)
}

pub(super) fn terminal_totals(connection: &Connection, path: &Path) -> Result<(usize, usize)> {
    connection
        .prepare_cached(TERMINAL_RETENTION_BUDGET_QUERY)
        .and_then(|mut stmt| stmt.query_row([], |row| Ok((row.get(0)?, row.get(1)?))))
        .map_err(|error| store_error(path, "read terminal totals", error))
}

/// Read only the terminal rows that can change; protected history is represented
/// by its share of the materialized totals, not by job or event bodies.
pub(super) fn collectible_history(
    connection: &Connection,
    path: &Path,
    collection_deadline: u64,
    workflow_deadline: u64,
) -> Result<Vec<(Uuid, Option<usize>)>> {
    let sql = "SELECT j.job_id, octet_length(j.body) + COALESCE((
                   SELECT SUM(octet_length(e.body)) FROM daemon_job_events e WHERE e.job_id = j.job_id
               ), 0)
               FROM daemon_jobs j INDEXED BY daemon_jobs_collectible
               WHERE j.active = 0 AND json_extract(j.body, '$.controller_job.job_type') IS NOT 'workflow'
               AND COALESCE(json_extract(j.body, '$.job.finished_at_ms'), json_extract(j.body, '$.job.updated_at_ms')) <= ?1
               UNION ALL
               SELECT job_id, NULL FROM daemon_jobs INDEXED BY daemon_jobs_workflow_expiry
               WHERE active = 0 AND json_extract(body, '$.controller_job.job_type') = 'workflow'
                 AND json_extract(body, '$.controller_job.request.expired_at_ms') IS NULL
                 AND COALESCE(json_extract(body, '$.job.finished_at_ms'), json_extract(body, '$.job.updated_at_ms')) <= ?2";
    let read_error = |error| store_error(path, "read collectible terminal history", error);
    let mut stmt = connection.prepare_cached(sql).map_err(read_error)?;
    let rows = stmt
        .query_map(
            params![collection_deadline as i64, workflow_deadline as i64],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<usize>>(1)?)),
        )
        .map_err(read_error)?;
    rows.map(|row| {
        let (id, bytes) = row.map_err(read_error)?;
        let id = Uuid::parse_str(&id).map_err(|error| {
            Error::internal_unexpected(format!("daemon job id `{id}` is not a UUID: {error}"))
        })?;
        Ok((id, bytes))
    })
    .collect()
}

const TERMINAL_RETENTION_BUDGET_QUERY: &str =
    "SELECT jobs, bytes FROM daemon_terminal_totals WHERE id = 1";

const COLLECTION_WINDOW_QUERY: &str = "SELECT EXISTS (SELECT 1 FROM daemon_jobs INDEXED BY daemon_jobs_collectible
    WHERE active = 0 AND json_extract(body, '$.controller_job.job_type') IS NOT 'workflow'
      AND COALESCE(json_extract(body, '$.job.finished_at_ms'), json_extract(body, '$.job.updated_at_ms')) <= ?1)";

const WORKFLOW_EXPIRY_QUERY: &str = "SELECT EXISTS (SELECT 1 FROM daemon_jobs INDEXED BY daemon_jobs_workflow_expiry
    WHERE active = 0 AND json_extract(body, '$.controller_job.job_type') = 'workflow'
      AND json_extract(body, '$.controller_job.request.expired_at_ms') IS NULL
      AND COALESCE(json_extract(body, '$.job.finished_at_ms'), json_extract(body, '$.job.updated_at_ms')) <= ?1)";

/// Whether compaction needs the terminal history that the live mirror no
/// longer holds. This applies the same rules as `compact_terminal_jobs`:
/// - Non-workflow terminal jobs count against the count and byte budgets.
/// - Workflow instances are exempt from both budgets and are due only when
///   one has passed its retention deadline without an expiry marker.
///
/// The durable byte total measures stored JSON payloads, excluding the array
/// separators between events. It is a cheap estimate for the compaction check.
pub(super) fn retention_due(
    connection: &Connection,
    path: &Path,
    limit: usize,
    bytes: usize,
    collection_window_ms: u64,
    inner: &super::store::JobStoreInner,
) -> Result<bool> {
    let workflow = crate::daemon::workflow_job::WORKFLOW_JOB_TYPE;
    let ordinary_terminal = || {
        inner.jobs.values().filter(|stored| {
            stored.job.status.is_terminal()
                && stored
                    .controller_job
                    .as_ref()
                    .is_none_or(|controller| controller.job_type != workflow)
        })
    };
    let deadline = super::persistence::timestamp_ms().saturating_sub(collection_window_ms);
    let eligible: bool = connection
        .prepare_cached(COLLECTION_WINDOW_QUERY)
        .and_then(|mut probe| probe.query_row([deadline as i64], |row| row.get(0)))
        .map_err(|error| store_error(path, "measure collection window", error))?;
    // Age is a hard floor even when the store exceeds its budgets. Do not
    // count rows or read event bodies when collection cannot remove anything.
    if eligible
        || ordinary_terminal().any(|stored| {
            stored
                .job
                .finished_at_ms
                .unwrap_or(stored.job.updated_at_ms)
                <= deadline
        })
    {
        let (mut count, mut size) = terminal_totals(connection, path)?;
        for stored in ordinary_terminal() {
            count += 1;
            size += stored
                .payload_bytes()
                .map_err(|error| serialize_error(error, "terminal retention"))?;
        }
        if count > 1 && (count > limit || size > bytes) {
            return Ok(true);
        }
    }
    let retention_ms = crate::defaults::load_config()
        .retention
        .workflow_instance_days
        .saturating_mul(86_400_000);
    let deadline = super::persistence::timestamp_ms().saturating_sub(retention_ms);
    connection
        .prepare_cached(WORKFLOW_EXPIRY_QUERY)
        .and_then(|mut probe| probe.query_row([deadline as i64], |row| row.get(0)))
        .map_err(|error| store_error(path, "measure workflow expiry", error))
}

#[cfg(test)]
#[test]
fn retention_poll_skips_ineligible_terminal_history() {
    use rusqlite::StatementStatus;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("retention.sqlite");
    let connection = open_sql_store(&path).unwrap();
    let seed = |first, last| {
        connection
            .execute(
                "WITH RECURSIVE history(n) AS (
                    VALUES (?1) UNION ALL SELECT n + 1 FROM history WHERE n < ?2
                 )
                 INSERT INTO daemon_jobs (job_id, status, active, created_at_ms, updated_at_ms, body)
                 SELECT n, 'succeeded', 0, 0, 0, CASE n % 3
                     WHEN 0 THEN '{\"job\":{\"finished_at_ms\":0},\"controller_job\":{\"job_type\":\"workflow\",\"request\":{\"expired_at_ms\":1}}}'
                     WHEN 1 THEN json_object('job', json_object('updated_at_ms', ?3))
                     ELSE json_object('job', json_object('updated_at_ms', ?3), 'controller_job', json_object('job_type', 'workflow'))
                 END FROM history",
                params![first, last, super::persistence::timestamp_ms() as i64],
            )
            .unwrap();
    };
    let measure = || {
        let queries = [
            COLLECTION_WINDOW_QUERY,
            WORKFLOW_EXPIRY_QUERY,
            TERMINAL_RETENTION_BUDGET_QUERY,
        ];
        for query in queries {
            connection
                .prepare_cached(query)
                .unwrap()
                .reset_status(StatementStatus::VmStep);
        }
        let inner = Default::default();
        assert!(!retention_due(&connection, &path, 1, 1, 86_400_000, &inner).unwrap());
        queries.map(|query| {
            connection
                .prepare_cached(query)
                .unwrap()
                .get_status(StatementStatus::VmStep)
        })
    };
    seed(1, 100);
    let small = measure();
    seed(101, 10_000);
    let large = measure();
    assert_eq!(small, large);
    assert!(large[..2].iter().all(|steps| (1..50).contains(steps)));
    assert_eq!(large[2], 0, "no budget scan when no job is eligible");

    // Updating a record into the collection window must make the next poll
    // see it, without relying on a process-local cache or a restart.
    connection
        .execute(
            "UPDATE daemon_jobs SET body = '{\"job\":{\"finished_at_ms\":0}}' WHERE job_id = '1'",
            [],
        )
        .unwrap();
    assert!(retention_due(&connection, &path, 1, 1, 86_400_000, &Default::default()).unwrap());
}

/// Both lookups run on request paths, so they must not visit unrelated
/// terminal rows, including on a store created before their indexes existed.
#[cfg(test)]
#[test]
fn terminal_lookups_use_partial_indexes_on_an_upgraded_store() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("upgraded.sqlite");
    let old = open_ledger(&path).unwrap();
    old.execute_batch(
        r#"INSERT INTO daemon_jobs VALUES
           ('stale', 'failed', 0, 0, 0, '{"job":{"stale_reason":"lost"},"remote_runner":{}}'),
           ('stale-succeeded', 'succeeded', 0, 0, 0, '{"job":{"stale_reason":"lost"},"remote_runner":{}}'),
           ('stale-local', 'failed', 0, 0, 0, '{"job":{"stale_reason":"lost"}}'),
           ('failed-runner', 'failed', 0, 0, 0, '{"job":{},"remote_runner":{}}'),
           ('child', 'succeeded', 0, 0, 0, '{"controller_job":{"job_type":"workflow","request":{"parent":"p"}}}'),
           ('other-child', 'succeeded', 0, 0, 0, '{"controller_job":{"job_type":"workflow","request":{"parent":"q"}}}'),
           ('root', 'succeeded', 0, 0, 0, '{"controller_job":{"job_type":"workflow","request":{"parent":null}}}'),
           ('other-type', 'succeeded', 0, 0, 0, '{"controller_job":{"job_type":"step","request":{"parent":"p"}}}');"#,
    )
    .unwrap();
    drop(old);
    let connection = open_sql_store(&path).unwrap();

    for (query, params, index, expected) in [
        (
            STALE_RUNNER_QUERY,
            vec![],
            "daemon_jobs_stale_runner",
            "stale",
        ),
        (
            WORKFLOW_CHILDREN_QUERY,
            vec!["p"],
            "daemon_jobs_terminal_workflow_parent",
            "child",
        ),
    ] {
        let column = |sql: &str, column: usize| {
            connection
                .prepare(sql)
                .unwrap()
                .query_map(rusqlite::params_from_iter(&params), |row| row.get(column))
                .unwrap()
                .collect::<rusqlite::Result<Vec<String>>>()
                .unwrap()
        };
        let plan = column(&format!("EXPLAIN QUERY PLAN {query}"), 3);
        assert!(
            plan.len() == 1 && plan[0].contains(index),
            "must use {index}: {plan:?}"
        );
        let ids = column(&query.replacen("SELECT body", "SELECT job_id", 1), 0);
        assert_eq!(ids, [expected], "{index}");
    }
}

#[cfg(test)]
#[test]
fn terminal_retention_totals_backfill_and_follow_peer_transactions() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("retention.sqlite");
    let mut peer = open_ledger(&path).unwrap();
    peer.execute_batch(
        "INSERT INTO daemon_jobs VALUES ('terminal', 'succeeded', 0, 0, 0, '{}');
         INSERT INTO daemon_jobs VALUES ('live', 'running', 1, 0, 0, '{}');
         INSERT INTO daemon_jobs VALUES ('workflow', 'succeeded', 0, 0, 0,
             '{\"controller_job\":{\"job_type\":\"workflow\"}}');
         INSERT INTO daemon_job_events VALUES ('terminal', 1, '\"é\"');
         INSERT INTO daemon_job_events VALUES ('live', 2, '{}');
         INSERT INTO daemon_job_events VALUES ('workflow', 3, '{}');",
    )
    .unwrap();
    let connection = open_sql_store(&path).unwrap();
    let totals = || terminal_totals(&connection, &path).unwrap();
    assert_eq!(totals(), (1, 6));

    let finish_and_replace =
        "UPDATE daemon_jobs SET active = 0, status = 'succeeded' WHERE job_id = 'live';
         INSERT INTO daemon_job_events VALUES ('terminal', 1, '{}')
         ON CONFLICT(job_id, sequence) DO UPDATE SET body = excluded.body;";
    let transaction = peer.transaction().unwrap();
    transaction.execute_batch(finish_and_replace).unwrap();
    assert_eq!(totals(), (1, 6), "uncommitted changes are not visible");
    transaction.rollback().unwrap();
    assert_eq!(totals(), (1, 6));
    peer.execute_batch(finish_and_replace).unwrap();
    assert_eq!(totals(), (2, 8));
    peer.execute_batch(
        "DELETE FROM daemon_job_events WHERE job_id = 'terminal';
         DELETE FROM daemon_jobs WHERE job_id = 'terminal';
         DELETE FROM daemon_jobs WHERE job_id = 'live';
         DELETE FROM daemon_job_events WHERE job_id = 'live';",
    )
    .unwrap();
    assert_eq!(totals(), (0, 0));
}

fn load_sql_store_view(
    connection: &Connection,
    path: &Path,
    active_only: bool,
) -> Result<(DurableJobStore, SqlSyncState)> {
    let mut state = SqlSyncState::default();
    let mut durable = DurableJobStore::default();

    let (generation, compaction): (i64, Option<String>) = connection
        .query_row(
            "SELECT generation, compaction FROM daemon_store_state WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| store_error(path, "read daemon job store state", error))?;
    state.generation = Some(generation);
    durable.compaction = compaction
        .map(|raw| serde_json::from_str::<JobStoreCompactionEvidence>(&raw))
        .transpose()
        .map_err(|error| Error::config_invalid_json(path.display().to_string(), error))?;
    state.compaction = durable.compaction.clone();

    let mut events_by_job: HashMap<String, Vec<JobEvent>> = HashMap::new();
    {
        let mut statement = connection
            .prepare_cached(if active_only {
                "SELECT e.job_id, e.body FROM daemon_jobs j JOIN daemon_job_events e ON e.job_id = j.job_id WHERE j.active = 1 ORDER BY e.sequence"
            } else {
                "SELECT job_id, body FROM daemon_job_events ORDER BY sequence"
            })
            .map_err(|error| store_error(path, "read daemon job events", error))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| store_error(path, "read daemon job events", error))?;
        for row in rows {
            let (job_id, body) =
                row.map_err(|error| store_error(path, "read daemon job event", error))?;
            let event: JobEvent = serde_json::from_str(&body)
                .map_err(|error| Error::config_invalid_json(path.display().to_string(), error))?;
            events_by_job.entry(job_id).or_default().push(event);
        }
    }

    {
        let mut statement = connection
            .prepare_cached(if active_only {
                "SELECT job_id, body FROM daemon_jobs WHERE active = 1"
            } else {
                "SELECT job_id, body FROM daemon_jobs"
            })
            .map_err(|error| store_error(path, "read daemon jobs", error))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|error| store_error(path, "read daemon jobs", error))?;
        for row in rows {
            let (job_id, body) =
                row.map_err(|error| store_error(path, "read daemon job", error))?;
            let mut stored: StoredJob = serde_json::from_str(&body)
                .map_err(|error| Error::config_invalid_json(path.display().to_string(), error))?;
            stored.events = events_by_job.remove(&job_id).unwrap_or_default();
            let stored = Shared::from(stored);
            // This digests the re-serialized value, not the stored text, so it
            // matches what a later commit computes for the same value.
            state.include_job(&stored)?;
            durable.jobs.push(stored);
        }
    }

    {
        let mut statement = connection
            .prepare_cached("SELECT kind, key, body FROM daemon_job_submissions")
            .map_err(|error| store_error(path, "read daemon job submissions", error))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|error| store_error(path, "read daemon job submissions", error))?;
        for row in rows {
            let (kind, key, body) =
                row.map_err(|error| store_error(path, "read daemon job submission", error))?;
            let invalid = |error| Error::config_invalid_json(path.display().to_string(), error);
            match kind.as_str() {
                REMOTE_RUNNER_KIND => {
                    durable
                        .submission_keys
                        .insert(key, serde_json::from_str(&body).map_err(invalid)?);
                }
                CONTROLLER_KIND => {
                    durable
                        .controller_submissions
                        .insert(key, serde_json::from_str(&body).map_err(invalid)?);
                }
                other => {
                    return Err(Error::internal_unexpected(format!(
                        "unknown daemon job submission kind `{other}`"
                    )))
                }
            }
        }
    }
    state.submission_keys = durable.submission_keys.clone();
    state.controller_submissions = durable.controller_submissions.clone();
    Ok((durable, state))
}

/// Replay evidence for submission keys that expired in this mutation. Written
/// in the same transaction as the job rows that were removed.
fn expired_tombstones(durable: &DurableJobStore) -> Vec<ReplayTombstone> {
    let mut tombstones = Vec::new();
    for (key, submission) in &durable.expired_submission_keys {
        tombstones.push(ReplayTombstone {
            kind: ReplayTombstoneKind::RemoteRunner,
            key: key.clone(),
            fingerprint: submission.fingerprint.clone(),
            job_id: submission.job_id,
            terminal_job: None,
        });
    }
    for (key, submission) in &durable.expired_controller_submissions {
        tombstones.push(ReplayTombstone {
            kind: ReplayTombstoneKind::Controller,
            key: key.clone(),
            fingerprint: submission.fingerprint.clone(),
            job_id: submission.job_id,
            terminal_job: submission.terminal_job.clone(),
        });
    }
    tombstones
}

/// Write one job's row and events where they differ from `prior`, the state
/// the database holds. Returns the new state and whether anything changed.
fn write_job(
    transaction: &Transaction<'_>,
    path: &Path,
    stored: &Shared<StoredJob>,
    prior: Option<&SyncedJob>,
) -> Result<(SyncedJob, bool)> {
    let sql =
        |operation: &'static str| move |error: rusqlite::Error| store_error(path, operation, error);
    let mut changed = false;
    let id = stored.job.id;
    let body = job_row_body(stored)?;
    let body_digest = digest(&body);
    let id_text = id.to_string();
    if prior.map(|prior| prior.body_digest) != Some(body_digest) {
        if let Some(controller) = &stored.controller_job {
            if controller.job_type == crate::daemon::step_job::STEP_JOB_TYPE {
                if let Some(delivery) = crate::daemon::step_job::terminal_delivery(
                    &id.to_string(),
                    &controller.request,
                    controller.checkpoint.as_ref(),
                    stored.job.status.is_terminal().then_some(stored.job.status),
                    None,
                    controller.cancellation_requested,
                    stored.daemon_scope.as_ref(),
                )? {
                    super::store::terminal_delivery::retain_on(transaction, &delivery, false)?;
                }
            }
        }
        changed = true;
        transaction
                .prepare_cached(
                    "INSERT INTO daemon_jobs (job_id, status, active, created_at_ms, updated_at_ms, body)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(job_id) DO UPDATE SET
                         status = excluded.status,
                         active = excluded.active,
                         created_at_ms = excluded.created_at_ms,
                         updated_at_ms = excluded.updated_at_ms,
                         body = excluded.body",
                )
                .and_then(|mut statement| {
                    statement.execute(params![
                        id_text,
                        stored.job.status.as_str(),
                        !stored.job.status.is_terminal() as i64,
                        stored.job.created_at_ms as i64,
                        stored.job.updated_at_ms as i64,
                        body,
                    ])
                })
                .map_err(sql("write daemon job"))?;
    }

    // Events are append-only apart from retention, which removes the oldest,
    // so sequences identify them.
    let sequences = |stored: &StoredJob| -> HashSet<u64> {
        stored.events.iter().map(|event| event.sequence).collect()
    };
    let persisted = prior.map(|prior| sequences(&prior.job)).unwrap_or_default();
    let current = sequences(stored);
    if persisted != current {
        changed = true;
        for event in &stored.events {
            if persisted.contains(&event.sequence) {
                continue;
            }
            let event_body = serde_json::to_string(event)
                .map_err(|error| serialize_error(error, "daemon job event"))?;
            transaction
                .prepare_cached(
                    "INSERT INTO daemon_job_events (job_id, sequence, body)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT(job_id, sequence) DO UPDATE SET body = excluded.body",
                )
                .and_then(|mut statement| {
                    statement.execute(params![id_text, event.sequence as i64, event_body])
                })
                .map_err(sql("insert daemon job event"))?;
        }
        for sequence in persisted.difference(&current) {
            transaction
                .prepare_cached("DELETE FROM daemon_job_events WHERE job_id = ?1 AND sequence = ?2")
                .and_then(|mut statement| statement.execute(params![id_text, *sequence as i64]))
                .map_err(sql("delete daemon job event"))?;
        }
    }
    Ok((
        SyncedJob {
            job: stored.clone(),
            body_digest,
        },
        changed,
    ))
}

/// Write the submissions that differ from `prior`, the rows the database holds.
/// Returns whether anything changed.
fn write_submissions<T: serde::Serialize>(
    transaction: &Transaction<'_>,
    path: &Path,
    kind: &str,
    current: &HashMap<String, Shared<T>>,
    prior: &HashMap<String, Shared<T>>,
    job_id: impl Fn(&T) -> Uuid,
) -> Result<bool> {
    let body_of = |submission: &Shared<T>| row_body(submission, "job submission");
    let mut changed = false;
    for (key, submission) in current {
        let prior = prior.get(key);
        if prior.is_some_and(|prior| prior.same(submission)) {
            continue;
        }
        let body = body_of(submission)?;
        if prior.map(body_of).transpose()?.as_ref() == Some(&body) {
            continue;
        }
        changed = true;
        transaction
            .prepare_cached(
                "INSERT INTO daemon_job_submissions (kind, key, job_id, body)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(kind, key) DO UPDATE SET
                     job_id = excluded.job_id, body = excluded.body",
            )
            .and_then(|mut statement| {
                statement.execute(params![kind, key, job_id(submission).to_string(), body])
            })
            .map_err(|error| store_error(path, "write daemon job submission", error))?;
    }
    for key in prior.keys().filter(|key| !current.contains_key(*key)) {
        changed = true;
        transaction
            .execute(
                "DELETE FROM daemon_job_submissions WHERE kind = ?1 AND key = ?2",
                params![kind, key],
            )
            .map_err(|error| store_error(path, "delete daemon job submission", error))?;
    }
    Ok(changed)
}

/// Write the difference between `durable` and the database state described by
/// `baseline`, then bump the commit generation. Returns the new baselines of
/// the jobs it wrote or compared, and whether anything changed.
fn write_changes(
    transaction: &Transaction<'_>,
    path: &Path,
    durable: &DurableJobStore,
    baseline: &SqlSyncState,
) -> Result<(Vec<SyncedJob>, bool)> {
    let sql =
        |operation: &'static str| move |error: rusqlite::Error| store_error(path, operation, error);
    // A mutation that changes nothing commits nothing: no row is written and
    // the generation does not advance, so a reader's cached view stays valid.
    let mut changed = false;

    for tombstone in expired_tombstones(durable) {
        insert_tombstone(transaction, path, &tombstone)?;
        changed = true;
    }

    let mut visited = Vec::new();
    for stored in &durable.jobs {
        let prior = baseline.jobs.get(&stored.job.id);
        if prior.is_some_and(|prior| prior.job.same(stored)) {
            continue;
        }
        let (synced, job_changed) = write_job(transaction, path, stored, prior)?;
        changed |= job_changed;
        visited.push(synced);
    }

    let present: HashSet<Uuid> = durable.jobs.iter().map(|stored| stored.job.id).collect();
    for id in baseline.jobs.keys().filter(|id| !present.contains(id)) {
        changed = true;
        let id_text = id.to_string();
        // The job-delete trigger accounts for all its retained events once.
        transaction
            .execute("DELETE FROM daemon_jobs WHERE job_id = ?1", [&id_text])
            .map_err(sql("delete daemon job"))?;
        transaction
            .execute(
                "DELETE FROM daemon_job_events WHERE job_id = ?1",
                [&id_text],
            )
            .map_err(sql("delete daemon job events"))?;
    }

    changed |= write_submissions(
        transaction,
        path,
        REMOTE_RUNNER_KIND,
        &durable.submission_keys,
        &baseline.submission_keys,
        |submission| submission.job_id,
    )?;
    changed |= write_submissions(
        transaction,
        path,
        CONTROLLER_KIND,
        &durable.controller_submissions,
        &baseline.controller_submissions,
        |submission| submission.job_id,
    )?;

    changed |= durable.compaction != baseline.compaction;
    if changed {
        let compaction = durable
            .compaction
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| serialize_error(error, "daemon job store compaction evidence"))?;
        transaction
            .execute(
                "UPDATE daemon_store_state SET generation = generation + 1, compaction = ?1 WHERE id = 1",
                [compaction],
            )
            .map_err(sql("advance daemon job store generation"))?;
    }
    Ok((visited, changed))
}

/// Commit `durable` as one SQLite transaction and return whether it changed
/// anything. A view that still shares every record with `synced` opens no
/// transaction. `synced` describes the database state this process last
/// observed; if the database has moved on (or the state is unknown) the
/// baseline is re-read inside the transaction, so a stale cache can only cost
/// extra reads, never a lost row. On error neither the database nor `synced`
/// changes.
///
/// Expired submission keys are written as replay tombstones in the same
/// transaction and cleared from `durable` once it commits.
pub(super) fn commit_sql_store(
    connection: &mut Connection,
    path: &Path,
    durable: &mut DurableJobStore,
    synced: &std::sync::Mutex<SqlSyncState>,
    terminal_deliveries: &[crate::daemon::step_job::StepTerminalDelivery],
) -> Result<bool> {
    let mut synced = synced.lock().expect("store sync mutex poisoned");
    if terminal_deliveries.is_empty() && synced.matches(durable) {
        return Ok(false);
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| store_error(path, "begin daemon job store commit", error))?;
    let read_generation = || {
        read_store_generation(&transaction)
            .map_err(|error| store_error(path, "read daemon job store generation", error))
    };
    let reread = if synced.generation.is_some() && synced.generation == read_generation()? {
        None
    } else {
        Some(load_sql_store(&transaction, path)?.1)
    };
    for delivery in terminal_deliveries {
        super::store::terminal_delivery::retain_on(&transaction, delivery, false)?;
    }
    let (visited, changed) = write_changes(
        &transaction,
        path,
        durable,
        reread.as_ref().unwrap_or(&synced),
    )?;
    let generation = read_generation()?;
    transaction
        .commit()
        .map_err(|error| store_error(path, "commit daemon job store", error))?;
    durable.expired_submission_keys.clear();
    durable.expired_controller_submissions.clear();
    if let Some(reread) = reread {
        *synced = reread;
    }
    synced.generation = generation;
    synced.jobs.extend(
        visited
            .into_iter()
            .map(|synced| (synced.job.job.id, synced)),
    );
    // Terminal rows remain durable, but are no longer part of the live baseline.
    let live_ids: HashSet<_> = durable
        .jobs
        .iter()
        .filter(|stored| !stored.job.status.is_terminal())
        .map(|stored| stored.job.id)
        .collect();
    synced.jobs.retain(|id, _| live_ids.contains(id));
    synced.submission_keys = durable.submission_keys.clone();
    synced.controller_submissions = durable.controller_submissions.clone();
    synced.compaction = durable.compaction.clone();
    Ok(changed)
}

/// Commit one job as one SQLite transaction, leaving every other row alone.
/// `synced` advances with the commit while it still describes the database.
/// When another process has written since, the job's prior state is re-read
/// here and the sync state is invalidated, so the next transaction reloads.
/// On error neither the database nor `synced` changes. Returns whether
/// anything changed.
pub(super) fn commit_sql_job(
    connection: &mut Connection,
    path: &Path,
    stored: &Shared<StoredJob>,
    synced: &std::sync::Mutex<SqlSyncState>,
    terminal_delivery: Option<&crate::daemon::step_job::StepTerminalDelivery>,
) -> Result<bool> {
    let mut synced = synced.lock().expect("store sync mutex poisoned");
    let id = stored.job.id;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| store_error(path, "begin daemon job commit", error))?;
    let read_generation = || {
        read_store_generation(&transaction)
            .map_err(|error| store_error(path, "read daemon job store generation", error))
    };
    let current = synced.generation.is_some() && synced.generation == read_generation()?;
    let reread;
    let prior = match synced.jobs.get(&id).filter(|_| current) {
        Some(prior) => Some(prior),
        None => {
            reread = read_job_readonly(&transaction, path, id, true)?
                .map(|stored| SyncedJob::of(&stored.into()))
                .transpose()?;
            reread.as_ref()
        }
    };
    if let Some(delivery) = terminal_delivery {
        super::store::terminal_delivery::retain_on(&transaction, delivery, false)?;
    }
    let (next, changed) = write_job(&transaction, path, stored, prior)?;
    if changed {
        transaction
            .execute(
                "UPDATE daemon_store_state SET generation = generation + 1 WHERE id = 1",
                [],
            )
            .map_err(|error| store_error(path, "advance daemon job store generation", error))?;
    }
    let generation = read_generation()?;
    transaction
        .commit()
        .map_err(|error| store_error(path, "commit daemon job", error))?;
    synced.generation = generation.filter(|_| current);
    // Terminal rows remain durable, but are no longer part of the live baseline.
    if stored.job.status.is_terminal() {
        synced.jobs.remove(&id);
    } else {
        synced.jobs.insert(id, next);
    }
    Ok(changed)
}

/// Read the durable store without initializing or reconciling it. `None`
/// means no job has been stored yet.
pub(super) fn read_durable_store_readonly(path: &Path) -> Result<Option<DurableJobStore>> {
    let Some(connection) = open_sql_store_readonly(path)? else {
        return Ok(None);
    };
    Ok(Some(load_sql_store_view(&connection, path, false)?.0))
}

/// Non-terminal job bodies through the `active` index. The daemon lifetime
/// monitor reads this every second.
pub(crate) const ACTIVE_JOBS_QUERY: &str = "SELECT body FROM daemon_jobs WHERE active = 1";

/// Undelivered step terminals of one daemon scope, through the pending-only
/// partial index. The daemon lifetime monitor reads this every second.
pub(crate) const PENDING_STEP_DELIVERY_COUNT_QUERY: &str = "SELECT COUNT(*) FROM step_terminal_deliveries WHERE receipt IS NULL AND (CASE WHEN json_valid(payload) THEN json_extract(payload, '$.daemon_scope') END) IS ?1";

/// Non-terminal jobs, read without events and without initializing the store.
pub(super) fn read_active_jobs_readonly(path: &Path) -> Result<Option<Vec<StoredJob>>> {
    let Some(connection) = open_sql_store_readonly(path)? else {
        return Ok(None);
    };
    read_job_bodies(&connection, path, ACTIVE_JOBS_QUERY, []).map(Some)
}

/// Which terminal history a whole-store reader needs. Each filter runs in SQL
/// over job rows only, so periodic readers never parse events or unrelated
/// history.
#[derive(Clone, Copy)]
pub(super) enum TerminalJobs<'a> {
    All,
    /// Controller jobs of one type, with the `omit` JSON paths (SQLite
    /// syntax, e.g. `$.controller_job.checkpoint.steps`) removed from each
    /// body before it leaves SQLite.
    ControllerType {
        job_type: &'a str,
        omit: &'a [&'a str],
    },
    /// Workflow jobs admitted by the instance `parent`.
    WorkflowChildren {
        parent: &'a str,
    },
    WorkspaceOwnerLease,
    /// Failed remote-runner jobs that carry a stale reason.
    StaleRunner,
}

// SQLite uses a partial or expression index only for a query that repeats the
// indexed expressions literally, so these must match `job_retention.sql`.
const WORKFLOW_CHILDREN_QUERY: &str = "SELECT body FROM daemon_jobs
    WHERE active = 0 AND json_extract(body, '$.controller_job.job_type') = 'workflow'
      AND json_extract(body, '$.controller_job.request.parent') = ?1";

const STALE_RUNNER_QUERY: &str = "SELECT body FROM daemon_jobs
    WHERE active = 0 AND status = 'failed' AND json_extract(body, '$.job.stale_reason') IS NOT NULL
      AND json_extract(body, '$.remote_runner') IS NOT NULL";

/// Terminal job bodies (without events) that the live mirror no longer holds.
pub(super) fn read_terminal_jobs_readonly(
    connection: &Connection,
    path: &Path,
    filter: TerminalJobs<'_>,
) -> Result<Vec<StoredJob>> {
    const TERMINAL: &str = "SELECT body FROM daemon_jobs WHERE active = 0";
    match filter {
        TerminalJobs::All => read_job_bodies(&connection, path, TERMINAL, []),
        TerminalJobs::ControllerType { job_type, omit } => {
            let body = if omit.is_empty() {
                "body".to_string()
            } else {
                let paths = (2..omit.len() + 2)
                    .map(|index| format!("?{index}"))
                    .collect::<Vec<_>>();
                format!("json_remove(body, {})", paths.join(", "))
            };
            read_job_bodies(
                &connection,
                path,
                &format!("SELECT {body} FROM daemon_jobs WHERE active = 0 AND json_extract(body, '$.controller_job.job_type') = ?1"),
                rusqlite::params_from_iter(std::iter::once(&job_type).chain(omit)),
            )
        }
        TerminalJobs::WorkflowChildren { parent } => {
            read_job_bodies(&connection, path, WORKFLOW_CHILDREN_QUERY, [parent])
        }
        TerminalJobs::WorkspaceOwnerLease => read_job_bodies(
            &connection,
            path,
            "SELECT body FROM daemon_jobs WHERE active = 0 AND json_extract(body, '$.local_runner.workspace_owner_lease') IS NOT NULL",
            [],
        ),
        TerminalJobs::StaleRunner => read_job_bodies(&connection, path, STALE_RUNNER_QUERY, []),
    }
}

fn read_job_bodies<P: rusqlite::Params>(
    connection: &Connection,
    path: &Path,
    query: &str,
    params: P,
) -> Result<Vec<StoredJob>> {
    let mut statement = connection
        .prepare_cached(query)
        .map_err(|error| store_error(path, "read daemon job rows", error))?;
    let rows = statement
        .query_map(params, |row| row.get::<_, String>(0))
        .map_err(|error| store_error(path, "read daemon job rows", error))?;
    let mut jobs = Vec::new();
    for row in rows {
        let body = row.map_err(|error| store_error(path, "read daemon job row", error))?;
        jobs.push(
            serde_json::from_str(&body)
                .map_err(|error| Error::config_invalid_json(path.display().to_string(), error))?,
        );
    }
    Ok(jobs)
}

/// Daemon-local jobs, active and terminal, whose record contains any of
/// `needles`. A text prefilter: callers match the decoded fields.
pub(super) fn read_local_jobs_naming(
    connection: &Connection,
    path: &Path,
    needles: &[&str],
) -> Result<Vec<StoredJob>> {
    read_job_bodies(
        connection,
        path,
        "SELECT body FROM daemon_jobs
         WHERE EXISTS (SELECT 1 FROM json_each(?1) WHERE instr(daemon_jobs.body, value) > 0)
           AND json_extract(body, '$.local_runner') IS NOT NULL",
        [serde_json::to_string(needles).expect("needles serialize")],
    )
}

/// One read-only batch of job records, without their event histories.
pub(super) fn read_jobs_readonly(
    connection: &Connection,
    path: &Path,
    ids: &[Uuid],
) -> Result<Vec<StoredJob>> {
    read_job_bodies(
        connection,
        path,
        "SELECT body FROM daemon_jobs WHERE job_id IN (SELECT value FROM json_each(?1))",
        [serde_json::to_string(ids).expect("job ids serialize")],
    )
}

/// One job row, with its events only when `with_events` asks for them.
pub(super) fn read_job_readonly(
    connection: &Connection,
    path: &Path,
    job_id: Uuid,
    with_events: bool,
) -> Result<Option<StoredJob>> {
    let Some(mut stored) = read_job_row(&connection, path, job_id)? else {
        return Ok(None);
    };
    if with_events {
        let invalid = |error| Error::config_invalid_json(path.display().to_string(), error);
        let mut statement = connection
            .prepare_cached(
                "SELECT body FROM daemon_job_events WHERE job_id = ?1 ORDER BY sequence",
            )
            .map_err(|error| store_error(path, "read daemon job events", error))?;
        let rows = statement
            .query_map([job_id.to_string()], |row| row.get::<_, String>(0))
            .map_err(|error| store_error(path, "read daemon job events", error))?;
        for row in rows {
            let body = row.map_err(|error| store_error(path, "read daemon job event", error))?;
            stored
                .events
                .push(serde_json::from_str(&body).map_err(invalid)?);
        }
    }
    Ok(Some(stored))
}

fn read_job_row(connection: &Connection, path: &Path, job_id: Uuid) -> Result<Option<StoredJob>> {
    connection
        .query_row(
            "SELECT body FROM daemon_jobs WHERE job_id = ?1",
            [job_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| store_error(path, "read daemon job", error))?
        .map(|body| {
            serde_json::from_str::<StoredJob>(&body)
                .map_err(|error| Error::config_invalid_json(path.display().to_string(), error))
        })
        .transpose()
}

/// One job (without events) and the controller submissions that name it, for
/// exact terminal-custody lookups.
pub(super) fn read_job_and_controller_submissions(
    path: &Path,
    job_id: Uuid,
) -> Result<Option<(Option<StoredJob>, Vec<ControllerJobSubmission>)>> {
    let Some(connection) = open_sql_store_readonly(path)? else {
        return Ok(None);
    };
    let invalid = |error| Error::config_invalid_json(path.display().to_string(), error);
    let stored = read_job_row(&connection, path, job_id)?;
    let mut statement = connection
        .prepare(
            "SELECT body FROM daemon_job_submissions WHERE kind = 'controller' AND job_id = ?1",
        )
        .map_err(|error| store_error(path, "read controller submissions", error))?;
    let rows = statement
        .query_map([job_id.to_string()], |row| row.get::<_, String>(0))
        .map_err(|error| store_error(path, "read controller submissions", error))?;
    let mut submissions = Vec::new();
    for row in rows {
        let body = row.map_err(|error| store_error(path, "read controller submission", error))?;
        submissions.push(serde_json::from_str(&body).map_err(invalid)?);
    }
    Ok(Some((stored, submissions)))
}

/// Pending deliveries carry their job's daemon scope in the payload, because a
/// delivery can outlive its pruned job row.
pub(super) fn pending_step_delivery_count_readonly(
    path: &Path,
    daemon_scope: Option<&DaemonScope>,
) -> Result<usize> {
    let Some(connection) = open_sql_store_readonly(path)? else {
        return Ok(0);
    };
    connection
        .query_row(
            PENDING_STEP_DELIVERY_COUNT_QUERY,
            [daemon_scope.map(DaemonScope::as_str)],
            |row| row.get(0),
        )
        .map_err(|error| store_error(path, "count pending terminal deliveries", error))
}

/// The durable job ledger as one JSON document, for tests. Not a persistence format.
#[cfg(test)]
pub(super) fn ledger_snapshot(path: &Path) -> Result<Vec<u8>> {
    match read_durable_store_readonly(path)? {
        Some(mut durable) => {
            durable
                .jobs
                .sort_by_key(|stored| (stored.job.created_at_ms, stored.job.id));
            // Submission maps are HashMaps; route through a Value so object
            // keys serialize sorted and equal stores yield identical bytes.
            let mut value = serde_json::to_value(&durable)
                .map_err(|error| serialize_error(error, "daemon job ledger snapshot"))?;
            for (index, stored) in durable.jobs.iter().enumerate() {
                value["jobs"][index]["events"] = serde_json::to_value(&stored.events)
                    .map_err(|error| serialize_error(error, "daemon job ledger snapshot"))?;
            }
            serde_json::to_vec_pretty(&value)
                .map_err(|error| serialize_error(error, "daemon job ledger snapshot"))
        }
        None => Ok(b"{\"jobs\":[]}".to_vec()),
    }
}
