use std::fs;
use std::path::Path;

use homeboy_control_plane_contract::RunId;
use rusqlite::{params, params_from_iter, OptionalExtension, ToSql};
use uuid::Uuid;

use super::*;

/// Statuses terminal-run retention may delete. Unknown statuses are retained.
const TERMINAL_RUN_STATUS_PREDICATE: &str =
    "status IN ('pass', 'fail', 'error', 'skipped', 'stale')";

/// Runs deleted per retention transaction, keeping each write short.
const TERMINAL_RUN_DELETE_BATCH: usize = 200;

/// Rows returned when a caller does not ask for a specific page size.
pub const DEFAULT_RUN_PAGE_LIMIT: i64 = 100;

/// Largest page a single run query will materialize. A request above this is
/// reduced to it — but the reduction is reported through `RunPage::truncated`
/// and `RunPage::applied_limit` rather than being silent (#11177).
pub const MAX_RUN_PAGE_LIMIT: i64 = 1000;

/// Ceiling on an exhaustive walk, above which
/// [`ObservationStore::list_runs_all`] errors instead of returning a partial
/// answer. A wrong answer is worse than a loud one.
pub const MAX_EXHAUSTIVE_RUN_ROWS: i64 = 100_000;

// Use the existing status index so looking up caller scope or a pending
// admission never scans the terminal history. The original scope index is
// left in the frozen observation schema; its JSON keys are no longer written.
const ACTIVE_TASK_SCOPE_QUERY: &str = r#"
    SELECT id,
           json_extract(metadata_json, '$.agent_task_run.cook_workspace_binding.caller_workspace.repository'),
           json_extract(metadata_json, '$.agent_task_run.cook_workspace_binding.caller_workspace.working_directory')
    FROM runs INDEXED BY idx_runs_status_started_at_desc
    WHERE status = 'running' AND kind = 'agent-task'
      AND json_extract(metadata_json, '$.agent_task_run.state') IN ('queued', 'running')
      AND json_extract(metadata_json, '$.agent_task_run.controller_record.client.caller_context') = ?1
      AND (json_type(metadata_json, '$.agent_task_run.cook_workspace_binding.caller_workspace') = 'object'
           OR json_extract(metadata_json, '$.agent_task_run.cook_workspace_binding.caller_checkout_pending') = 1
           OR json_type(metadata_json, '$.agent_task_run.detached_handoff') = 'object'
           OR json_type(metadata_json, '$.agent_task_run.cook_membership.cook_id') = 'text')
    LIMIT 33
"#;

/// Retry successors of one run. The attempt-shaped run id prefix bounds a range
/// on the primary key. The original `retry_of` index is left in the frozen
/// observation schema; its JSON key is no longer written.
const RETRY_SUCCESSORS_QUERY: &str = r#"
    SELECT id, kind, component_id, started_at, finished_at, status, command, cwd,
           homeboy_version, git_sha, rig_id, metadata_json
    FROM runs INDEXED BY sqlite_autoindex_runs_1
    WHERE id >= ?3 AND id < ?4 AND kind = ?1
      AND json_extract(metadata_json, '$.agent_task_run.retry_lineage.retry_of') = ?2
    ORDER BY started_at DESC, id DESC
    LIMIT ?5
"#;

/// Whether any live agent-task record holds an unmaterialized Cook admission.
const PENDING_UNMATERIALIZED_COOK_ADMISSION_QUERY: &str = r#"
    SELECT EXISTS (
        SELECT 1 FROM runs INDEXED BY idx_runs_status_started_at_desc
        WHERE status = 'running' AND kind = 'agent-task'
          AND json_extract(metadata_json, '$.agent_task_run.state') IN ('queued', 'running')
          AND json_type(metadata_json, '$.agent_task_run.detached_handoff.unmaterialized') = 'object'
    )
"#;

/// The daemon job bound to a runner-exec source: the row's own binding, the
/// accepted Lab handoff, or the agent-task run's typed runner binding.
const RUNNER_SOURCE_JOB_ID: &str = "COALESCE(json_extract(metadata_json, '$.runner_job_id'), json_extract(metadata_json, '$.agent_task_run.lab_handoff.runner_job_id'), json_extract(metadata_json, '$.agent_task_run.runner_binding.job_id'))";

const COOK_CONTINUATION_STATE_SQL: &str =
    "json_extract(metadata_json, '$.agent_task_run.cook_continuation.work.state')";
const ACTIVE_PROMOTION_SQL: &str =
    "json_type(metadata_json, '$.agent_task_run.promotion_progress.active') = 'true'";
// An external payload at any ancestor may hide work. Keep such rows in the
// candidate set and let the lifecycle layer resolve them before acting.
const EXTERNAL_ORCHESTRATION_PAYLOAD_SQL: &str = r#"
    json_type(metadata_json, '$.metadata_payload') IS NOT NULL
    OR json_type(metadata_json, '$.agent_task_run.metadata_payload') IS NOT NULL
    OR json_type(metadata_json, '$.agent_task_run.cook_continuation.metadata_payload') IS NOT NULL
    OR json_type(metadata_json, '$.agent_task_run.cook_continuation.work.metadata_payload') IS NOT NULL
    OR json_type(metadata_json, '$.agent_task_run.promotion_progress.metadata_payload') IS NOT NULL
"#;
// The old index cannot satisfy INDEXED BY with the typed promotion predicate.
const ORCHESTRATION_WORK_INDEX: &str = "idx_agent_task_orchestration_work_v2";
const INDEXED_CONTINUATION_STATES: &[&str] = &["pending", "claimed"];

fn orchestration_work_predicate() -> String {
    let states = INDEXED_CONTINUATION_STATES.join("', '");
    format!(
        "kind = 'agent-task' AND ({COOK_CONTINUATION_STATE_SQL} IN ('{states}') \
        OR {ACTIVE_PROMOTION_SQL} OR {EXTERNAL_ORCHESTRATION_PAYLOAD_SQL})"
    )
}

/// `?1` selects continuation stages, `?2` includes active promotions, and
/// `?3` includes running rows. The sparse index is a superset of the two
/// daemon selectors; the parameterized verdict still filters its entries.
fn agent_task_orchestration_candidates_query(indexed: bool) -> String {
    let (index, predicate) = if indexed {
        (
            format!("INDEXED BY {ORCHESTRATION_WORK_INDEX}"),
            orchestration_work_predicate(),
        )
    } else {
        (String::new(), "kind = 'agent-task'".to_string())
    };
    format!(
        r#"
    SELECT id, kind, component_id, started_at, finished_at, status, command, cwd,
           homeboy_version, git_sha, rig_id, metadata_json
    FROM (
        SELECT * FROM runs
        WHERE ?3 AND status = 'running' AND kind = 'agent-task'
        UNION
        SELECT * FROM runs {index}
        WHERE {predicate}
          AND ({COOK_CONTINUATION_STATE_SQL} IN (SELECT value FROM json_each(?1))
               OR (?2 AND {ACTIVE_PROMOTION_SQL})
               OR {EXTERNAL_ORCHESTRATION_PAYLOAD_SQL})
    )
    ORDER BY started_at DESC, id DESC
    LIMIT ?4
"#
    )
}

/// Which rows [`ObservationStore::list_agent_task_orchestration_candidates`]
/// selects. Each field adds rows; none removes any.
#[derive(Debug, Clone, Default)]
pub struct AgentTaskOrchestrationCandidates<'a> {
    /// Queued and running rows.
    pub running: bool,
    /// Rows whose Cook continuation work is in one of these stages.
    pub continuation_states: &'a [&'a str],
    /// Rows with an active promotion.
    pub active_promotion: bool,
}

/// One agent-task run's state facts by its primary key.
const AGENT_TASK_RUN_STATE_QUERY: &str = "
    SELECT json_extract(metadata_json, '$.agent_task_run.schema'),
           json_extract(metadata_json, '$.agent_task_run.lifecycle.execution.state'),
           COALESCE(json_type(metadata_json, '$.agent_task_aggregate'), 'null') <> 'null'
    FROM runs
    WHERE id = ?1
";

/// The scalar state facts of one agent-task run row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTaskRunStateRow {
    pub schema: Option<String>,
    pub state: Option<String>,
    /// Whether the row holds an aggregate result, inline or externalized.
    pub has_aggregate: bool,
}

/// One run by its primary key.
const GET_RUN_QUERY: &str = r#"
    SELECT id, kind, component_id, started_at, finished_at, status, command, cwd,
           homeboy_version, git_sha, rig_id, metadata_json
    FROM runs
    WHERE id = ?1
"#;

/// One run by its resource alias (when present) or primary key.
const GET_RUN_BY_ALIAS_QUERY: &str = r#"
    SELECT id, kind, component_id, started_at, finished_at, status, command, cwd,
           homeboy_version, git_sha, rig_id, metadata_json
    FROM runs
    WHERE id = COALESCE((SELECT resource_id FROM control_plane_resource_aliases
                         WHERE resource_type = ?2 AND alias = ?1), ?1)
"#;

/// Running runs, newest first, through the status index.
const ACTIVE_RUNS_QUERY: &str = r#"
    SELECT id, kind, component_id, started_at, finished_at, status, command, cwd,
           homeboy_version, git_sha, rig_id, metadata_json
    FROM runs
    WHERE status = ?1
    ORDER BY started_at DESC, id DESC
    LIMIT ?2
"#;

/// Turn a probe read of `limit + 1` rows into a page plus its resume position.
///
/// The extra row is the whole mechanism: it is the difference between "the
/// page ended because the data ended" and "the page ended because the limit
/// did", which a bare `Vec` cannot express.
fn run_page_from_probe(mut runs: Vec<RunRecord>, limit: i64, offset: i64) -> RunPage {
    let truncated = runs.len() as i64 > limit;
    if truncated {
        runs.truncate(limit.max(0) as usize);
    }
    let next_cursor = if truncated {
        runs.last().map(RunCursor::from_run)
    } else {
        None
    };
    let next_offset = if truncated {
        Some(offset + limit)
    } else {
        None
    };
    RunPage {
        runs,
        truncated,
        applied_limit: limit,
        next_cursor,
        next_offset,
    }
}

/// A monotonic revision a domain adapter keeps inside `runs.metadata_json`.
///
/// An upsert that carries one with `increment` set writes the stored value
/// plus one in the same statement that replaces the row, so the bump cannot
/// race the write. When `expected` is set the update additionally commits only
/// while the stored value still equals it: a compare-and-swap. A missing stored
/// value reads as `0`: a row inserted by a writer that does not keep the
/// revision (or a snapshot never committed through a revisioned write).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunMetadataRevision<'a> {
    /// SQLite JSON path of the revision inside `metadata_json`.
    pub path: &'a str,
    /// Commit only while the stored revision equals this value.
    pub expected: Option<u64>,
    /// Replace the revision with the stored one plus one. Without it the
    /// incoming metadata's revision is written as-is.
    pub increment: bool,
}

/// Missions are derived from `runs.mission_id`. A mission's `created_at` is the
/// `started_at` of its first recorded run (lowest rowid), not the minimum, so a
/// late-imported older run never moves an existing mission's page key.
const MISSIONS_SQL: &str = r#"
    SELECT r.mission_id AS id,
           (SELECT first.started_at FROM runs first
             WHERE first.mission_id = r.mission_id
             ORDER BY first.rowid LIMIT 1) AS created_at,
           MAX(COALESCE(r.finished_at, r.started_at)) AS updated_at,
           COUNT(*) AS run_count
    FROM runs r
    WHERE r.mission_id IS NOT NULL
    GROUP BY r.mission_id
"#;

/// The terminal-row guard of an imported-run upsert: a live (`running`) write
/// must not reopen a row that already finished.
///
/// A row carrying a typed agent-task lifecycle record is the exception when
/// that record is itself still live. The lifecycle projects the row status
/// from the record state in the same statement, so a terminal row status over
/// a `queued`/`running` record was stamped by someone other than the owner —
/// typically an older binary's generic stale-run reconciler sharing the store
/// (#15978). The owner is demonstrably alive (it is writing), so its write
/// supersedes that verdict instead of being dropped.
const TERMINAL_ROW_GUARD: &str = "(runs.status = 'running' OR ?6 != 'running' \
    OR json_extract(runs.metadata_json, '$.agent_task_run.state') IN ('queued', 'running'))";

fn apply_imported_run_in_tx(
    transaction: &rusqlite::Transaction<'_>,
    run: &RunRecord,
    metadata_json: &str,
    preserve_terminal: bool,
    mission_id: Option<&str>,
    resource_projection: Option<&ControlPlaneResourceProjection>,
    revision: Option<RunMetadataRevision<'_>>,
) -> rusqlite::Result<bool> {
    let mut conditions = Vec::new();
    if preserve_terminal {
        conditions.push(TERMINAL_ROW_GUARD);
    }
    let metadata_update = match revision {
        Some(revision) if revision.increment => "json_set(excluded.metadata_json, ?13, COALESCE(json_extract(runs.metadata_json, ?13), 0) + 1)",
        _ => "excluded.metadata_json",
    };
    let expected = revision
        .and_then(|revision| revision.expected)
        .map(|expected| i64::try_from(expected).unwrap_or(i64::MAX));
    if expected.is_some() {
        conditions.push("COALESCE(json_extract(runs.metadata_json, ?13), 0) = ?14");
    }
    let guard = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    let path = revision
        .filter(|revision| revision.increment || revision.expected.is_some())
        .map(|revision| revision.path);
    let mut values: Vec<&dyn ToSql> = vec![
        &run.id,
        &run.kind,
        &run.component_id,
        &run.started_at,
        &run.finished_at,
        &run.status,
        &run.command,
        &run.cwd,
        &run.homeboy_version,
        &run.git_sha,
        &run.rig_id,
        &metadata_json,
    ];
    if let Some(path) = path.as_ref() {
        values.push(path);
    }
    if let Some(expected) = expected.as_ref() {
        values.push(expected);
    }
    transaction.execute(
        &format!(
            r#"
                INSERT INTO runs(
                    id,
                    kind,
                    component_id,
                    started_at,
                    finished_at,
                    status,
                    command,
                    cwd,
                    homeboy_version,
                    git_sha,
                    rig_id,
                    metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                ON CONFLICT(id) DO UPDATE SET
                    kind = excluded.kind,
                    component_id = excluded.component_id,
                    started_at = excluded.started_at,
                    finished_at = excluded.finished_at,
                    status = excluded.status,
                    command = excluded.command,
                    cwd = excluded.cwd,
                    homeboy_version = excluded.homeboy_version,
                    git_sha = excluded.git_sha,
                    rig_id = excluded.rig_id,
                    metadata_json = {metadata_update}
                {guard}
                "#
        ),
        params_from_iter(values),
    )?;
    let run_applied = transaction.changes() > 0;
    if !run_applied {
        return Ok(false);
    }
    if let Some(mission_id) = mission_id {
        // `runs_mission_is_immutable` aborts the transaction if the run
        // already belongs to a different mission.
        transaction.execute(
            "UPDATE runs SET mission_id = ?1 WHERE id = ?2",
            params![mission_id, run.id],
        )?;
    }
    if let Some(projection) = resource_projection {
        let eligibility = serde_json::to_string(&projection.eligibility)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let provenance = serde_json::to_string(&projection.provenance)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        transaction.execute(
            "INSERT INTO control_plane_resources(resource_type, resource_id, version, state, eligibility_json, provenance_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(resource_type, resource_id) DO UPDATE SET version = excluded.version, state = excluded.state, eligibility_json = excluded.eligibility_json, provenance_json = excluded.provenance_json",
            params![projection.resource_type, projection.resource_id, projection.version, projection.state, eligibility, provenance],
        )?;
        transaction.execute(
            "DELETE FROM control_plane_resource_aliases WHERE resource_type = ?1 AND resource_id = ?2",
            params![projection.resource_type, projection.resource_id],
        )?;
        for alias in &projection.aliases {
            transaction.execute(
                "INSERT INTO control_plane_resource_aliases(resource_type, alias, resource_id) VALUES (?1, ?2, ?3)",
                params![projection.resource_type, alias, projection.resource_id],
            )?;
        }
    }
    Ok(run_applied)
}

impl ObservationStore {
    /// Open and lazily initialize the local observed-state database.
    ///
    /// This is the ambient boundary: the database path comes from
    /// `paths::observation_db()` and artifact resolution falls back to
    /// `paths::artifact_root()`. Callers that already hold resolved roots must
    /// use [`ObservationStore::open_initialized_in_roots`] instead, or they
    /// index an injected artifact root against an ambient database (#7505).
    pub fn open_initialized() -> Result<Self> {
        Self::open_initialized_at(database_path()?)
    }

    /// Open and initialize the store against injected roots.
    ///
    /// BOTH roots come from `roots`: the database below `roots.data()` and the
    /// artifact tree it indexes below `roots.artifacts()`. Nothing in the
    /// returned store consults ambient process state for either.
    pub fn open_initialized_in_roots(roots: &PathRoots) -> Result<Self> {
        Self::open_in_roots_with_maintenance(roots, true)
    }

    /// Open and initialize the store at an explicit database path.
    ///
    /// This roots only the DATABASE. Artifact resolution still falls back to
    /// the ambient `paths::artifact_root()`, so a caller that also holds an
    /// injected artifact root must use
    /// [`ObservationStore::open_initialized_in_roots`] rather than this.
    pub fn open_initialized_at(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_initialized_at_with_maintenance(path.into(), true)
    }

    /// Open a store for lifecycle and retry state transitions.
    ///
    /// Schema initialization remains synchronous, but report-only artifact
    /// maintenance is deferred to a later normal open. This keeps durable retry
    /// identity available while another process owns SQLite's writer lock.
    pub fn open_initialized_for_lifecycle() -> Result<Self> {
        Self::open_initialized_for_lifecycle_at(database_path()?)
    }

    /// Lifecycle-mode open against injected roots. See
    /// [`ObservationStore::open_initialized_for_lifecycle`] for the maintenance
    /// contract and [`ObservationStore::open_initialized_in_roots`] for the
    /// rooting contract.
    pub fn open_initialized_for_lifecycle_in_roots(roots: &PathRoots) -> Result<Self> {
        Self::open_in_roots_with_maintenance(roots, false)
    }

    /// Lifecycle-mode open at an explicit database path. Roots only the
    /// database; see [`ObservationStore::open_initialized_at`].
    pub fn open_initialized_for_lifecycle_at(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_initialized_at_with_maintenance(path.into(), false)
    }

    fn open_in_roots_with_maintenance(roots: &PathRoots, maintain_artifacts: bool) -> Result<Self> {
        Self::open_initialized_with_maintenance(
            crate::paths::observation_db_in_root(roots.data()),
            Some(roots.clone()),
            maintain_artifacts,
        )
    }

    fn open_initialized_at_with_maintenance(
        path: PathBuf,
        maintain_artifacts: bool,
    ) -> Result<Self> {
        Self::open_initialized_with_maintenance(path, None, maintain_artifacts)
    }

    /// Single construction path for every initializing open.
    ///
    /// `roots` is installed on the store *before* startup maintenance runs, so
    /// artifact-touching maintenance can never resolve the ambient root on a
    /// store the caller asked to be rooted.
    fn open_initialized_with_maintenance(
        path: PathBuf,
        roots: Option<PathRoots>,
        maintain_artifacts: bool,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                Error::internal_io(
                    e.to_string(),
                    Some(format!("create observation store dir {}", parent.display())),
                )
            })?;
        }

        let was_missing = !path.exists();
        let connection = schema::open_initialized_connection(&path)?;
        let store = Self {
            connection,
            path,
            readonly: false,
            roots,
        };
        store.migrate_lifecycle_payloads()?;
        if maintain_artifacts {
            static RECONCILED_PATHS: std::sync::OnceLock<
                std::sync::Mutex<std::collections::HashSet<PathBuf>>,
            > = std::sync::OnceLock::new();
            let mut reconciled = RECONCILED_PATHS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let canonical = schema::canonical_database_path(&store.path)?;
            if was_missing {
                reconciled.remove(&canonical);
            }
            if !reconciled.contains(&canonical) {
                // Record only successful maintenance so the next normal open retries failures.
                store.reconcile_unfinished_artifact_publications_with_retry(|| {})?;
                reconciled.insert(canonical);
            }
        }
        Ok(store)
    }

    /// Open the scheduler's scan connection. It is read-only and performs no
    /// migrations, journal maintenance, or artifact-publication recovery.
    pub fn open_scheduler_reader() -> Result<Self> {
        Self::open_readonly()
    }

    /// Scheduler scan connection against injected roots. See
    /// [`ObservationStore::open_initialized_in_roots`] for the rooting contract.
    pub fn open_scheduler_reader_in_roots(roots: &PathRoots) -> Result<Self> {
        Self::open_readonly_in_roots(roots)
    }

    /// Open the scheduler's bounded claim connection. It performs no startup
    /// maintenance; callers use it only for short durable claim transitions.
    pub fn open_scheduler_writer() -> Result<Self> {
        Self::open_scheduler_writer_inner(database_path()?, None)
    }

    /// Scheduler claim connection against injected roots. See
    /// [`ObservationStore::open_initialized_in_roots`] for the rooting contract.
    pub fn open_scheduler_writer_in_roots(roots: &PathRoots) -> Result<Self> {
        Self::open_scheduler_writer_inner(
            crate::paths::observation_db_in_root(roots.data()),
            Some(roots.clone()),
        )
    }

    fn open_scheduler_writer_inner(path: PathBuf, roots: Option<PathRoots>) -> Result<Self> {
        let connection = schema::open_bounded_writer_connection(&path)?;
        Ok(Self {
            connection,
            path,
            readonly: false,
            roots,
        })
    }

    /// Open an existing observation database without any initialization work.
    /// Metadata readers use this so they never contend for the global writer
    /// lock merely to inspect a persisted run.
    pub fn open_readonly() -> Result<Self> {
        Self::open_readonly_at(database_path()?)
    }

    /// Open the store read-only against injected roots.
    ///
    /// BOTH roots come from `roots`; see
    /// [`ObservationStore::open_initialized_in_roots`].
    pub fn open_readonly_in_roots(roots: &PathRoots) -> Result<Self> {
        Self::open_readonly_inner(
            crate::paths::observation_db_in_root(roots.data()),
            Some(roots.clone()),
        )
    }

    /// Open an existing lifecycle store, applying pending payload repair before
    /// returning a read-only handle. Empty and already repaired stores do not
    /// take a writer lock or run startup artifact maintenance.
    pub fn open_lifecycle_reader_in_roots(roots: &PathRoots) -> Result<Self> {
        let store = Self::open_readonly_in_roots(roots)?;
        if super::cook_scheduler_migration::needs_repair(&store.connection).map_err(|error| {
            schema::read_store_error(&store.path, "check lifecycle payload version", error)
        })? && schema::is_current_schema(&store.connection)?
        {
            let connection = schema::open_bounded_writer_connection(&store.path)?;
            Self {
                connection,
                path: store.path.clone(),
                readonly: false,
                roots: store.roots.clone(),
            }
            .migrate_lifecycle_payloads()?;
        }
        Ok(store)
    }

    /// Open the store read-only at an explicit database path.
    ///
    /// This roots only the DATABASE. Artifact resolution still falls back to
    /// the ambient `paths::artifact_root()`; use
    /// [`ObservationStore::open_readonly_in_roots`] when the caller holds an
    /// artifact root too.
    pub fn open_readonly_at(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_readonly_inner(path.into(), None)
    }

    fn open_readonly_inner(path: PathBuf, roots: Option<PathRoots>) -> Result<Self> {
        if !path.exists() {
            // Preserve the normal "run not found" contract without creating a
            // database merely because a metadata reader was invoked first.
            let connection = rusqlite::Connection::open_in_memory()
                .map_err(sqlite_error("open empty read-only observation store"))?;
            connection
                .execute_batch(
                    "CREATE TABLE runs (id TEXT PRIMARY KEY, kind TEXT NOT NULL, component_id TEXT, started_at TEXT NOT NULL, finished_at TEXT, status TEXT NOT NULL, command TEXT, cwd TEXT, homeboy_version TEXT, git_sha TEXT, rig_id TEXT, metadata_json TEXT NOT NULL DEFAULT '{}');",
                )
                .map_err(sqlite_error("create empty read-only observation store"))?;
            return Ok(Self {
                connection,
                path,
                readonly: true,
                roots,
            });
        }
        let connection = schema::open_readonly_connection(&path)?;
        schema::reject_newer_schema(&connection, &path)?;
        Ok(Self {
            connection,
            path,
            readonly: true,
            roots,
        })
    }

    /// The filesystem roots this store was opened against, or `None` when it
    /// was opened at the ambient boundary.
    ///
    /// This is what lets a caller holding its own `PathRoots` ask the store
    /// which roots it is actually indexing against, rather than independently
    /// re-resolving the ambient ones and silently comparing two different
    /// worlds (#7505).
    pub fn roots(&self) -> Option<&PathRoots> {
        self.roots.as_ref()
    }

    /// Whether this handle was opened without write authority.
    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    /// Whether this store was opened against injected roots.
    pub fn is_rooted(&self) -> bool {
        self.roots.is_some()
    }

    /// The exact SQLite database file backing this store.
    ///
    /// Always the truth for this handle and never an ambient re-resolution, so
    /// it is safe to compare against a caller-held path.
    pub fn database_path(&self) -> &Path {
        &self.path
    }

    /// The data root this store's database lives under.
    ///
    /// Injected roots answer directly; otherwise the database file's own parent
    /// directory answers. Both are properties of this handle, so this never
    /// consults ambient process state.
    pub fn data_root(&self) -> Option<&Path> {
        self.roots
            .as_ref()
            .map(|roots| roots.data())
            .or_else(|| self.path.parent())
    }

    /// The artifact root this store indexes against.
    ///
    /// Injected roots answer directly. An ambient store falls back to
    /// `paths::artifact_root()` — correct for a store that was itself opened
    /// ambiently, and the reason a caller holding injected roots must open the
    /// store with [`ObservationStore::open_initialized_in_roots`] rather than
    /// comparing against this.
    pub fn artifact_root(&self) -> Result<PathBuf> {
        self.roots
            .as_ref()
            .map(|roots| Ok(roots.artifacts().to_path_buf()))
            .unwrap_or_else(crate::paths::artifact_root)
    }

    /// Make every later commit through this handle survive a power loss. Call
    /// it before recording that an external effect is about to start, when
    /// losing that record would let the effect run twice.
    pub fn sync_every_commit(&self) -> Result<()> {
        schema::sync_every_commit(&self.connection)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn syncs_every_commit(&self) -> bool {
        self.connection
            .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
            .is_ok_and(|level| level == 2)
    }

    pub fn status(&self) -> Result<ObservationDbStatus> {
        schema::status_for_open_connection(&self.connection, self.path.clone(), true)
    }

    pub fn start_run(&self, run: NewRunRecord) -> Result<RunRecord> {
        let context = run
            .run_context
            .clone()
            .with_missing_from(RunContext::subprocess_compatibility_from_env());
        self.start_run_with_context_id_and_mission(run, context, None, None)
    }

    /// Start a run under a caller-reserved identifier for a lifecycle that must
    /// correlate durable records across subsystems.
    pub fn start_run_with_id(&self, run: NewRunRecord, id: String) -> Result<RunRecord> {
        let context = run
            .run_context
            .clone()
            .with_missing_from(RunContext::subprocess_compatibility_from_env());
        self.start_run_with_context_id_and_mission(run, context, Some(id), None)
    }

    /// Start a run under a caller-owned, stable identifier, replacing an earlier
    /// attempt recorded under the same id.
    ///
    /// Workloads such as fuzz let the operator choose the run id (`--run-id`) so
    /// campaigns can address a run deterministically and re-run it. A re-run is
    /// a fresh attempt: the row returns to `running` with the new command
    /// context, and findings recorded by the earlier attempt are cleared so the
    /// findings store describes only the attempt that owns the row. The id is
    /// never taken over from a run of another kind.
    pub fn restart_run_with_id(&self, run: NewRunRecord, id: String) -> Result<RunRecord> {
        let context = run
            .run_context
            .clone()
            .with_missing_from(RunContext::subprocess_compatibility_from_env());
        self.insert_run_record(run, context, Some(id), None, true)
    }

    /// Atomically start a run and bind it to its canonical mission.
    pub fn start_run_in_mission(&self, run: NewRunRecord, mission_id: &str) -> Result<RunRecord> {
        let context = run
            .run_context
            .clone()
            .with_missing_from(RunContext::subprocess_compatibility_from_env());
        self.start_run_with_context_id_and_mission(run, context, None, Some(mission_id))
    }

    /// Start a caller-identified run and mission binding in one transaction.
    pub fn start_run_with_id_in_mission(
        &self,
        run: NewRunRecord,
        id: String,
        mission_id: &str,
    ) -> Result<RunRecord> {
        let context = run
            .run_context
            .clone()
            .with_missing_from(RunContext::subprocess_compatibility_from_env());
        self.start_run_with_context_id_and_mission(run, context, Some(id), Some(mission_id))
    }

    /// Atomically claim a singleton running run. A live lease leaves the
    /// existing owner untouched; an expired lease is taken over in the same
    /// SQLite statement, so a crash between observation and replacement cannot
    /// create two workers.
    pub fn claim_expiring_singleton_run(
        &self,
        mut run: NewRunRecord,
        id: String,
        owner_token: &str,
        lease_expires_at_ms: i64,
    ) -> Result<Option<RunRecord>> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("kind", &run.kind)?;
        validate_required("id", &id)?;
        validate_required("owner_token", owner_token)?;
        run.metadata_json["owner_token"] = serde_json::Value::String(owner_token.to_string());
        run.metadata_json["lease_expires_at_ms"] = serde_json::json!(lease_expires_at_ms);
        let context = run
            .run_context
            .clone()
            .with_missing_from(RunContext::subprocess_compatibility_from_env());
        let metadata_json =
            self.serialize_with_payloads(&with_run_context_metadata(run.metadata_json, &context))?;
        let started_at = chrono::Utc::now().to_rfc3339();
        let now = chrono::Utc::now().timestamp_millis();
        let rows = execute_with_retry(&self.connection, "claim expiring singleton run", || {
            self.connection.execute(
                r#"
                INSERT INTO runs(id, kind, component_id, started_at, status, command, cwd, homeboy_version, git_sha, rig_id, metadata_json)
                VALUES (?1, ?2, ?3, ?4, 'running', ?5, ?6, ?7, ?8, ?9, ?10)
                ON CONFLICT DO UPDATE SET
                    started_at = excluded.started_at,
                    finished_at = NULL,
                    status = 'running',
                    metadata_json = excluded.metadata_json
                WHERE runs.kind = excluded.kind AND (
                    runs.status != 'running'
                    OR COALESCE(CAST(json_extract(runs.metadata_json, '$.lease_expires_at_ms') AS INTEGER), 0) < ?11
                )
                "#,
                params![id, run.kind, run.component_id, started_at, run.command, run.cwd,
                    run.homeboy_version, run.git_sha, run.rig_id, metadata_json, now],
            )
        })?;
        if rows == 0 {
            return Ok(None);
        }
        let claimed = self.get_run(&id)?;
        Ok(claimed
            .filter(|record| record.metadata_json["owner_token"].as_str() == Some(owner_token)))
    }

    /// Renew a singleton lease only for its exact live owner token.
    pub fn renew_running_run_lease(
        &self,
        run_id: &str,
        owner_token: &str,
        lease_expires_at_ms: i64,
    ) -> Result<bool> {
        let rows = execute_with_retry(&self.connection, "renew running run lease", || {
            self.connection.execute(
                "UPDATE runs SET metadata_json = json_set(metadata_json, '$.lease_expires_at_ms', ?1) WHERE id = ?2 AND status = 'running' AND json_extract(metadata_json, '$.owner_token') = ?3",
                params![lease_expires_at_ms, run_id, owner_token],
            )
        })?;
        Ok(rows == 1)
    }

    /// Terminalize a leased singleton only when its ownership token still
    /// matches. A worker revived after a stale-owner takeover cannot overwrite
    /// the replacement owner's outcome.
    pub fn finish_running_run_with_owner_token(
        &self,
        run_id: &str,
        owner_token: &str,
        status: RunStatus,
        metadata_json: serde_json::Value,
    ) -> Result<bool> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        let metadata_json = self.serialize_with_payloads(&metadata_json)?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let rows = execute_with_retry(&self.connection, "finish leased running run", || {
            self.connection.execute(
                "UPDATE runs SET finished_at = ?1, status = ?2, metadata_json = ?3 WHERE id = ?4 AND status = 'running' AND json_extract(metadata_json, '$.owner_token') = ?5",
                params![
                    finished_at,
                    status.as_str(),
                    metadata_json,
                    run_id,
                    owner_token,
                ],
            )
        })?;
        Ok(rows == 1)
    }

    /// Atomically terminalize a generic runner-exec attempt only while it has
    /// not crossed the durable runner-job handoff boundary. `json_set` preserves
    /// metadata written by a concurrent accepted-handoff binder.
    pub fn finish_running_runner_exec_pre_handoff_failure(
        &self,
        run_id: &str,
        failure: serde_json::Value,
        terminal_projection: serde_json::Value,
        execution_record: serde_json::Value,
    ) -> Result<bool> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        let failure = self.serialize_with_payloads(&failure)?;
        let terminal_projection = self.serialize_with_payloads(&terminal_projection)?;
        let execution_record = self.serialize_with_payloads(&execution_record)?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let rows = execute_with_retry(&self.connection, "finish pre-handoff runner exec", || {
            self.connection.execute(
                &format!("UPDATE runs SET finished_at = ?1, status = 'fail', metadata_json = json_set(metadata_json, '$.runner_pre_handoff_failure', json(?2), '$.runner_terminal_projection', json(?3), '$.runner_execution_record', json(?4)) WHERE id = ?5 AND status = 'running' AND json_extract(metadata_json, '$.kind') = 'runner_exec' AND {RUNNER_SOURCE_JOB_ID} IS NULL"),
                params![finished_at, failure, terminal_projection, execution_record, run_id],
            )
        })?;
        Ok(rows == 1)
    }

    /// Claim a running runner-exec source for one child identity. The child
    /// token fences later source terminalization after a retry or takeover.
    pub fn claim_running_runner_exec_recovery_source(
        &self,
        run_id: &str,
        child_id: &str,
        child_token: &str,
        runner_job_id: &str,
    ) -> Result<bool> {
        let claim = serde_json::to_string(&serde_json::json!({
            "owner_id": child_id,
            "source_token": child_token,
            "runner_job_id": runner_job_id,
            "expires_at_ms": chrono::Utc::now().timestamp_millis() + 30_000,
        }))
        .map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize runner recovery source claim".to_string()),
            )
        })?;
        let rows = execute_with_retry(&self.connection, "claim runner recovery source", || {
            self.connection.execute(
                &format!("UPDATE runs SET metadata_json = json_set(metadata_json, '$.runner_exec_source_lease', json(?1)) WHERE id = ?2 AND status = 'running' AND {RUNNER_SOURCE_JOB_ID} = ?3 AND (json_extract(metadata_json, '$.runner_exec_source_lease.expires_at_ms') IS NULL OR CAST(json_extract(metadata_json, '$.runner_exec_source_lease.expires_at_ms') AS INTEGER) < ?4)"),
                params![claim, run_id, runner_job_id, chrono::Utc::now().timestamp_millis()],
            )
        })?;
        Ok(rows == 1)
    }

    /// Atomically bind an accepted daemon job to a generic runner-exec run and
    /// claim its foreground source lease. Keeping both mutations in one update
    /// prevents a concurrent stale metadata projection from erasing the binding
    /// between handoff and lease acquisition.
    pub fn bind_and_claim_running_runner_exec_source(
        &self,
        run_id: &str,
        owner_id: &str,
        source_token: &str,
        runner_job_id: &str,
    ) -> Result<bool> {
        let claim = serde_json::to_string(&serde_json::json!({
            "owner_id": owner_id,
            "source_token": source_token,
            "runner_job_id": runner_job_id,
            "expires_at_ms": chrono::Utc::now().timestamp_millis() + 30_000,
        }))
        .map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize runner exec source claim".to_string()),
            )
        })?;
        let rows = execute_with_retry(
            &self.connection,
            "bind and claim runner exec source",
            || {
                self.connection.execute(
                &format!("UPDATE runs SET metadata_json = json_set(metadata_json, '$.runner_job_id', ?1, '$.runner_exec_source_lease', json(?2)) WHERE id = ?3 AND status = 'running' AND json_extract(metadata_json, '$.kind') = 'runner_exec' AND ({RUNNER_SOURCE_JOB_ID} IS NULL OR {RUNNER_SOURCE_JOB_ID} = ?1) AND (json_extract(metadata_json, '$.runner_exec_source_lease.expires_at_ms') IS NULL OR CAST(json_extract(metadata_json, '$.runner_exec_source_lease.expires_at_ms') AS INTEGER) < ?4)"),
                params![
                    runner_job_id,
                    claim,
                    run_id,
                    chrono::Utc::now().timestamp_millis()
                ],
            )
            },
        )?;
        Ok(rows == 1)
    }

    /// Terminalize evidence loss only for the child that still owns this exact
    /// running source/job identity. A stale child cannot overwrite a retry or a
    /// concurrently settled source record.
    pub fn fail_running_runner_exec_recovery_source(
        &self,
        run_id: &str,
        child_token: &str,
        runner_job_id: &str,
        metadata_json: serde_json::Value,
    ) -> Result<bool> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        let metadata_json = self.serialize_with_payloads(&metadata_json)?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let rows = execute_with_retry(
            &self.connection,
            "fail claimed runner recovery source",
            || {
                self.connection.execute(
                &format!("UPDATE runs SET finished_at = ?1, status = 'fail', metadata_json = ?2 WHERE id = ?3 AND status = 'running' AND {RUNNER_SOURCE_JOB_ID} = ?4 AND json_extract(metadata_json, '$.runner_exec_source_lease.source_token') = ?5"),
                params![finished_at, metadata_json, run_id, runner_job_id, child_token],
            )
            },
        )?;
        Ok(rows == 1)
    }

    pub fn renew_running_runner_exec_source_lease(
        &self,
        run_id: &str,
        token: &str,
    ) -> Result<bool> {
        let rows = execute_with_retry(&self.connection, "renew runner exec source lease", || {
            self.connection.execute(
            "UPDATE runs SET metadata_json = json_set(metadata_json, '$.runner_exec_source_lease.expires_at_ms', ?1) WHERE id = ?2 AND status = 'running' AND json_extract(metadata_json, '$.runner_exec_source_lease.source_token') = ?3",
            params![chrono::Utc::now().timestamp_millis() + 30_000, run_id, token],
        )
        })?;
        Ok(rows == 1)
    }

    pub fn release_running_runner_exec_source_lease(
        &self,
        run_id: &str,
        token: &str,
    ) -> Result<bool> {
        let rows = execute_with_retry(
            &self.connection,
            "release runner exec source lease",
            || {
                self.connection.execute(
            "UPDATE runs SET metadata_json = json_remove(metadata_json, '$.runner_exec_source_lease') WHERE id = ?1 AND status = 'running' AND json_extract(metadata_json, '$.runner_exec_source_lease.source_token') = ?2",
            params![run_id, token],
        )
            },
        )?;
        Ok(rows == 1)
    }

    /// Persist a retryable recovery blocker only while this child still owns the
    /// source lease. The replacement metadata deliberately releases the lease
    /// so a later, bounded retry can make progress.
    pub fn defer_running_runner_exec_recovery_source(
        &self,
        run_id: &str,
        child_token: &str,
        metadata_json: serde_json::Value,
    ) -> Result<bool> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        let metadata_json = self.serialize_with_payloads(&metadata_json)?;
        let rows = execute_with_retry(
            &self.connection,
            "defer claimed runner recovery source",
            || {
                self.connection.execute(
                "UPDATE runs SET metadata_json = ?1 WHERE id = ?2 AND status = 'running' AND json_extract(metadata_json, '$.runner_exec_source_lease.source_token') = ?3",
                params![metadata_json, run_id, child_token],
            )
            },
        )?;
        Ok(rows == 1)
    }

    pub fn start_run_with_context(
        &self,
        run: NewRunRecord,
        context: RunContext,
    ) -> Result<RunRecord> {
        self.start_run_with_context_id_and_mission(run, context, None, None)
    }

    fn start_run_with_context_id_and_mission(
        &self,
        run: NewRunRecord,
        context: RunContext,
        requested_id: Option<String>,
        mission_id: Option<&str>,
    ) -> Result<RunRecord> {
        self.insert_run_record(run, context, requested_id, mission_id, false)
    }

    /// Insert a `running` run row. With `restart`, an existing row under the
    /// same id and kind is reset to a fresh attempt instead of conflicting, and
    /// the findings recorded by the earlier attempt are cleared.
    fn insert_run_record(
        &self,
        mut run: NewRunRecord,
        context: RunContext,
        requested_id: Option<String>,
        mission_id: Option<&str>,
        restart: bool,
    ) -> Result<RunRecord> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        if let Some(route) = crate::notification_route::current() {
            route.insert_into_metadata(&mut run.metadata_json);
        }
        // Every observed run records the placement decision it ran under, so a
        // local run on a host whose policy denies local placement is auditable.
        if let Some(metadata) = run.metadata_json.as_object_mut() {
            if !metadata.contains_key("placement") {
                if let Some(placement) = crate::placement_policy::observed_placement() {
                    metadata.insert("placement".to_string(), placement);
                }
            }
        }
        validate_required("kind", &run.kind)?;
        let id = requested_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        validate_required("id", &id)?;
        if let Some(mission_id) = mission_id {
            validate_required("mission_id", mission_id)?;
        }
        let started_at = chrono::Utc::now().to_rfc3339();
        let metadata_json =
            self.serialize_with_payloads(&with_run_context_metadata(run.metadata_json, &context))?;

        let on_conflict = if restart {
            r#"
                ON CONFLICT(id) DO UPDATE SET
                    component_id = excluded.component_id,
                    started_at = excluded.started_at,
                    finished_at = NULL,
                    status = excluded.status,
                    command = excluded.command,
                    cwd = excluded.cwd,
                    homeboy_version = excluded.homeboy_version,
                    git_sha = excluded.git_sha,
                    rig_id = excluded.rig_id,
                    metadata_json = excluded.metadata_json
                WHERE runs.kind = excluded.kind
            "#
        } else {
            ""
        };
        let applied = execute_with_retry(&self.connection, "insert run record", || {
            let transaction = TimedWrite::observe(
                self.connection.unchecked_transaction()?,
                &self.connection,
                "insert run record",
            );
            let rows = transaction.execute(
                &format!(
                    r#"
                INSERT INTO runs(
                    id,
                    kind,
                    component_id,
                    started_at,
                    status,
                    command,
                    cwd,
                    homeboy_version,
                    git_sha,
                    rig_id,
                    metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                {on_conflict}
                "#
                ),
                params![
                    id,
                    run.kind,
                    run.component_id,
                    started_at,
                    RunStatus::Running.as_str(),
                    run.command,
                    run.cwd,
                    run.homeboy_version,
                    run.git_sha,
                    run.rig_id,
                    metadata_json,
                ],
            )?;
            if let Some(mission_id) = mission_id {
                transaction.execute(
                    "UPDATE runs SET mission_id = ?1 WHERE id = ?2",
                    params![mission_id, id],
                )?;
            }
            if restart && rows > 0 {
                transaction.execute("DELETE FROM findings WHERE run_id = ?1", params![id])?;
            }
            transaction.commit()?;
            Ok(rows > 0)
        })?;
        if !applied {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!(
                    "run id already belongs to a run that is not a {} run",
                    run.kind
                ),
                Some(id),
                None,
            ));
        }

        self.get_run(&id)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "Inserted run record {id} but could not read it back"
            ))
        })
    }

    pub fn finish_run(
        &self,
        run_id: &str,
        status: RunStatus,
        metadata_json: Option<serde_json::Value>,
    ) -> Result<RunRecord> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let rows = match metadata_json {
            Some(mut metadata_json) => {
                // Terminal reconciliation often supplies fresh evidence metadata.
                // Keep the route that was durably bound before execution unless a
                // caller explicitly supplies a replacement route.
                if crate::notification_route::NotificationRoute::from_metadata(&metadata_json)
                    .is_none()
                {
                    if let Some(existing) = self.get_run(run_id)? {
                        if let Some(route) =
                            crate::notification_route::NotificationRoute::from_metadata(
                                &existing.metadata_json,
                            )
                        {
                            route.insert_into_metadata(&mut metadata_json);
                        }
                    }
                }
                let serialized = self.serialize_with_payloads(&metadata_json)?;
                execute_with_retry(&self.connection, "finish run record with metadata", || {
                    self.connection.execute(
                        r#"
                        UPDATE runs
                        SET finished_at = ?1, status = ?2, metadata_json = ?3
                        WHERE id = ?4
                        "#,
                        params![finished_at, status.as_str(), serialized, run_id],
                    )
                })?
            }
            None => execute_with_retry(&self.connection, "finish run record", || {
                self.connection.execute(
                    r#"
                    UPDATE runs
                    SET finished_at = ?1, status = ?2
                    WHERE id = ?3
                    "#,
                    params![finished_at, status.as_str(), run_id],
                )
            })?,
        };

        if rows == 0 {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!("run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            ));
        }

        self.get_run(run_id)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "Finished run record {run_id} but could not read it back"
            ))
        })
    }

    /// Reopen one domain-owned terminal run for an explicit resume action.
    /// The expected kind prevents a domain delegate from adopting another
    /// subsystem's canonical identity.
    pub fn resume_run(
        &self,
        run_id: &str,
        expected_kind: &str,
        metadata_json: serde_json::Value,
    ) -> Result<RunRecord> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        validate_required("expected_kind", expected_kind)?;
        let metadata_json = self.serialize_with_payloads(&metadata_json)?;
        let rows = execute_with_retry(&self.connection, "resume run record", || {
            self.connection.execute(
                "UPDATE runs SET finished_at = NULL, status = 'running', metadata_json = ?1 \
                 WHERE id = ?2 AND kind = ?3 AND status != 'running'",
                params![metadata_json, run_id, expected_kind],
            )
        })?;
        if rows != 1 {
            return Err(Error::validation_invalid_argument(
                "run_id",
                "run does not exist with the expected kind or is already running",
                Some(run_id.to_string()),
                None,
            ));
        }
        self.get_run(run_id)?.ok_or_else(|| {
            Error::internal_unexpected(format!("Resumed run record {run_id} but could not read it"))
        })
    }

    /// Finish a run only while it is still active. This prevents concurrent
    /// lifecycle owners from replacing an already-recorded terminal outcome.
    pub fn finish_running_run(
        &self,
        run_id: &str,
        status: RunStatus,
        metadata_json: Option<serde_json::Value>,
    ) -> Result<Option<RunRecord>> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        let finished_at = chrono::Utc::now().to_rfc3339();
        let rows = match metadata_json {
            Some(mut metadata_json) => {
                if crate::notification_route::NotificationRoute::from_metadata(&metadata_json)
                    .is_none()
                {
                    if let Some(existing) = self.get_run(run_id)? {
                        if let Some(route) =
                            crate::notification_route::NotificationRoute::from_metadata(
                                &existing.metadata_json,
                            )
                        {
                            route.insert_into_metadata(&mut metadata_json);
                        }
                    }
                }
                let serialized = self.serialize_with_payloads(&metadata_json)?;
                execute_with_retry(
                    &self.connection,
                    "finish running run record with metadata",
                    || {
                        self.connection.execute(
                            r#"
                        UPDATE runs
                        SET finished_at = ?1, status = ?2, metadata_json = ?3
                        WHERE id = ?4 AND status = ?5
                        "#,
                            params![
                                finished_at,
                                status.as_str(),
                                serialized,
                                run_id,
                                RunStatus::Running.as_str(),
                            ],
                        )
                    },
                )?
            }
            None => execute_with_retry(&self.connection, "finish running run record", || {
                self.connection.execute(
                    r#"
                    UPDATE runs
                    SET finished_at = ?1, status = ?2
                    WHERE id = ?3 AND status = ?4
                    "#,
                    params![
                        finished_at,
                        status.as_str(),
                        run_id,
                        RunStatus::Running.as_str(),
                    ],
                )
            })?,
        };

        if rows == 0 {
            return Ok(None);
        }

        self.get_run(run_id)
    }

    /// Finish an active run only if its metadata still matches the caller's
    /// snapshot. This closes the read/merge/write window for lifecycle owners
    /// that must preserve concurrent progress updates before terminalization.
    pub fn finish_running_run_if_metadata(
        &self,
        run_id: &str,
        status: RunStatus,
        mut metadata_json: serde_json::Value,
        expected_metadata_json: &serde_json::Value,
    ) -> Result<Option<RunRecord>> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        if crate::notification_route::NotificationRoute::from_metadata(&metadata_json).is_none() {
            if let Some(route) =
                crate::notification_route::NotificationRoute::from_metadata(expected_metadata_json)
            {
                route.insert_into_metadata(&mut metadata_json);
            }
        }
        let finished_at = chrono::Utc::now().to_rfc3339();
        let serialized = self.serialize_with_payloads(&metadata_json)?;
        let expected = self.serialize_with_payloads(expected_metadata_json)?;
        let rows = execute_with_retry(
            &self.connection,
            "finish running run record with metadata CAS",
            || {
                self.connection.execute(
                    r#"
                UPDATE runs
                SET finished_at = ?1, status = ?2, metadata_json = ?3
                WHERE id = ?4 AND status = ?5 AND metadata_json = ?6
                "#,
                    params![
                        finished_at,
                        status.as_str(),
                        serialized,
                        run_id,
                        RunStatus::Running.as_str(),
                        expected,
                    ],
                )
            },
        )?;
        if rows == 0 {
            return Ok(None);
        }
        self.get_run(run_id)
    }

    pub fn update_run_metadata(
        &self,
        run_id: &str,
        metadata_json: serde_json::Value,
    ) -> Result<RunRecord> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        let serialized = self.serialize_with_payloads(&metadata_json)?;
        let rows = execute_with_retry(&self.connection, "update run metadata", || {
            self.connection.execute(
                r#"
                UPDATE runs
                SET metadata_json = ?1
                WHERE id = ?2
                "#,
                params![serialized, run_id],
            )
        })?;

        if rows == 0 {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!("run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            ));
        }

        self.get_run(run_id)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "Updated run record {run_id} but could not read it back"
            ))
        })
    }

    /// Replace metadata only while the run remains active. A terminal winner
    /// must never be overwritten by a late heartbeat or progress writer.
    pub fn update_running_run_metadata(
        &self,
        run_id: &str,
        metadata_json: serde_json::Value,
    ) -> Result<Option<RunRecord>> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        let serialized = self.serialize_with_payloads(&metadata_json)?;
        let rows = execute_with_retry(&self.connection, "update running run metadata", || {
            self.connection.execute(
                r#"
                UPDATE runs
                SET metadata_json = ?1
                WHERE id = ?2 AND status = ?3
                "#,
                params![serialized, run_id, RunStatus::Running.as_str()],
            )
        })?;
        if rows == 0 {
            return Ok(None);
        }
        self.get_run(run_id)
    }

    /// Apply a JSON merge patch while a run is active. Progress writers use
    /// this instead of replacing the admission owner and other durable context.
    /// The merge and active-state fence happen in the same SQLite statement.
    pub fn patch_running_run_metadata(
        &self,
        run_id: &str,
        patch: serde_json::Value,
    ) -> Result<Option<RunRecord>> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        if !patch.is_object() {
            return Err(Error::validation_invalid_argument(
                "metadata_patch",
                "running run metadata patch must be an object",
                Some(run_id.to_string()),
                None,
            ));
        }
        let serialized = self.serialize_with_payloads(&patch)?;
        let transaction =
            begin_control_plane_write(&self.connection, "patch running run metadata")?;
        let merged: Option<String> = transaction
            .query_row(
                "SELECT json_patch(metadata_json, ?1) FROM runs WHERE id = ?2 AND status = ?3",
                params![serialized, run_id, RunStatus::Running.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(sqlite_error("merge running run metadata"))?;
        let Some(merged) = merged else {
            return Ok(None);
        };
        let merged = if merged.len() > super::metadata_payloads::RUN_METADATA_CAP {
            let merged = serde_json::from_str(&merged).map_err(|error| {
                Error::internal_json(error.to_string(), Some("parse merged run metadata".into()))
            })?;
            self.serialize_with_payloads(&merged)?
        } else {
            merged
        };
        let rows = transaction
            .execute(
                "UPDATE runs SET metadata_json = ?1 WHERE id = ?2 AND status = ?3",
                params![merged, run_id, RunStatus::Running.as_str()],
            )
            .map_err(sqlite_error("patch running run metadata"))?;
        transaction
            .commit()
            .map_err(sqlite_error("commit metadata patch"))?;
        if rows == 0 {
            return Ok(None);
        }
        self.get_run(run_id)
    }

    /// Start a durable detached-owner handoff. A watcher treats `transferring`
    /// as live only until its recorded deadline, preventing an exited launcher
    /// from being mistaken for the worker before that worker acknowledges.
    pub fn begin_running_run_handoff(
        &self,
        run_id: &str,
        worker_pid: u32,
        deadline_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<RunRecord>> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        let owner = self.serialize_with_payloads(&serde_json::json!({
            "pid": worker_pid,
            "recorded_at": chrono::Utc::now().to_rfc3339(),
        }))?;
        let handoff = self.serialize_with_payloads(&serde_json::json!({
            "state": "transferring",
            "launcher_pid": std::process::id(),
            "worker_pid": worker_pid,
            "deadline_unix_ms": deadline_at.timestamp_millis(),
        }))?;
        let rows = execute_with_retry(&self.connection, "begin running run handoff", || {
            self.connection.execute(
                "UPDATE runs SET metadata_json = json_set(metadata_json, '$.homeboy_run_owner', json(?1), '$.homeboy_ownership_handoff', json(?2)) WHERE id = ?3 AND status = ?4",
                params![owner, handoff, run_id, RunStatus::Running.as_str()],
            )
        })?;
        if rows == 0 {
            return Ok(None);
        }
        self.get_run(run_id)
    }

    /// A detached worker may resume only by acknowledging the exact handoff
    /// offered to its PID. This is the durable ownership boundary.
    pub fn accept_running_run_handoff(
        &self,
        run_id: &str,
        worker_pid: u32,
    ) -> Result<Option<RunRecord>> {
        validate_required("run_id", run_id)?;
        let accepted_at = chrono::Utc::now().to_rfc3339();
        let now_unix_ms = chrono::Utc::now().timestamp_millis();
        let rows = execute_with_retry(&self.connection, "accept running run handoff", || {
            self.connection.execute(
                "UPDATE runs SET metadata_json = json_set(metadata_json, '$.homeboy_ownership_handoff.state', 'accepted', '$.homeboy_ownership_handoff.accepted_at', ?1) WHERE id = ?2 AND status = ?3 AND json_extract(metadata_json, '$.homeboy_ownership_handoff.state') = 'transferring' AND json_extract(metadata_json, '$.homeboy_ownership_handoff.worker_pid') = ?4 AND CAST(json_extract(metadata_json, '$.homeboy_ownership_handoff.deadline_unix_ms') AS INTEGER) > ?5",
                params![accepted_at, run_id, RunStatus::Running.as_str(), worker_pid, now_unix_ms],
            )
        })?;
        if rows == 0 {
            return Ok(None);
        }
        self.get_run(run_id)
    }

    /// Settle an unacknowledged handoff as an error. This is deliberately a
    /// conditional terminal write so a late child cannot resurrect the run.
    pub fn fail_running_run_handoff(
        &self,
        run_id: &str,
        worker_pid: u32,
        reason: &str,
    ) -> Result<Option<RunRecord>> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run_id", run_id)?;
        let Some(run) = self.get_run(run_id)? else {
            return Ok(None);
        };
        if run.status != RunStatus::Running.as_str()
            || run
                .metadata_json
                .pointer("/homeboy_ownership_handoff/state")
                .and_then(serde_json::Value::as_str)
                != Some("transferring")
            || run
                .metadata_json
                .pointer("/homeboy_ownership_handoff/worker_pid")
                .and_then(serde_json::Value::as_u64)
                != Some(worker_pid as u64)
        {
            return Ok(None);
        }
        let mut metadata = run.metadata_json.clone();
        if let Some(object) = metadata.as_object_mut() {
            object.insert(
                "homeboy_ownership_handoff".to_string(),
                serde_json::json!({
                    "state": "failed",
                    "worker_pid": worker_pid,
                    "failed_at": chrono::Utc::now().to_rfc3339(),
                    "reason": reason,
                }),
            );
            object.insert("observation_status".to_string(), serde_json::json!("error"));
            object.insert("error".to_string(), serde_json::json!(reason));
        }
        let finished_at = chrono::Utc::now().to_rfc3339();
        let metadata = self.serialize_with_payloads(&metadata)?;
        let rows = execute_with_retry(&self.connection, "fail running run handoff", || {
            self.connection.execute(
                "UPDATE runs SET finished_at = ?1, status = ?2, metadata_json = ?3 WHERE id = ?4 AND status = ?5 AND json_extract(metadata_json, '$.homeboy_ownership_handoff.state') = 'transferring' AND json_extract(metadata_json, '$.homeboy_ownership_handoff.worker_pid') = ?6",
                params![
                    finished_at,
                    RunStatus::Error.as_str(),
                    metadata,
                    run_id,
                    RunStatus::Running.as_str(),
                    worker_pid,
                ],
            )
        })?;
        if rows == 0 {
            return Ok(None);
        }
        self.get_run(run_id)
    }

    /// A watcher uses this to make a dead launcher/never-started worker visible
    /// as a terminal error rather than eventually classifying it as a generic
    /// stale owner.
    pub fn expire_running_run_handoff(&self, run_id: &str) -> Result<Option<RunRecord>> {
        let Some(run) = self.get_run(run_id)? else {
            return Ok(None);
        };
        let handoff = run.metadata_json.get("homeboy_ownership_handoff");
        let state = handoff
            .and_then(|handoff| handoff.get("state"))
            .and_then(serde_json::Value::as_str);
        let worker_pid = handoff
            .and_then(|handoff| handoff.get("worker_pid"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        let deadline_unix_ms = handoff
            .and_then(|handoff| handoff.get("deadline_unix_ms"))
            .and_then(serde_json::Value::as_i64);
        if state == Some("transferring")
            && deadline_unix_ms
                .is_some_and(|deadline| deadline <= chrono::Utc::now().timestamp_millis())
        {
            return self.fail_expired_running_run_handoff(
                run_id,
                worker_pid.unwrap_or_default(),
                deadline_unix_ms.expect("expired handoff has a deadline"),
            );
        }
        Ok(None)
    }

    fn fail_expired_running_run_handoff(
        &self,
        run_id: &str,
        worker_pid: u32,
        deadline_unix_ms: i64,
    ) -> Result<Option<RunRecord>> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        let Some(run) = self.get_run(run_id)? else {
            return Ok(None);
        };
        let reason = "detached worker did not acknowledge ownership before the handoff deadline";
        let mut metadata = run.metadata_json.clone();
        if let Some(object) = metadata.as_object_mut() {
            object.insert(
                "homeboy_ownership_handoff".to_string(),
                serde_json::json!({
                    "state": "failed",
                    "worker_pid": worker_pid,
                    "failed_at": chrono::Utc::now().to_rfc3339(),
                    "reason": reason,
                }),
            );
            object.insert("observation_status".to_string(), serde_json::json!("error"));
            object.insert("error".to_string(), serde_json::json!(reason));
        }
        let finished_at = chrono::Utc::now().to_rfc3339();
        let metadata = self.serialize_with_payloads(&metadata)?;
        let now_unix_ms = chrono::Utc::now().timestamp_millis();
        let rows = execute_with_retry(&self.connection, "expire running run handoff", || {
            self.connection.execute(
                "UPDATE runs SET finished_at = ?1, status = ?2, metadata_json = ?3 WHERE id = ?4 AND status = ?5 AND json_extract(metadata_json, '$.homeboy_ownership_handoff.state') = 'transferring' AND json_extract(metadata_json, '$.homeboy_ownership_handoff.worker_pid') = ?6 AND CAST(json_extract(metadata_json, '$.homeboy_ownership_handoff.deadline_unix_ms') AS INTEGER) = ?7 AND ?7 <= ?8",
                params![finished_at, RunStatus::Error.as_str(), metadata, run_id, RunStatus::Running.as_str(), worker_pid, deadline_unix_ms, now_unix_ms],
            )
        })?;
        if rows == 0 {
            return Ok(None);
        }
        self.get_run(run_id)
    }

    pub fn get_run(&self, run_id: &str) -> Result<Option<RunRecord>> {
        validate_required("run_id", run_id)?;
        self.connection
            .query_row(GET_RUN_QUERY, [run_id], row_to_run_record)
            .optional()
            .map_err(|error| self.read_error("read run record", error))
    }

    /// Check an exact run or its resource alias for a metadata path, without
    /// decoding the row or resolving externalized metadata.
    pub fn run_has_metadata(
        &self,
        id: &str,
        kind: &str,
        json_path: &str,
        alias_type: Option<&str>,
    ) -> Result<bool> {
        let exact = "SELECT EXISTS (SELECT 1 FROM runs WHERE id = ?1 AND kind = ?2 AND json_type(metadata_json, ?3) IS NOT NULL)";
        let by_alias = "SELECT EXISTS (SELECT 1 FROM runs WHERE id IN (?1, (SELECT resource_id FROM control_plane_resource_aliases WHERE resource_type = ?4 AND alias = ?1)) AND kind = ?2 AND json_type(metadata_json, ?3) IS NOT NULL)";
        let result = if let Some(alias_type) = alias_type {
            if !self.control_plane_resource_authority_readable()? {
                return self.run_has_metadata(id, kind, json_path, None);
            }
            self.connection
                .prepare_cached(by_alias)
                .and_then(|mut query| {
                    query.query_row(params![id, kind, json_path, alias_type], |row| row.get(0))
                })
        } else {
            self.connection.prepare_cached(exact).and_then(|mut query| {
                query.query_row(params![id, kind, json_path], |row| row.get(0))
            })
        };
        result.map_err(|error| self.read_error("check run metadata", error))
    }

    /// Read an agent-task run's state from its row without decoding the record
    /// or its aggregate.
    pub fn agent_task_run_state(&self, run_id: &str) -> Result<Option<AgentTaskRunStateRow>> {
        validate_required("run_id", run_id)?;
        self.connection
            .prepare_cached(AGENT_TASK_RUN_STATE_QUERY)
            .and_then(|mut query| {
                query
                    .query_row([run_id], |row| {
                        Ok(AgentTaskRunStateRow {
                            schema: row.get(0)?,
                            state: row.get(1)?,
                            has_aggregate: row.get(2)?,
                        })
                    })
                    .optional()
            })
            .map_err(|error| self.read_error("read agent-task run state", error))
    }

    /// Follow a durable resource alias and read its run in one query.
    pub fn get_run_by_alias(&self, id: &str, resource_type: &str) -> Result<Option<RunRecord>> {
        validate_required("run_id", id)?;
        self.connection
            .query_row(
                GET_RUN_BY_ALIAS_QUERY,
                [id, resource_type],
                row_to_run_record,
            )
            .optional()
            .map_err(|error| self.read_error("read run by resource alias", error))
    }

    /// Ids of the runs whose id starts with `prefix`, at most `limit`: the
    /// runs a workflow instance launched carry its id as their prefix.
    pub fn run_ids_with_prefix(&self, prefix: &str, limit: i64) -> Result<Vec<String>> {
        validate_required("prefix", prefix)?;
        // A primary-key range: every id that starts with `prefix` sorts at or
        // after it and before `prefix` followed by U+10FFFF.
        let upper = format!("{prefix}\u{10FFFF}");
        let mut statement = self
            .connection
            .prepare("SELECT id FROM runs WHERE id >= ?1 AND id < ?2 ORDER BY id LIMIT ?3")
            .map_err(|error| self.read_error("list runs by id prefix", error))?;
        let ids = statement
            .query_map(rusqlite::params![prefix, upper, limit], |row| row.get(0))
            .and_then(|rows| rows.collect::<std::result::Result<Vec<String>, _>>())
            .map_err(|error| self.read_error("list runs by id prefix", error))?;
        Ok(ids)
    }

    pub(crate) fn read_error(&self, operation: &'static str, error: rusqlite::Error) -> Error {
        if self.readonly && is_transient_lock_error(&error) {
            Error::observation_store_busy(
                self.path.to_string_lossy(),
                operation,
                super::SQLITE_READ_ONLY_TIMEOUT.as_millis() as u64,
            )
        } else {
            sqlite_error(operation)(error)
        }
    }

    /// List runs, discarding any signal that the page was cut short.
    ///
    /// The returned `Vec` is indistinguishable from a complete answer even when
    /// more rows matched the filter, so this is a **display-path** accessor.
    /// Any caller whose logic treats "absent from this list" as "does not
    /// exist" must use [`ObservationStore::list_runs_page`] and honour
    /// `RunPage::truncated`, or [`ObservationStore::list_runs_all`] to walk
    /// every matching row. See #11177 (and #11116, the outage it caused).
    /// Read only the indexed ownership projection, never task payloads or
    /// historical rows. Lifecycle writes maintain this covering index atomically.
    pub fn active_task_scope(&self, caller_context: &str) -> Result<serde_json::Value> {
        validate_required("caller_context", caller_context)?;
        let mut statement = self
            .connection
            .prepare(ACTIVE_TASK_SCOPE_QUERY)
            .map_err(sqlite_error("prepare indexed active task scope"))?;
        let rows = statement
            .query_map(params![caller_context], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(sqlite_error("read indexed active task scope"))?;
        let rows = collect_rows(rows, "collect indexed active task scope")?;
        if rows.len() > 32 {
            return Err(Error::internal_unexpected(
                "Active task scope exceeds 32 owners; refusing a truncated ownership answer",
            ));
        }
        let mut workspaces = std::collections::BTreeMap::<(String, String), Vec<String>>::new();
        let mut pending_run_ids = Vec::new();
        for (id, repository, directory) in rows {
            match (repository, directory) {
                (Some(repository), Some(directory))
                    if !repository.is_empty() && std::path::Path::new(&directory).is_absolute() =>
                {
                    workspaces
                        .entry((repository, directory))
                        .or_default()
                        .push(id);
                }
                _ => pending_run_ids.push(id),
            }
        }
        Ok(serde_json::json!({
            "schema": "homeboy/agent-task-active-scope/v1",
            "caller_context": caller_context,
            "workspaces": workspaces.into_iter().map(|((repository, working_directory), run_ids)| serde_json::json!({"repository": repository, "working_directory": working_directory, "run_ids": run_ids})).collect::<Vec<_>>(),
            "pending_run_ids": pending_run_ids,
        }))
    }

    /// True while this store holds an unmaterialized Cook admission that is
    /// neither materialized nor terminal. The local controller daemon schedules
    /// those admissions from this same store, so it must stay up while one is
    /// pending (#17506). Materialization terminates the parent record, so the
    /// live-state filter alone excludes it.
    ///
    /// The daemon lifetime monitor asks this every second, so it must read the
    /// active-scope partial index's rows only (#17673); see
    /// [`PENDING_UNMATERIALIZED_COOK_ADMISSION_QUERY`].
    pub fn has_pending_unmaterialized_cook_admission(&self) -> Result<bool> {
        // A read-only open of a missing store is an in-memory placeholder that
        // has no runs and none of the store's indexes.
        if self.connection.path().is_none_or(str::is_empty) {
            return Ok(false);
        }
        self.connection
            .query_row(PENDING_UNMATERIALIZED_COOK_ADMISSION_QUERY, [], |row| {
                row.get(0)
            })
            .map_err(sqlite_error("read pending unmaterialized Cook admissions"))
    }

    /// Whether a workflow instance's controller job is still active in the
    /// daemon ledger. That job, not the process that created the row, owns
    /// the instance's run: a restarted daemon resumes it in place.
    pub fn workflow_instance_job_is_active(&self, instance: &str) -> Result<bool> {
        if self.connection.path().is_none_or(str::is_empty) {
            return Ok(false);
        }
        self.connection
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM daemon_jobs WHERE active = 1 \
                 AND json_extract(body, '$.controller_job.job_type') = 'workflow' \
                 AND json_extract(body, '$.controller_job.public_request.instance') = ?1)",
                [instance],
                |row| row.get(0),
            )
            .map_err(sqlite_error("read active workflow instance job"))
    }

    pub fn list_runs(&self, filter: RunListFilter) -> Result<Vec<RunRecord>> {
        Ok(self.list_runs_page(filter)?.runs)
    }

    /// List a page of runs together with an explicit truncation signal and the
    /// position to resume from.
    ///
    /// The applied page size is clamped into `[1, MAX_RUN_PAGE_LIMIT]`; a
    /// request above that ceiling is reduced, but the reduction is now
    /// observable through `RunPage::applied_limit` and `RunPage::truncated`
    /// instead of being silent (#11177). Truncation is detected by reading one
    /// row past the page, so a result that exactly fills the limit is not
    /// mistaken for a truncated one.
    pub fn list_runs_page(&self, filter: RunListFilter) -> Result<RunPage> {
        self.list_runs_page_with_row_policy(filter, false)
    }

    /// Telemetry must not make inspection fail because one historical row is malformed.
    pub(crate) fn list_runs_best_effort(&self, filter: RunListFilter) -> Result<Vec<RunRecord>> {
        Ok(self.list_runs_page_with_row_policy(filter, true)?.runs)
    }

    fn list_runs_page_with_row_policy(
        &self,
        filter: RunListFilter,
        skip_malformed: bool,
    ) -> Result<RunPage> {
        let limit = filter
            .limit
            .unwrap_or(DEFAULT_RUN_PAGE_LIMIT)
            .clamp(1, MAX_RUN_PAGE_LIMIT);
        let offset = filter.offset.unwrap_or(0).max(0);
        // Read one row past the page so "ended on the boundary" and "there is
        // more" are distinguishable rather than conflated.
        let probe = limit + 1;
        let mut predicates = Vec::new();
        let mut values: Vec<&dyn ToSql> = Vec::new();
        if let Some(kind) = filter.kind.as_ref() {
            predicates.push("kind = ?");
            values.push(kind);
        }
        if let Some(component_id) = filter.component_id.as_ref() {
            predicates.push("component_id = ?");
            values.push(component_id);
        }
        if let Some(status) = filter.status.as_ref() {
            predicates.push("status = ?");
            values.push(status);
        }
        if let Some(rig_id) = filter.rig_id.as_ref() {
            predicates.push("rig_id = ?");
            values.push(rig_id);
        }
        if let Some(cursor) = filter.after.as_ref() {
            // Keyset resume in the canonical `started_at DESC, id DESC` order.
            // A tuple comparison lets SQLite seek directly to the cursor.
            predicates.push("(started_at, id) < (?, ?)");
            values.push(&cursor.started_at);
            values.push(&cursor.id);
        }
        let where_clause = if predicates.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", predicates.join(" AND "))
        };
        // The kind/component index cannot supply recency order when the
        // component is unspecified. Walk the ordered index and stop at LIMIT
        // instead of sorting the entire history for one kind. The in-memory
        // placeholder for a missing store has none of the store's indexes.
        let placeholder = self.connection.path().is_none_or(str::is_empty);
        let index = match (&filter.kind, &filter.component_id, &filter.status) {
            _ if placeholder => "",
            (Some(_), None, Some(_)) => "INDEXED BY idx_runs_status_started_at_desc",
            (Some(_), None, None) => "INDEXED BY idx_runs_started_at_desc",
            _ => "",
        };
        values.push(&probe);
        values.push(&offset);
        let mut statement = self
            .connection
            .prepare(&format!(
                r#"
                SELECT id, kind, component_id, started_at, finished_at, status, command, cwd,
                       homeboy_version, git_sha, rig_id, metadata_json
                FROM runs {index}
                {where_clause}
                ORDER BY started_at DESC, id DESC
                LIMIT ? OFFSET ?
                "#,
            ))
            .map_err(sqlite_error("prepare list run records"))?;
        let rows = statement
            .query_map(params_from_iter(values), row_to_run_record)
            .map_err(sqlite_error("list run records"))?;

        let runs = if skip_malformed {
            rows.filter_map(|row| match row {
                Ok(run) => Some(run),
                Err(error) => {
                    crate::log_status!("runs", "skipping malformed telemetry row: {}", error);
                    None
                }
            })
            .collect()
        } else {
            collect_rows(rows, "collect run records")?
        };
        Ok(run_page_from_probe(runs, limit, offset))
    }

    pub fn list_mission_runs_page(
        &self,
        mission_id: &str,
        after: Option<&RunCursor>,
        limit: usize,
    ) -> Result<RunPage> {
        validate_required("mission_id", mission_id)?;
        let limit = limit.clamp(1, MAX_RUN_PAGE_LIMIT as usize);
        let probe = i64::try_from(limit + 1).expect("bounded mission run page");
        let started_at = after.map(|cursor| cursor.started_at.as_str());
        let id = after.map(|cursor| cursor.id.as_str());
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT r.id, r.kind, r.component_id, r.started_at, r.finished_at, r.status,
                       r.command, r.cwd, r.homeboy_version, r.git_sha, r.rig_id, r.metadata_json
                FROM runs r
                WHERE r.mission_id = ?1
                  AND (?2 IS NULL OR r.started_at < ?2 OR (r.started_at = ?2 AND r.id < ?3))
                ORDER BY r.started_at DESC, r.id DESC
                LIMIT ?4
                "#,
            )
            .map_err(sqlite_error("prepare control-plane mission run page"))?;
        let rows = statement
            .query_map(
                params![mission_id, started_at, id, probe],
                row_to_run_record,
            )
            .map_err(sqlite_error("list control-plane mission runs"))?;
        let runs = collect_rows(rows, "collect control-plane mission runs")?;
        Ok(run_page_from_probe(runs, limit as i64, 0))
    }

    /// One page of control-plane runs: every mission-bound run plus every
    /// agent-task lifecycle run. An agent-task run is a control-plane resource
    /// whether or not it belongs to a mission (`GET .../runs/:id` serves it
    /// either way), so a list limited to mission-bound rows hid every non-Cook
    /// agent-task run that `runs list --kind agent-task` shows (#13697). Generic
    /// observation runs still need a mission to be control-plane resources.
    pub fn list_control_plane_runs_page(
        &self,
        after: Option<&RunCursor>,
        limit: usize,
    ) -> Result<RunPage> {
        let limit = limit.clamp(1, MAX_RUN_PAGE_LIMIT as usize);
        let probe = i64::try_from(limit + 1).expect("bounded control-plane run page");
        let started_at = after.map(|cursor| cursor.started_at.as_str());
        let id = after.map(|cursor| cursor.id.as_str());
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT r.id, r.kind, r.component_id, r.started_at, r.finished_at, r.status,
                       r.command, r.cwd, r.homeboy_version, r.git_sha, r.rig_id, r.metadata_json
                FROM runs r
                WHERE (r.mission_id IS NOT NULL OR r.kind = 'agent-task')
                  AND (?1 IS NULL OR r.started_at < ?1 OR (r.started_at = ?1 AND r.id < ?2))
                ORDER BY r.started_at DESC, r.id DESC
                LIMIT ?3
                "#,
            )
            .map_err(sqlite_error("prepare canonical control-plane run page"))?;
        let rows = statement
            .query_map(params![started_at, id, probe], row_to_run_record)
            .map_err(sqlite_error("list canonical control-plane runs"))?;
        let runs = collect_rows(rows, "collect canonical control-plane runs")?;
        Ok(run_page_from_probe(runs, limit as i64, 0))
    }

    /// Walk every run matching `filter`, paginating internally so the answer is
    /// complete rather than silently cut at the page ceiling.
    ///
    /// `filter.limit` is ignored — completeness is the point. Pagination uses a
    /// keyset cursor, so rows inserted mid-walk cannot shift the window and
    /// cause a row to be skipped. If the result would exceed
    /// `MAX_EXHAUSTIVE_RUN_ROWS` the call **fails loudly** instead of returning
    /// a quietly partial set (#11177).
    pub fn list_runs_all(&self, filter: RunListFilter) -> Result<Vec<RunRecord>> {
        let mut page_filter = RunListFilter {
            limit: Some(MAX_RUN_PAGE_LIMIT),
            offset: None,
            ..filter
        };
        let mut collected: Vec<RunRecord> = Vec::new();
        loop {
            let page = self.list_runs_page(page_filter.clone())?;
            collected.extend(page.runs);
            if !page.truncated {
                return Ok(collected);
            }
            if collected.len() as i64 >= MAX_EXHAUSTIVE_RUN_ROWS {
                return Err(Error::internal_unexpected(format!(
                    "run listing exceeded the {MAX_EXHAUSTIVE_RUN_ROWS} row exhaustive-walk ceiling; \
                     narrow the filter or paginate explicitly with list_runs_page"
                )));
            }
            // `truncated` implies a non-empty page, so a missing cursor would be
            // a store bug; stop rather than loop forever on it.
            let Some(cursor) = page.next_cursor else {
                return Ok(collected);
            };
            page_filter.after = Some(cursor);
        }
    }

    /// Install the optional orchestration index before daemon recovery ticks
    /// start. Replace the index for the retired metadata layout, if present.
    pub(crate) fn prepare_orchestration_work_index(path: &Path) -> Result<()> {
        let connection = schema::open_initialized_connection(path)?;
        connection
            .execute_batch(&format!(
                "DROP INDEX IF EXISTS idx_agent_task_orchestration_work; \
                 CREATE INDEX IF NOT EXISTS {ORCHESTRATION_WORK_INDEX} \
                 ON runs (kind, started_at DESC, id DESC) WHERE {}",
                orchestration_work_predicate()
            ))
            .map_err(sqlite_error("initialize agent-task orchestration index"))
    }

    /// Agent-task rows that may still owe orchestration work, newest first,
    /// without decoding settled history. The caller applies its own verdict to
    /// every returned row; this only narrows the rows it has to read.
    pub fn list_agent_task_orchestration_candidates(
        &self,
        select: &AgentTaskOrchestrationCandidates<'_>,
        limit: usize,
    ) -> Result<Vec<RunRecord>> {
        let limit = i64::try_from(limit.clamp(1, MAX_RUN_PAGE_LIMIT as usize))
            .expect("bounded run query limit");
        let states = serde_json::to_string(select.continuation_states)
            .map_err(|error| crate::Error::internal_json(error.to_string(), None))?;
        // Read-only callers also work on v32 ledgers that have not been opened
        // by the daemon yet. Do not take a writer lock on their behalf.
        let indexed = select
            .continuation_states
            .iter()
            .all(|state| INDEXED_CONTINUATION_STATES.contains(state))
            && self
                .connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
                    [ORCHESTRATION_WORK_INDEX],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(sqlite_error("inspect agent-task orchestration index"))?;
        let mut statement = self
            .connection
            .prepare_cached(&agent_task_orchestration_candidates_query(indexed))
            .map_err(sqlite_error("prepare agent-task orchestration candidates"))?;
        let rows = statement
            .query_map(
                params![states, select.active_promotion, select.running, limit],
                row_to_run_record,
            )
            .map_err(sqlite_error("query agent-task orchestration candidates"))?;
        collect_rows(rows, "collect agent-task orchestration candidates")
    }

    /// Runs that retry `retry_of` and whose id starts with `id_prefix`, with an
    /// explicit truncation signal: in a retry lineage a missing sibling is a
    /// wrong answer, not a slow one (#11177).
    pub fn list_runs_by_retry_of_page(
        &self,
        kind: &str,
        retry_of: &str,
        id_prefix: &str,
        limit: usize,
    ) -> Result<RunPage> {
        let limit = i64::try_from(limit.clamp(1, MAX_RUN_PAGE_LIMIT as usize))
            .expect("bounded run query limit");
        let probe = limit + 1;
        let id_end = format!("{id_prefix}{}", char::MAX);
        let mut statement = self
            .connection
            .prepare(RETRY_SUCCESSORS_QUERY)
            .map_err(sqlite_error("prepare retry successor query"))?;
        let rows = statement
            .query_map(
                params![kind, retry_of, id_prefix, id_end, probe],
                row_to_run_record,
            )
            .map_err(sqlite_error("query retry successors"))?;
        let runs = collect_rows(rows, "collect retry successors")?;
        Ok(run_page_from_probe(runs, limit, 0))
    }

    /// Eligible runner-exec recovery sources, optionally restricted to one child
    /// source given as `(run id, lease token)`. Eligibility applies before the
    /// limit so unrelated running rows cannot starve recovery. A child also
    /// accepts the unexpired lease the scheduler granted to its own token.
    ///
    /// A source whose recorded owner process is still alive is in flight, not
    /// interrupted: its controller is still polling the daemon job and will
    /// project the terminal result itself. Its foreground source lease can
    /// lapse between polls, so the lease alone does not prove abandonment.
    /// Excluding live owners here keeps the startup scheduler and the recovery
    /// child on one definition of "interrupted"; a source whose owner died
    /// (or that predates owner metadata) stays eligible.
    pub fn list_runner_exec_recovery_candidates(
        &self,
        source: Option<(&str, &str)>,
        limit: i64,
    ) -> Result<Vec<RunRecord>> {
        let mut statement = self.connection.prepare(
            r#"
            SELECT id, kind, component_id, started_at, finished_at, status, command, cwd,
                   homeboy_version, git_sha, rig_id, metadata_json
            FROM runs
            WHERE kind = 'runner_execution' AND status = 'running'
              AND (?1 IS NULL OR id = ?1)
              AND json_extract(metadata_json, '$.kind') = 'runner_exec'
              AND json_type(metadata_json, '$.runner_id') = 'text'
              AND json_type(metadata_json, '$.runner_job_id') = 'text'
              AND cwd IS NOT NULL
              AND (json_type(metadata_json, '$.runner_exec_source_lease.expires_at_ms') IS NOT 'integer'
                   OR json_extract(metadata_json, '$.runner_exec_source_lease.expires_at_ms') < ?2
                   OR json_extract(metadata_json, '$.runner_exec_source_lease.source_token') = ?3)
              AND COALESCE(json_extract(metadata_json, '$.runner_exec_recovery.phase'), '') != 'blocked'
            ORDER BY started_at DESC, id DESC
            "#,
        ).map_err(sqlite_error("prepare runner-exec recovery candidates"))?;
        let rows = statement
            .query_map(
                params![
                    source.map(|(id, _)| id),
                    chrono::Utc::now().timestamp_millis(),
                    source.map(|(_, token)| token)
                ],
                row_to_run_record,
            )
            .map_err(sqlite_error("query runner-exec recovery candidates"))?;
        // Owner liveness is a process check, so it filters the lazily stepped
        // rows before the limit rather than in SQL after it.
        let limit = usize::try_from(limit.max(0)).unwrap_or(usize::MAX);
        let mut candidates = Vec::new();
        for row in rows {
            if candidates.len() >= limit {
                break;
            }
            let run = row.map_err(sqlite_error("collect runner-exec recovery candidates"))?;
            if crate::observation::run_owner_pid(&run)
                .is_some_and(homeboy_engine_primitives::command::process_is_running)
            {
                continue;
            }
            candidates.push(run);
        }
        Ok(candidates)
    }

    /// List every currently running run so callers can retain active work when
    /// applying a separate display limit to recent history.
    pub fn list_active_runs(&self) -> Result<Vec<RunRecord>> {
        self.list_active_runs_bounded(i64::MAX)
    }

    /// List the newest active runs without scanning an unbounded stale corpus.
    pub fn list_active_runs_bounded(&self, limit: i64) -> Result<Vec<RunRecord>> {
        let mut statement = self
            .connection
            .prepare(ACTIVE_RUNS_QUERY)
            .map_err(sqlite_error("prepare list active run records"))?;
        let rows = statement
            .query_map(
                params![RunStatus::Running.as_str(), limit.max(1)],
                row_to_run_record,
            )
            .map_err(sqlite_error("list active run records"))?;

        collect_rows(rows, "collect active run records")
    }

    pub fn latest_run(&self, mut filter: RunListFilter) -> Result<Option<RunRecord>> {
        filter.limit = Some(1);
        Ok(self.list_runs(filter)?.into_iter().next())
    }

    /// The stored status of each of `ids` that has a row, without loading any
    /// run metadata. Labels Homeboy does not own are omitted, not guessed.
    pub(crate) fn run_statuses(&self, ids: &[String]) -> Result<Vec<(String, RunStatus)>> {
        let mut statuses = Vec::new();
        for batch in ids.chunks(MAX_RUN_PAGE_LIMIT as usize) {
            let placeholders = vec!["?"; batch.len()].join(", ");
            let mut statement = self
                .connection
                .prepare(&format!(
                    "SELECT id, status FROM runs WHERE id IN ({placeholders})"
                ))
                .map_err(sqlite_error("prepare run statuses"))?;
            let rows = statement
                .query_map(params_from_iter(batch), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(sqlite_error("read run statuses"))?;
            let rows: Vec<(String, String)> = collect_rows(rows, "collect run statuses")?;
            statuses.extend(
                rows.into_iter()
                    .filter_map(|(id, label)| Some((id, RunStatus::from_label(&label)?))),
            );
        }
        Ok(statuses)
    }

    /// Return a bounded page of terminal rows older than their effective cutoff.
    /// Unknown statuses are retained rather than guessed terminal.
    pub(crate) fn terminal_run_page(
        &self,
        cutoffs: &crate::observation::TerminalRunCutoffs,
        after: Option<&crate::observation::run_retention_policy::TerminalRunPosition>,
        limit: i64,
    ) -> Result<
        Vec<(
            crate::observation::run_retention_policy::TerminalRunPosition,
            String,
        )>,
    > {
        let mut values: Vec<Option<&str>> = Vec::new();
        let age = cutoffs.sql_predicate("runs", "finished_at", &mut values);
        values.push(after.map(|key| key.finished_at.as_str()));
        values.push(after.map(|key| key.id.as_str()));
        let time = values.len() - 1;
        let id = values.len();
        let sql = format!(
            "SELECT finished_at, id, kind FROM runs WHERE {TERMINAL_RUN_STATUS_PREDICATE} AND {age} \
             AND (?{time} IS NULL OR (finished_at, id) > (?{time}, ?{id})) \
             ORDER BY finished_at, id LIMIT {}",
            limit.clamp(1, MAX_RUN_PAGE_LIMIT) + 1
        );
        let mut statement = self
            .connection
            .prepare(&sql)
            .map_err(sqlite_error("prepare terminal run retention candidates"))?;
        let rows = statement
            .query_map(params_from_iter(values), |row| {
                Ok((
                    crate::observation::run_retention_policy::TerminalRunPosition {
                        finished_at: row.get(0)?,
                        id: row.get(1)?,
                    },
                    row.get(2)?,
                ))
            })
            .map_err(sqlite_error("list terminal run retention candidates"))?;
        collect_rows(rows, "collect terminal run retention candidates")
    }

    pub(crate) fn is_terminal_retention_candidate(
        &self,
        position: &crate::observation::run_retention_policy::TerminalRunPosition,
        cutoffs: &crate::observation::TerminalRunCutoffs,
    ) -> Result<bool> {
        let mut values = vec![
            Some(position.id.as_str()),
            Some(position.finished_at.as_str()),
        ];
        let age = cutoffs.sql_predicate("runs", "finished_at", &mut values);
        self.connection
            .query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM runs WHERE id = ?1 AND finished_at = ?2 AND {TERMINAL_RUN_STATUS_PREDICATE} AND {age})"),
                params_from_iter(values),
                |row| row.get(0),
            )
            .map_err(sqlite_error("revalidate terminal run retention candidate"))
    }

    /// Delete terminal runs and every run-owned child row, set-based.
    ///
    /// Ids are processed in batches of [`TERMINAL_RUN_DELETE_BATCH`]; each
    /// batch is one short `BEGIN IMMEDIATE` transaction. Children are deleted
    /// explicitly so older databases that did not enable SQLite foreign keys
    /// keep referential integrity, and every statement repeats the terminal
    /// status predicate so a run that is still active is never touched.
    pub fn delete_terminal_runs(&mut self, ids: &[String]) -> Result<usize> {
        let mut removed = 0;
        for batch in ids.chunks(TERMINAL_RUN_DELETE_BATCH) {
            let placeholders = (1..=batch.len())
                .map(|index| format!("?{index}"))
                .collect::<Vec<_>>()
                .join(", ");
            let terminal_ids = format!(
                "SELECT id FROM runs WHERE id IN ({placeholders}) AND {TERMINAL_RUN_STATUS_PREDICATE}"
            );
            let tx = begin_control_plane_write(&self.connection, "retain terminal runs")?;
            for table in RUN_OWNED_CHILD_TABLES {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE run_id IN ({terminal_ids})"),
                    params_from_iter(batch),
                )
                .map_err(sqlite_error(format!("delete terminal run {table}")))?;
            }
            removed += tx.execute(
                &format!(
                    "DELETE FROM runs WHERE id IN ({placeholders}) AND {TERMINAL_RUN_STATUS_PREDICATE}"
                ),
                params_from_iter(batch),
            )
            .map_err(sqlite_error("delete terminal runs"))?;
            tx.commit()
                .map_err(sqlite_error("commit terminal run retention batch"))?;
        }
        self.compact_run_metadata()?;
        self.reclaim_retention_pages()?;
        Ok(removed)
    }

    /// Reclaim the freelist and leave incremental vacuum enabled. This can
    /// rewrite the entire file and must only run during explicit offline
    /// maintenance. Returns whether the auto-vacuum mode changed.
    pub fn compact_store(&self) -> Result<bool> {
        const OPERATION: &str = "compact observation store";
        let mode: i64 = self
            .connection
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))
            .map_err(sqlite_error(OPERATION))?;
        let free_pages: i64 = self
            .connection
            .pragma_query_value(None, "freelist_count", |row| row.get(0))
            .map_err(sqlite_error(OPERATION))?;
        if mode != 2 {
            self.connection
                .pragma_update(None, "auto_vacuum", "INCREMENTAL")
                .map_err(sqlite_error(OPERATION))?;
        }
        if mode == 0 || free_pages > 0 {
            self.connection
                .execute_batch("VACUUM")
                .map_err(sqlite_error(OPERATION))?;
            // VACUUM rewrites the whole database through the WAL; truncate it
            // so the reclaimed space returns to the filesystem.
            self.connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .map_err(sqlite_error(OPERATION))?;
        }
        Ok(mode != 2)
    }

    /// Reclaim only a small page budget, not the entire multi-GB freelist.
    /// Skip a busy writer rather than stalling the daemon's maintenance pass.
    pub(crate) fn reclaim_retention_pages(&self) -> Result<()> {
        let connection = schema::open_maintenance_connection(&self.path)?;
        let reclaim = || -> rusqlite::Result<()> {
            let mut statement = connection.prepare("PRAGMA incremental_vacuum(32)")?;
            let mut rows = statement.query([])?;
            while rows.next()?.is_some() {}
            Ok(())
        };
        match reclaim() {
            Err(error) if super::is_transient_lock_error(&error) => Ok(()),
            result => result.map_err(sqlite_error("reclaim retention page batch")),
        }
    }

    /// Discard a run whose observation could not be completed. Terminal runs
    /// are deliberately preserved for retention instead.
    pub fn discard_running_run(&self, run_id: &str) -> Result<bool> {
        validate_required("run_id", run_id)?;
        let tx = self
            .connection
            .unchecked_transaction()
            .map_err(sqlite_error("begin running run rollback"))?;
        let running: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE id = ?1 AND status = 'running')",
                [run_id],
                |row| row.get(0),
            )
            .map_err(sqlite_error("read running run rollback eligibility"))?;
        if !running {
            return Ok(false);
        }
        for table in RUN_OWNED_CHILD_TABLES {
            tx.execute(&format!("DELETE FROM {table} WHERE run_id = ?1"), [run_id])
                .map_err(sqlite_error(format!("delete running run {table}")))?;
        }
        tx.execute(
            "DELETE FROM runs WHERE id = ?1 AND status = 'running'",
            [run_id],
        )
        .map_err(sqlite_error("delete running run"))?;
        tx.commit()
            .map_err(sqlite_error("commit running run rollback"))?;
        Ok(true)
    }

    pub fn list_runs_started_since(&self, started_at: &str) -> Result<Vec<RunRecord>> {
        validate_required("started_at", started_at)?;
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT id, kind, component_id, started_at, finished_at, status, command, cwd,
                       homeboy_version, git_sha, rig_id, metadata_json
                FROM runs
                WHERE started_at >= ?1
                ORDER BY started_at DESC
                "#,
            )
            .map_err(sqlite_error("prepare list recent run records"))?;
        let rows = statement
            .query_map([started_at], row_to_run_record)
            .map_err(sqlite_error("list recent run records"))?;

        collect_rows(rows, "collect recent run records")
    }

    /// Atomically mark a run's notification as delivered.
    ///
    /// Sets `notification_delivered` in the run's `metadata_json` **only if**
    /// it is not already present. Returns `Ok(true)` if the marker was newly
    /// set (this caller won the exactly-once race) or `Ok(false)` if the run
    /// was already marked (another caller dispatched first).
    ///
    /// This is the single coordination point that prevents duplicate
    /// notifications when both the runner-direct path and the controller
    /// backstop observe a terminal run.
    pub fn mark_notification_delivered(&self, run_id: &str, delivered_by: &str) -> Result<bool> {
        validate_required("run_id", run_id)?;
        let marker = serde_json::json!({
            "at": chrono::Utc::now().to_rfc3339(),
            "by": delivered_by,
        });
        let marker_str = serde_json::to_string(&marker).map_err(|e| {
            Error::internal_json(
                e.to_string(),
                Some("serialize notification marker".to_string()),
            )
        })?;
        let rows = execute_with_retry(&self.connection, "mark notification delivered", || {
            self.connection.execute(
                r#"
                UPDATE runs
                SET metadata_json = json_set(
                    COALESCE(metadata_json, '{}'),
                    '$.notification_delivered',
                    json(?1)
                )
                WHERE id = ?2
                  AND json_extract(COALESCE(metadata_json, '{}'), '$.notification_delivered') IS NULL
                "#,
                params![marker_str, run_id],
            )
        })?;
        Ok(rows > 0)
    }

    /// Claim ownership of delivery without claiming that a transport delivered it.
    pub fn claim_notification(&self, run_id: &str) -> Result<bool> {
        let rows = execute_with_retry(&self.connection, "claim notification", || {
            self.connection.execute(
                "UPDATE runs SET metadata_json = json_set(COALESCE(metadata_json, '{}'), '$.notification_claimed', 1) WHERE id = ?1 AND json_extract(COALESCE(metadata_json, '{}'), '$.notification_claimed') IS NULL AND json_extract(COALESCE(metadata_json, '{}'), '$.notification_delivered') IS NULL",
                params![run_id],
            )
        })?;
        Ok(rows > 0)
    }

    /// Persist the successful transport receipt, never an attempted send.
    pub fn record_notification_receipt(
        &self,
        run_id: &str,
        delivered_by: &str,
        receipt: &serde_json::Value,
    ) -> Result<()> {
        let marker = serde_json::json!({
            "at": chrono::Utc::now().to_rfc3339(),
            "by": delivered_by,
            "transport_result": receipt,
        })
        .to_string();
        execute_with_retry(&self.connection, "record notification receipt", || {
            self.connection.execute(
                "UPDATE runs SET metadata_json = json_set(COALESCE(metadata_json, '{}'), '$.notification_delivered', json(?1)) WHERE id = ?2",
                params![marker, run_id],
            )
        })?;
        Ok(())
    }

    /// Check whether a run's notification has already been delivered.
    pub fn is_notification_delivered(&self, run_id: &str) -> Result<bool> {
        validate_required("run_id", run_id)?;
        let result: bool = self
            .connection
            .query_row(
                r#"
                SELECT json_extract(COALESCE(metadata_json, '{}'), '$.notification_delivered') IS NOT NULL
                FROM runs
                WHERE id = ?1
                "#,
                [run_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sqlite_error("check notification delivered"))?
            .unwrap_or(false);
        Ok(result)
    }

    pub fn import_run(&self, run: &RunRecord) -> Result<()> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run.id", &run.id)?;
        let metadata_json = self.serialize_with_payloads(&run.metadata_json)?;
        let inserted = execute_with_retry(&self.connection, "import run record", || {
            self.connection.execute(
                r#"
                INSERT OR IGNORE INTO runs(
                    id,
                    kind,
                    component_id,
                    started_at,
                    finished_at,
                    status,
                    command,
                    cwd,
                    homeboy_version,
                    git_sha,
                    rig_id,
                    metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                "#,
                params![
                    run.id,
                    run.kind,
                    run.component_id,
                    run.started_at,
                    run.finished_at,
                    run.status,
                    run.command,
                    run.cwd,
                    run.homeboy_version,
                    run.git_sha,
                    run.rig_id,
                    metadata_json,
                ],
            )
        })?;
        if inserted == 0 {
            let existing = self.get_run(&run.id)?.ok_or_else(|| {
                Error::internal_unexpected(format!(
                    "run import for {} was ignored but no existing record was found",
                    run.id
                ))
            })?;
            ensure_identical("run", &run.id, &existing, run)?;
        }
        Ok(())
    }

    /// Insert a synthetic controller run exactly once. The caller that wins the
    /// insert owns `publication_token`; concurrent readers must not inherit it.
    pub fn import_synthetic_run(&self, run: &RunRecord, publication_token: &str) -> Result<bool> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run.id", &run.id)?;
        let token = run
            .metadata_json
            .pointer("/lab/synthetic_publication_token")
            .and_then(serde_json::Value::as_str);
        if token != Some(publication_token) {
            return Err(Error::internal_unexpected(
                "synthetic run publication token does not match its metadata",
            ));
        }
        let metadata_json = self.serialize_with_payloads(&run.metadata_json)?;
        execute_with_retry(&self.connection, "import synthetic run record", || {
            self.connection.execute(
                r#"
                INSERT OR IGNORE INTO runs(
                    id, kind, component_id, started_at, finished_at, status,
                    command, cwd, homeboy_version, git_sha, rig_id, metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                "#,
                params![
                    run.id,
                    run.kind,
                    run.component_id,
                    run.started_at,
                    run.finished_at,
                    run.status,
                    run.command,
                    run.cwd,
                    run.homeboy_version,
                    run.git_sha,
                    run.rig_id,
                    metadata_json,
                ],
            )
        })
        .map(|inserted| inserted == 1)
    }

    pub fn upsert_imported_run(&self, run: &RunRecord) -> Result<()> {
        self.upsert_imported_run_with_terminal_guard(run, false, None, None)
    }

    /// Upsert an imported projection without allowing a stale in-flight writer
    /// to replace a settled observation.
    pub fn upsert_imported_run_preserving_terminal(&self, run: &RunRecord) -> Result<()> {
        self.upsert_imported_run_with_terminal_guard(run, true, None, None)
    }

    pub fn upsert_imported_run_with_mission(
        &self,
        run: &RunRecord,
        mission_id: &str,
        preserve_terminal: bool,
    ) -> Result<()> {
        validate_required("mission_id", mission_id)?;
        self.upsert_imported_run_with_terminal_guard(run, preserve_terminal, Some(mission_id), None)
    }

    pub fn upsert_imported_run_with_mission_and_resource_projection(
        &self,
        run: &RunRecord,
        mission_id: &str,
        projection: &ControlPlaneResourceProjection,
        preserve_terminal: bool,
    ) -> Result<()> {
        validate_required("mission_id", mission_id)?;
        self.upsert_imported_run_with_terminal_guard(
            run,
            preserve_terminal,
            Some(mission_id),
            Some(projection),
        )
    }

    /// Atomically replace a run projection and its domain-neutral action
    /// authority. This is the only write path lifecycle adapters may use once
    /// actions can target their resource.
    pub fn upsert_imported_run_with_resource_projection(
        &self,
        run: &RunRecord,
        projection: &ControlPlaneResourceProjection,
        preserve_terminal: bool,
    ) -> Result<()> {
        self.upsert_imported_run_with_terminal_guard(run, preserve_terminal, None, Some(projection))
    }

    fn upsert_imported_run_with_terminal_guard(
        &self,
        run: &RunRecord,
        preserve_terminal: bool,
        mission_id: Option<&str>,
        resource_projection: Option<&ControlPlaneResourceProjection>,
    ) -> Result<()> {
        self.upsert_imported_run_with_events(
            run,
            preserve_terminal,
            mission_id,
            resource_projection,
            &[],
        )
    }

    /// Commit one run projection, optional resource authority, and prepared
    /// canonical events on the same SQLite transaction. Event failure rolls
    /// back the run write.
    pub fn upsert_imported_run_with_events(
        &self,
        run: &RunRecord,
        preserve_terminal: bool,
        mission_id: Option<&str>,
        resource_projection: Option<&ControlPlaneResourceProjection>,
        events: &[PreparedControlPlaneEventAppend],
    ) -> Result<()> {
        self.upsert_imported_run_with_events_and_intents(
            run,
            preserve_terminal,
            mission_id,
            resource_projection,
            events,
            &[],
        )
    }

    /// Commit generic work intents in the same transaction as their source run.
    /// A daemon restart after this write can submit the pending job from the
    /// indexed outbox, without scanning terminal lifecycle records.
    pub fn upsert_imported_run_with_events_and_intents(
        &self,
        run: &RunRecord,
        preserve_terminal: bool,
        mission_id: Option<&str>,
        resource_projection: Option<&ControlPlaneResourceProjection>,
        events: &[PreparedControlPlaneEventAppend],
        intents: &[WorkIntent],
    ) -> Result<()> {
        self.upsert_imported_run_with_events_intents_and_revision(
            run,
            preserve_terminal,
            mission_id,
            resource_projection,
            events,
            intents,
            None,
        )
        .map(|_| ())
    }

    /// [`Self::upsert_imported_run_with_events_and_intents`] that also bumps,
    /// and optionally compares-and-swaps, a [`RunMetadataRevision`] inside the
    /// same statement as the row replacement.
    ///
    /// Returns whether the run row was applied. A refused update (terminal
    /// guard or revision mismatch) commits nothing: no row, events, or intents.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_imported_run_with_events_intents_and_revision(
        &self,
        run: &RunRecord,
        preserve_terminal: bool,
        mission_id: Option<&str>,
        resource_projection: Option<&ControlPlaneResourceProjection>,
        events: &[PreparedControlPlaneEventAppend],
        intents: &[WorkIntent],
        revision: Option<RunMetadataRevision<'_>>,
    ) -> Result<bool> {
        let _payload_guard = self.metadata_payload_lock(false)?;
        validate_required("run.id", &run.id)?;
        for intent in intents {
            intent.validate(&run.id)?;
        }
        let mut run = run.clone();
        if crate::notification_route::NotificationRoute::from_metadata(&run.metadata_json).is_none()
        {
            if let Some(existing) = self.get_run(&run.id)? {
                if let Some(route) = crate::notification_route::NotificationRoute::from_metadata(
                    &existing.metadata_json,
                ) {
                    route.insert_into_metadata(&mut run.metadata_json);
                }
            }
        }
        let metadata_json = self.serialize_with_payloads(&run.metadata_json)?;
        let bound_run = if events.is_empty() {
            None
        } else {
            Some(RunId::new(&run.id).map_err(|error| {
                Error::validation_invalid_argument(
                    "run.id",
                    error.to_string(),
                    Some(run.id.clone()),
                    None,
                )
            })?)
        };
        if !intents.is_empty() {
            // An accepted work intent must survive a power loss.
            self.sync_every_commit()?;
        }
        let mut captured = None;
        let mut applied = false;
        execute_with_retry(
            &self.connection,
            "upsert imported run with canonical events",
            || {
                captured = None;
                applied = false;
                let transaction = TimedWrite::observe(
                    self.connection.unchecked_transaction()?,
                    &self.connection,
                    "upsert run with canonical events",
                );
                let run_applied = apply_imported_run_in_tx(
                    &transaction,
                    &run,
                    &metadata_json,
                    preserve_terminal,
                    mission_id,
                    resource_projection,
                    revision,
                )?;
                applied = run_applied;
                if run_applied {
                    if let Some(bound_run) = bound_run.as_ref() {
                        for prepared in events {
                            if let Err(error) =
                                super::control_plane_events::append_control_plane_event_on(
                                    &transaction,
                                    bound_run,
                                    &prepared.request,
                                    &prepared.idempotency_digest,
                                    &prepared.request_digest,
                                )
                            {
                                captured = Some(error);
                                return match transaction.rollback() {
                                    Ok(()) => Ok(()),
                                    Err(rollback_error) => Err(rollback_error),
                                };
                            }
                        }
                    }
                    for intent in intents {
                        if let Err(error) =
                            super::work_intents::append_work_intent_on(&transaction, intent)
                        {
                            captured = Some(error);
                            return match transaction.rollback() {
                                Ok(()) => Ok(()),
                                Err(rollback_error) => Err(rollback_error),
                            };
                        }
                    }
                }
                transaction.commit()
            },
        )?;
        match captured {
            Some(error) => Err(error),
            None => Ok(applied),
        }
    }

    pub fn get_mission(&self, mission_id: &str) -> Result<Option<MissionRecord>> {
        validate_required("mission_id", mission_id)?;
        self.connection
            .query_row(
                &format!(
                    "SELECT id, created_at, updated_at, run_count FROM ({MISSIONS_SQL}) WHERE id = ?1"
                ),
                [mission_id],
                |row| {
                    Ok(MissionRecord {
                        id: row.get(0)?,
                        created_at: row.get(1)?,
                        updated_at: row.get(2)?,
                        run_count: row.get::<_, i64>(3)?.max(0) as u64,
                    })
                },
            )
            .optional()
            .map_err(|error| self.read_error("read control-plane mission", error))
    }

    pub fn get_run_mission(&self, run_id: &str) -> Result<Option<String>> {
        validate_required("run_id", run_id)?;
        self.connection
            .query_row(
                "SELECT mission_id FROM runs WHERE id = ?1",
                [run_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(|error| self.read_error("read control-plane run mission", error))
    }

    pub fn list_missions_page(
        &self,
        after: Option<&MissionCursor>,
        limit: usize,
    ) -> Result<MissionPage> {
        let limit = limit.clamp(1, MAX_RUN_PAGE_LIMIT as usize);
        let probe = i64::try_from(limit + 1).expect("bounded mission page");
        let mut statement = self
            .connection
            .prepare(&format!(
                "SELECT id, created_at, updated_at, run_count FROM ({MISSIONS_SQL}) \
                 WHERE (?1 IS NULL OR created_at < ?1 OR (created_at = ?1 AND id < ?2)) \
                 ORDER BY created_at DESC, id DESC LIMIT ?3"
            ))
            .map_err(sqlite_error("prepare control-plane mission page"))?;
        let started_at = after.map(|cursor| cursor.created_at.as_str());
        let id = after.map(|cursor| cursor.id.as_str());
        let rows = statement
            .query_map(params![started_at, id, probe], |row| {
                Ok(MissionRecord {
                    id: row.get(0)?,
                    created_at: row.get(1)?,
                    updated_at: row.get(2)?,
                    run_count: row.get::<_, i64>(3)?.max(0) as u64,
                })
            })
            .map_err(sqlite_error("list control-plane missions"))?;
        let mut missions = collect_rows(rows, "collect control-plane missions")?;
        let truncated = missions.len() > limit;
        if truncated {
            missions.truncate(limit);
        }
        let next_cursor = truncated.then(|| {
            let last = missions.last().expect("nonempty truncated mission page");
            MissionCursor {
                created_at: last.created_at.clone(),
                id: last.id.clone(),
            }
        });
        Ok(MissionPage {
            missions,
            truncated,
            next_cursor,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::with_isolated_home;

    fn scoped_run(id: &str, caller: &str, state: &str, repo: Option<&str>) -> RunRecord {
        let mut run = imported_run(
            id,
            if state == "running" || state == "queued" {
                "running"
            } else {
                "pass"
            },
        );
        run.metadata_json = serde_json::json!({ "agent_task_run": {
            "state": state,
            "cook_workspace_binding": {
                "caller_workspace": repo.map(|repo| serde_json::json!({ "repository": repo, "working_directory": format!("/fixtures/{repo}") })),
                "caller_checkout_pending": repo.is_none(),
            },
            "controller_record": { "client": { "caller_context": caller } }
        }});
        run
    }

    #[test]
    fn active_scope_is_indexed_reopens_and_expires_terminal_owners() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            for number in 0..1000 {
                store
                    .upsert_imported_run(&scoped_run(
                        &format!("history-{number}"),
                        "other-caller",
                        "succeeded",
                        Some("old"),
                    ))
                    .unwrap();
            }
            store
                .upsert_imported_run(&scoped_run("task-A", "caller", "running", Some("repo-A")))
                .unwrap();
            let scope = store.active_task_scope("caller").unwrap();
            assert_eq!(scope["workspaces"][0]["repository"], "repo-A");
            assert_eq!(scope["workspaces"].as_array().unwrap().len(), 1);
            let mut explain = store
                .connection
                .prepare(&format!("EXPLAIN QUERY PLAN {ACTIVE_TASK_SCOPE_QUERY}"))
                .unwrap();
            let details = explain
                .query_map(params!["caller"], |row| row.get::<_, String>(3))
                .unwrap()
                .map(|row| row.unwrap())
                .collect::<Vec<_>>();
            assert!(
                details.iter().any(|detail| detail.contains("SEARCH")
                    && detail.contains("idx_runs_status_started_at_desc")),
                "{details:?}"
            );
            store
                .upsert_imported_run(&scoped_run("task-B", "caller", "running", Some("repo-B")))
                .unwrap();
            assert_eq!(
                store.active_task_scope("caller").unwrap()["workspaces"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
            store
                .upsert_imported_run(&scoped_run("task-A", "caller", "succeeded", Some("repo-A")))
                .unwrap();
            let reopened = ObservationStore::open_readonly().unwrap();
            let scope = reopened.active_task_scope("caller").unwrap();
            assert_eq!(scope["workspaces"].as_array().unwrap().len(), 1);
            assert_eq!(scope["workspaces"][0]["repository"], "repo-B");
            assert!(reopened.active_task_scope("missing").unwrap()["workspaces"]
                .as_array()
                .unwrap()
                .is_empty());
        });
    }

    fn record_terminal_history(store: &ObservationStore, from: usize, to: usize) {
        for number in from..to {
            let mut run = scoped_run(
                &format!("history-{number}"),
                "caller",
                "succeeded",
                Some("old"),
            );
            run.metadata_json["agent_task_run"]["detached_handoff"]["unmaterialized"] =
                serde_json::json!({ "binding": {} });
            store.upsert_imported_run(&run).unwrap();
        }
    }

    #[test]
    fn idle_orchestration_queries_do_not_walk_terminal_history() {
        with_isolated_home(|_| {
            use rusqlite::StatementStatus;

            let store = ObservationStore::open_initialized().unwrap();
            record_terminal_history(&store, 0, 100);
            // An existing v32 store is readable before daemon startup installs
            // the index; installing it must not change the candidate set.
            let pending = AgentTaskOrchestrationCandidates {
                continuation_states: &["pending"],
                ..Default::default()
            };
            let active = AgentTaskOrchestrationCandidates {
                running: true,
                continuation_states: &["pending", "claimed"],
                active_promotion: true,
            };
            let ids = |select| {
                store
                    .list_agent_task_orchestration_candidates(select, 1000)
                    .unwrap()
                    .into_iter()
                    .map(|run| run.id)
                    .collect::<Vec<_>>()
            };
            assert!(ids(&pending).is_empty());
            ObservationStore::prepare_orchestration_work_index(&store.path).unwrap();

            let measure = || {
                let sql = agent_task_orchestration_candidates_query(true);
                let mut statement = store.connection.prepare(&sql).unwrap();
                [
                    ("[\"pending\"]", false),
                    ("[\"pending\",\"claimed\"]", true),
                ]
                .map(|(states, live)| {
                    assert!(statement
                        .query(params![states, live, live, 1000])
                        .unwrap()
                        .next()
                        .unwrap()
                        .is_none());
                    statement.reset_status(StatementStatus::VmStep)
                })
            };
            let small = measure();
            store
                .connection
                .execute_batch(
                    "WITH RECURSIVE history(n) AS (
                     VALUES (100) UNION ALL SELECT n + 1 FROM history WHERE n < 9999
                 )
                 INSERT INTO runs(id, kind, started_at, finished_at, status, metadata_json)
                 SELECT 'history-' || n, 'agent-task', 'old', 'old', 'pass',
                        '{\"agent_task_run\":{\"state\":\"succeeded\"}}' FROM history;",
                )
                .unwrap();
            assert_eq!(
                small,
                measure(),
                "idle sweeps must not read settled history"
            );

            let mut run = scoped_run("pending", "caller", "succeeded", None);
            run.metadata_json["agent_task_run"]["cook_continuation"] =
                serde_json::json!({"work": {"state": "pending"}});
            store.upsert_imported_run(&run).unwrap();
            assert_eq!(ids(&pending), ["pending"]);
            run.metadata_json["agent_task_run"]["cook_continuation"]["work"]["state"] =
                serde_json::json!("claimed");
            store.upsert_imported_run(&run).unwrap();
            assert!(ids(&pending).is_empty());
            assert_eq!(ids(&active), ["pending"]);
            run.metadata_json["agent_task_run"]["cook_continuation"]["work"]["state"] =
                serde_json::json!("completed");
            store.upsert_imported_run(&run).unwrap();
            assert_eq!(measure(), small, "settled continuations leave the index");
        });
    }

    #[test]
    fn orchestration_index_upgrade_selects_typed_active_promotions() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            store
                .connection
                .execute_batch(
                    "CREATE INDEX idx_agent_task_orchestration_work ON runs (kind, started_at DESC, id DESC) \
                     WHERE kind = 'agent-task' AND json_type(metadata_json, \
                     '$.agent_task_run.metadata.promotion_progress.active') = 'true'",
                )
                .unwrap();
            let mut run = scoped_run("promotion", "caller", "succeeded", None);
            run.metadata_json["agent_task_run"]["promotion_progress"] =
                serde_json::json!({"active": true});
            store.upsert_imported_run(&run).unwrap();
            let select = AgentTaskOrchestrationCandidates {
                active_promotion: true,
                ..Default::default()
            };
            let ids = || {
                store
                    .list_agent_task_orchestration_candidates(&select, 10)
                    .unwrap()
                    .into_iter()
                    .map(|run| run.id)
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(), ["promotion"]);
            ObservationStore::prepare_orchestration_work_index(&store.path).unwrap();
            assert_eq!(ids(), ["promotion"]);
            run.metadata_json["agent_task_run"]["promotion_progress"]["active"] =
                serde_json::json!(false);
            store.upsert_imported_run(&run).unwrap();
            assert!(ids().is_empty());
        });
    }

    /// Statements run on a periodic or supervision hot path (#17760): the
    /// daemon lifetime monitor, work-intent delivery and reconciliation passes,
    /// and the per-run durable reads run-plan and Cook supervision poll.
    /// `(name, sql, parameters, live index the plan must use)`.
    fn hot_path_statements() -> Vec<(
        &'static str,
        &'static str,
        Vec<rusqlite::types::Value>,
        &'static str,
    )> {
        use super::super::{control_plane_actions, control_plane_events, work_intents};
        use rusqlite::types::Value::{Integer, Null, Text};
        let text = |value: &str| Text(value.to_string());
        vec![
            (
                "pending Cook admission",
                PENDING_UNMATERIALIZED_COOK_ADMISSION_QUERY,
                vec![],
                "idx_runs_status_started_at_desc",
            ),
            (
                "running runs",
                ACTIVE_RUNS_QUERY,
                vec![text("running"), Integer(1000)],
                "idx_runs_status_started_at_desc",
            ),
            (
                "run by id",
                GET_RUN_QUERY,
                vec![text("task-live")],
                "sqlite_autoindex_runs_1",
            ),
            (
                "resource by alias",
                control_plane_actions::RESOURCE_PROJECTION_QUERY,
                vec![text("agent_task_run"), text("cook-live")],
                "sqlite_autoindex_control_plane_resources_1",
            ),
            (
                "resource by id",
                control_plane_actions::RESOURCE_PROJECTION_QUERY,
                vec![text("agent_task_run"), text("task-live")],
                "sqlite_autoindex_control_plane_resources_1",
            ),
            (
                "resource aliases",
                control_plane_actions::RESOURCE_ALIASES_QUERY,
                vec![text("agent_task_run"), text("task-live")],
                "idx_control_plane_resource_aliases_target",
            ),
            (
                "next event sequence",
                control_plane_events::NEXT_EVENT_SEQUENCE_QUERY,
                vec![text("task-live")],
                "idx_control_plane_event_appends_run_sequence",
            ),
            (
                "next work intent",
                work_intents::NEXT_PENDING_WORK_INTENT_QUERY,
                vec![Integer(i64::MAX)],
                "idx_control_plane_work_intents_pending",
            ),
            (
                "active daemon jobs",
                crate::api_jobs::ACTIVE_JOBS_QUERY,
                vec![],
                "daemon_jobs_active",
            ),
            (
                "pending step deliveries",
                crate::api_jobs::PENDING_STEP_DELIVERY_COUNT_QUERY,
                vec![Null],
                "step_terminal_deliveries_pending",
            ),
        ]
    }

    /// Terminal history in every table a hot-path statement reads: finished
    /// agent-task runs with their resource, alias and events, submitted work
    /// intents, terminal daemon jobs and delivered step terminals.
    fn seed_hot_path_history(store: &ObservationStore, from: usize, to: usize) {
        record_terminal_history(store, from, to);
        for number in from..to {
            let id = format!("history-{number}");
            store
                .connection
                .execute_batch(&format!(
                    "INSERT INTO control_plane_resources(resource_type, resource_id, version, state) VALUES ('agent_task_run', '{id}', '1', 'succeeded');
                     INSERT INTO control_plane_resource_aliases(resource_type, alias, resource_id) VALUES ('agent_task_run', 'cook-{id}', '{id}');
                     INSERT INTO control_plane_event_appends(run_id, idempotency_digest, request_digest, event_id, sequence, created_at) VALUES ('{id}', printf('%064d', 1), printf('%064d', 1), '{id}:1', 1, 'old');
                     INSERT INTO control_plane_work_intents(id, run_id, kind, version, payload_json, state, created_at) VALUES ('intent-{id}', '{id}', 'test', 1, '{{}}', 'submitted', 'old');
                     INSERT INTO daemon_jobs(job_id, status, active, created_at_ms, updated_at_ms, body) VALUES ('{id}', 'succeeded', 0, 0, 0, '{{}}');
                     INSERT INTO step_terminal_deliveries(job_id, payload, receipt) VALUES ('{id}', '{{}}', '{{}}');"
                ))
                .unwrap();
        }
    }

    /// Every hot-path statement reads cost proportional to live work: its plan
    /// uses a live-row or per-run index with no full scan, and 10x terminal
    /// history leaves its VM steps unchanged (#17760, #17673).
    #[test]
    fn hot_path_statement_cost_does_not_grow_with_history() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            store
                .upsert_imported_run(&scoped_run("task-live", "caller", "running", Some("repo")))
                .unwrap();
            store
                .connection
                .execute_batch(
                    "INSERT INTO control_plane_resources(resource_type, resource_id, version, state) VALUES ('agent_task_run', 'task-live', '1', 'running');
                     INSERT INTO control_plane_resource_aliases(resource_type, alias, resource_id) VALUES ('agent_task_run', 'cook-live', 'task-live');
                     INSERT INTO control_plane_event_appends(run_id, idempotency_digest, request_digest, event_id, sequence, created_at) VALUES ('task-live', printf('%064d', 1), printf('%064d', 1), 'task-live:1', 1, 'now');
                     INSERT INTO control_plane_work_intents(id, run_id, kind, version, payload_json, created_at) VALUES ('intent-live', 'task-live', 'test', 1, '{}', 'now');
                     INSERT INTO daemon_jobs(job_id, status, active, created_at_ms, updated_at_ms, body) VALUES ('job-live', 'running', 1, 0, 0, '{}');
                     INSERT INTO step_terminal_deliveries(job_id, payload) VALUES ('job-live', '{}');",
                )
                .unwrap();
            let measure = |store: &ObservationStore| {
                hot_path_statements()
                    .into_iter()
                    .map(|(name, sql, parameters, _)| {
                        let mut statement = store.connection.prepare(sql).unwrap();
                        let rows = statement
                            .query_map(rusqlite::params_from_iter(parameters), |_| Ok(()))
                            .unwrap()
                            .count();
                        assert!(rows > 0, "{name} must find the live row");
                        (
                            name,
                            statement.get_status(rusqlite::StatementStatus::VmStep),
                        )
                    })
                    .collect::<Vec<_>>()
            };

            seed_hot_path_history(&store, 0, 100);
            let small = measure(&store);
            seed_hot_path_history(&store, 100, 1000);
            let large = measure(&store);
            assert_eq!(
                small, large,
                "10x terminal history must not change any hot-path statement's VM steps"
            );
            // Terminal admissions are history, not pending work (#17673).
            assert!(!store.has_pending_unmaterialized_cook_admission().unwrap());
            let mut live = scoped_run("task-live", "caller", "running", Some("repo"));
            live.metadata_json["agent_task_run"]["detached_handoff"]["unmaterialized"] =
                serde_json::json!({ "binding": {} });
            store.upsert_imported_run(&live).unwrap();
            assert!(store.has_pending_unmaterialized_cook_admission().unwrap());

            for (name, sql, parameters, index) in hot_path_statements() {
                let plan = store
                    .connection
                    .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                    .unwrap()
                    .query_map(rusqlite::params_from_iter(parameters), |row| {
                        row.get::<_, String>(3)
                    })
                    .unwrap()
                    .map(|row| row.unwrap())
                    .collect::<Vec<_>>();
                // Only a partial index of live rows may be walked whole.
                let full_scan = |detail: &String| {
                    detail.starts_with("SCAN ")
                        && detail != "SCAN CONSTANT ROW"
                        && !detail.contains(index)
                };
                assert!(
                    !plan.iter().any(full_scan),
                    "{name} must not scan a table: {plan:?}"
                );
                assert!(
                    plan.iter().any(|detail| detail.contains(index)),
                    "{name} must use {index}: {plan:?}"
                );
            }
        });
    }

    #[test]
    fn active_scope_excludes_unscoped_maintenance_before_the_owner_bound() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            for number in 0..100 {
                let mut maintenance =
                    scoped_run(&format!("maintenance-{number}"), "caller", "queued", None);
                maintenance.metadata_json["agent_task_run"]
                    .as_object_mut()
                    .unwrap()
                    .remove("cook_workspace_binding");
                store.upsert_imported_run(&maintenance).unwrap();
            }
            store
                .upsert_imported_run(&scoped_run("owner", "caller", "running", Some("repo")))
                .unwrap();
            let scope = store.active_task_scope("caller").unwrap();
            assert_eq!(scope["pending_run_ids"], serde_json::json!([]));
            assert_eq!(
                scope["workspaces"][0]["run_ids"],
                serde_json::json!(["owner"])
            );
            store
                .upsert_imported_run(&scoped_run("pending-cook", "caller", "queued", None))
                .unwrap();
            assert_eq!(
                store.active_task_scope("caller").unwrap()["pending_run_ids"],
                serde_json::json!(["pending-cook"])
            );
        });
    }

    #[test]
    fn active_scope_resolves_sealed_workspace_or_reports_pending() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            let cases = [
                (
                    "admitted-bound",
                    Some(
                        serde_json::json!({"repository": "repo-bound", "working_directory": "/fixtures/repo-bound"}),
                    ),
                ),
                ("admitted-unbound", None),
            ];
            for (id, workspace) in cases {
                // A detached admission can be pending without a checkout.
                let mut run = scoped_run(id, "caller", "queued", None);
                run.metadata_json["agent_task_run"]["detached_handoff"]["unmaterialized"] =
                    serde_json::json!({});
                run.metadata_json["agent_task_run"]["cook_workspace_binding"]["caller_workspace"] =
                    serde_json::json!(workspace);
                store.upsert_imported_run(&run).unwrap();
            }

            let scope = store.active_task_scope("caller").unwrap();
            assert_eq!(scope["workspaces"].as_array().unwrap().len(), 1);
            assert_eq!(scope["workspaces"][0]["repository"], "repo-bound");
            assert_eq!(
                scope["workspaces"][0]["working_directory"],
                "/fixtures/repo-bound"
            );
            assert_eq!(
                scope["workspaces"][0]["run_ids"],
                serde_json::json!(["admitted-bound"])
            );
            assert_eq!(
                scope["pending_run_ids"],
                serde_json::json!(["admitted-unbound"])
            );
        });
    }

    #[test]
    fn active_scope_reports_pending_and_never_silently_truncates() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            store
                .upsert_imported_run(&scoped_run("pending", "caller", "queued", None))
                .unwrap();
            assert_eq!(
                store.active_task_scope("caller").unwrap()["pending_run_ids"],
                serde_json::json!(["pending"])
            );
            for number in 0..33 {
                store
                    .upsert_imported_run(&scoped_run(
                        &format!("active-{number}"),
                        "crowded",
                        "running",
                        Some("repo"),
                    ))
                    .unwrap();
            }
            assert!(store.active_task_scope("crowded").is_err());
        });
    }

    #[test]
    fn progress_patch_preserves_owner_and_context_for_interrupted_run_detection() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("runner_refresh_homeboy")
                        .metadata(serde_json::json!({
                            "progress": { "phase": "refresh" },
                            "evidence": { "job_id": "runner-job" }
                        }))
                        .build(),
                )
                .expect("admit run");
            let mut metadata = run.metadata_json;
            // Persist an exited owner, as an interrupted foreground refresh leaves.
            metadata["homeboy_run_owner"]["pid"] = serde_json::json!(u32::MAX);
            store
                .update_run_metadata(&run.id, metadata.clone())
                .expect("record interrupted owner");
            let updated = store
                .patch_running_run_metadata(
                    &run.id,
                    serde_json::json!({ "progress": { "heartbeat": true } }),
                )
                .expect("heartbeat patch")
                .expect("active run");
            assert_eq!(
                updated.metadata_json["homeboy_run_owner"],
                metadata["homeboy_run_owner"]
            );
            assert_eq!(updated.metadata_json["evidence"], metadata["evidence"]);
            assert_eq!(updated.metadata_json["progress"]["phase"], "refresh");
            assert_eq!(updated.metadata_json["progress"]["heartbeat"], true);
            assert_eq!(
                crate::observation::running_status_note(&updated).as_deref(),
                Some(
                    "owner process is not running; run may be stale; run `homeboy runs reconcile`"
                )
            );
        });
    }

    #[test]
    fn progress_patch_cannot_overwrite_a_terminal_winner() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("runner_refresh_homeboy").build(),
                )
                .expect("admit run");
            let terminal = store
                .finish_running_run(
                    &run.id,
                    RunStatus::Error,
                    Some(serde_json::json!({
                        "error": "fetch deadline exceeded"
                    })),
                )
                .expect("finish run")
                .expect("terminal winner");
            assert!(store
                .patch_running_run_metadata(
                    &run.id,
                    serde_json::json!({
                        "progress": { "state": "running" }
                    })
                )
                .expect("late heartbeat")
                .is_none());
            assert_eq!(store.get_run(&run.id).unwrap().unwrap(), terminal);
        });
    }

    fn imported_run(id: &str, status: &str) -> RunRecord {
        RunRecord {
            id: id.to_string(),
            kind: "agent-task".to_string(),
            component_id: Some("lab_offload_detached_handoff".to_string()),
            started_at: "2026-10-04T13:05:28Z".to_string(),
            finished_at: (status != "running").then(|| "2026-10-04T13:18:23Z".to_string()),
            status: status.to_string(),
            command: Some("homeboy agent-task".to_string()),
            cwd: None,
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: serde_json::json!({}),
        }
    }

    #[test]
    fn restart_run_with_id_replaces_an_earlier_attempt_of_the_same_kind_only() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let first = store
                .restart_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("fuzz")
                        .component_id("component-a")
                        .command("homeboy workload run --kind fuzz component-a --run-id stable")
                        .metadata(serde_json::json!({ "attempt": 1 }))
                        .build(),
                    "stable".to_string(),
                )
                .expect("first attempt");
            assert_eq!(first.status, "running");
            store
                .finish_run("stable", RunStatus::Fail, None)
                .expect("finish first attempt");
            store
                .record_findings(&[NewFindingRecord {
                    run_id: "stable".to_string(),
                    tool: "fuzz".to_string(),
                    rule: None,
                    file: None,
                    line: None,
                    severity: Some("high".to_string()),
                    fingerprint: Some("first".to_string()),
                    message: "first attempt finding".to_string(),
                    fixable: None,
                    metadata_json: serde_json::json!({}),
                }])
                .expect("first attempt finding");

            let second = store
                .restart_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("fuzz")
                        .component_id("component-a")
                        .command(
                            "homeboy workload run --kind fuzz component-a --run-id stable --seed 2",
                        )
                        .metadata(serde_json::json!({ "attempt": 2 }))
                        .build(),
                    "stable".to_string(),
                )
                .expect("second attempt");
            assert_eq!(second.status, "running");
            assert!(second.finished_at.is_none());
            assert_eq!(second.metadata_json["attempt"], 2);
            assert!(second
                .command
                .as_deref()
                .is_some_and(|command| command.contains("--seed 2")));
            assert!(store
                .list_findings(FindingListFilter {
                    run_id: Some("stable".to_string()),
                    ..FindingListFilter::default()
                })
                .expect("findings")
                .is_empty());

            store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("bench").build(),
                    "foreign".to_string(),
                )
                .expect("foreign run");
            let error = store
                .restart_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("fuzz").build(),
                    "foreign".to_string(),
                )
                .expect_err("a run id of another kind is never taken over");
            assert_eq!(error.details["field"], "run_id");
            assert_eq!(
                store.get_run("foreign").expect("read").expect("row").kind,
                "bench"
            );
        });
    }

    #[test]
    fn detached_handoff_requires_acknowledgement_or_persists_terminal_error() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("review")
                        .metadata(serde_json::json!({}))
                        .build(),
                    "handoff-review".to_string(),
                )
                .expect("running review");

            store
                .begin_running_run_handoff(
                    "handoff-review",
                    42_424,
                    chrono::Utc::now() + chrono::Duration::seconds(1),
                )
                .expect("begin handoff")
                .expect("running handoff");
            let accepted = store
                .accept_running_run_handoff("handoff-review", 42_424)
                .expect("accept handoff")
                .expect("accepted handoff");
            assert_eq!(
                accepted.metadata_json["homeboy_ownership_handoff"]["state"],
                "accepted"
            );
            assert!(store
                .fail_running_run_handoff("handoff-review", 42_424, "late failure")
                .expect("late failure")
                .is_none());

            store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("review")
                        .metadata(serde_json::json!({}))
                        .build(),
                    "expired-handoff-review".to_string(),
                )
                .expect("second running review");
            store
                .begin_running_run_handoff(
                    "expired-handoff-review",
                    42_425,
                    chrono::Utc::now() - chrono::Duration::seconds(1),
                )
                .expect("begin expired handoff");
            assert!(store
                .accept_running_run_handoff("expired-handoff-review", 42_425)
                .expect("expired handoff cannot be accepted")
                .is_none());
            let failed = store
                .expire_running_run_handoff("expired-handoff-review")
                .expect("expire handoff")
                .expect("terminal handoff");
            assert_eq!(failed.status, RunStatus::Error.as_str());
            assert_eq!(
                failed.metadata_json["homeboy_ownership_handoff"]["state"],
                "failed"
            );
        });
    }

    #[test]
    fn handoff_renewal_fences_an_expiry_snapshot_with_the_same_worker_pid() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("review")
                        .metadata(serde_json::json!({}))
                        .build(),
                    "renewed-handoff-review".to_string(),
                )
                .expect("running review");
            let expired_deadline = chrono::Utc::now() - chrono::Duration::seconds(1);
            store
                .begin_running_run_handoff(&run.id, 42_426, expired_deadline)
                .expect("begin expired handoff");

            // A launcher retry can renew the same worker PID between an expiry
            // reader's snapshot and its terminal write.
            store
                .begin_running_run_handoff(
                    &run.id,
                    42_426,
                    chrono::Utc::now() + chrono::Duration::minutes(1),
                )
                .expect("renew handoff");
            assert!(store
                .fail_expired_running_run_handoff(
                    &run.id,
                    42_426,
                    expired_deadline.timestamp_millis(),
                )
                .expect("expire stale handoff snapshot")
                .is_none());
            let current = store.get_run(&run.id).expect("read run").expect("run");
            assert_eq!(current.status, RunStatus::Running.as_str());
            assert_eq!(
                current.metadata_json["homeboy_ownership_handoff"]["state"],
                "transferring"
            );
        });
    }

    #[test]
    fn terminal_row_guard_yields_only_to_a_live_typed_agent_task_owner() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let row = |id: &str, status: &str, metadata: serde_json::Value| RunRecord {
                id: id.to_string(),
                kind: "agent-task".to_string(),
                component_id: None,
                started_at: "2026-10-15T12:41:03Z".to_string(),
                finished_at: (status != "running").then(|| "2026-10-15T13:11:41Z".to_string()),
                status: status.to_string(),
                command: None,
                cwd: None,
                homeboy_version: None,
                git_sha: None,
                rig_id: None,
                metadata_json: metadata,
            };
            let live = serde_json::json!({ "agent_task_run": { "state": "running" } });
            let cases = [
                // A foreign stale stamp over a live typed record (#15978).
                ("foreign-stale", "stale", live.clone(), "running"),
                // A row the lifecycle itself finished stays finished.
                (
                    "lifecycle-terminal",
                    "pass",
                    serde_json::json!({ "agent_task_run": { "state": "succeeded" } }),
                    "pass",
                ),
                // Rows without a typed record keep the plain guard.
                ("untyped-stale", "stale", serde_json::json!({}), "stale"),
            ];
            for (id, stored, metadata, expected) in cases {
                store
                    .upsert_imported_run(&row(id, stored, metadata))
                    .expect("seed");
                store
                    .upsert_imported_run_preserving_terminal(&row(id, "running", live.clone()))
                    .expect("guarded write");
                let current = store.get_run(id).expect("read").expect("row");
                assert_eq!(current.status, expected, "{id}");
            }
        });
    }

    #[test]
    fn handoff_metadata_fences_stale_reconciliation_terminal_writes() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("review")
                        .metadata(serde_json::json!({ "homeboy_run_owner": { "pid": u32::MAX } }))
                        .build(),
                    "handoff-fenced-reconcile".to_string(),
                )
                .expect("running review");
            let snapshot = run.metadata_json.clone();
            store
                .begin_running_run_handoff(
                    &run.id,
                    42_427,
                    chrono::Utc::now() + chrono::Duration::minutes(1),
                )
                .expect("begin handoff");

            assert!(store
                .finish_running_run_if_metadata(
                    &run.id,
                    RunStatus::Stale,
                    serde_json::json!({ "homeboy_reconciled": { "reason": "owner_process_not_running" } }),
                    &snapshot,
                )
                .expect("fenced finish")
                .is_none());
            let current = store.get_run(&run.id).expect("read run").expect("run");
            assert_eq!(current.status, RunStatus::Running.as_str());
            assert_eq!(
                current.metadata_json["homeboy_ownership_handoff"]["state"],
                "transferring"
            );
        });
    }

    #[test]
    fn converted_legacy_store_reclaims_only_a_bounded_page_batch() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let pragma = |store: &ObservationStore, name: &str| -> i64 {
                store
                    .connection
                    .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
                    .unwrap()
            };
            assert_eq!(
                pragma(&store, "auto_vacuum"),
                2,
                "new stores are incremental"
            );
            store
                .connection
                .execute_batch("PRAGMA auto_vacuum = NONE; VACUUM;")
                .unwrap();
            drop(store);

            let mut store = ObservationStore::open_initialized().expect("legacy store");
            assert_eq!(
                pragma(&store, "auto_vacuum"),
                0,
                "normal opens do not convert"
            );
            assert!(store.compact_store().unwrap());
            let mut wal = store.path.clone().into_os_string();
            wal.push("-wal");
            assert_eq!(
                std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0),
                0,
                "conversion returns the VACUUM's WAL space"
            );
            assert!(!store.compact_store().unwrap());
            assert_eq!(pragma(&store, "auto_vacuum"), 2);
            let padding = "x".repeat(64 * 1024);
            let ids: Vec<String> = (0..32).map(|index| format!("retained-{index}")).collect();
            for id in &ids {
                store
                    .upsert_imported_run(&RunRecord {
                        id: id.clone(),
                        kind: "test".to_string(),
                        started_at: "2026-01-01T00:00:00Z".to_string(),
                        finished_at: Some("2026-01-01T00:01:00Z".to_string()),
                        status: "pass".to_string(),
                        metadata_json: serde_json::json!({ "padding": padding }),
                        ..Default::default()
                    })
                    .expect("seed run");
                // Seed legacy inline bytes rather than today's external references.
                store
                    .connection
                    .execute(
                        "UPDATE runs SET metadata_json = ?1 WHERE id = ?2",
                        params![serde_json::json!({"padding": padding}).to_string(), id],
                    )
                    .unwrap();
            }
            let before = pragma(&store, "page_count");
            store.delete_terminal_runs(&ids).expect("retention");
            let reclaimed = before - pragma(&store, "page_count");
            assert!(
                (1..=32).contains(&reclaimed),
                "bounded incremental reclaim: {reclaimed}"
            );
            let free = pragma(&store, "freelist_count");
            assert!(free > 32, "later passes reclaim the remainder");
            crate::observation::runs_service::retain_terminal_runs(
                crate::observation::runs_service::TerminalRunRetentionOptions {
                    apply: true,
                    age_policy: crate::observation::TerminalRunAgePolicy::configured(30),
                    limit: 100,
                    cursor: None,
                    deadline: None,
                },
                |_| {},
            )
            .expect("reclaim even with no rows to delete");
            assert!((1..=32).contains(&(free - pragma(&store, "freelist_count"))));
            assert!(!store.compact_store().unwrap(), "already incremental");
            assert_eq!(pragma(&store, "freelist_count"), 0);
        });
    }

    #[test]
    fn mission_index_is_transactional_forward_only_and_keyset_paginated() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = |id: &str, started_at: &str| RunRecord {
                id: id.to_string(),
                kind: "agent-task".to_string(),
                started_at: started_at.to_string(),
                status: "queued".to_string(),
                metadata_json: serde_json::json!({}),
                ..Default::default()
            };
            store
                .upsert_imported_run_with_mission(
                    &run("run-old", "2026-01-01T00:00:00Z"),
                    "mission-old",
                    false,
                )
                .expect("old mission");
            store
                .upsert_imported_run_with_mission(
                    &run("run-new", "2026-01-02T00:00:00Z"),
                    "mission-new",
                    false,
                )
                .expect("new mission");

            let first = store.list_missions_page(None, 1).expect("first page");
            assert_eq!(first.missions[0].id, "mission-new");
            assert!(first.truncated);
            store
                .upsert_imported_run_with_mission(
                    &run("run-late-old", "2025-12-01T00:00:00Z"),
                    "mission-new",
                    false,
                )
                .expect("late older run preserves the mission page key");
            let second = store
                .list_missions_page(first.next_cursor.as_ref(), 1)
                .expect("second page");
            assert_eq!(second.missions[0].id, "mission-old");
            assert!(!second.truncated);
            assert_eq!(
                store
                    .get_mission("mission-new")
                    .expect("mission")
                    .expect("indexed mission")
                    .run_count,
                2
            );
            let mission_runs = store
                .list_mission_runs_page("mission-new", None, 1)
                .expect("first mission run page");
            assert_eq!(mission_runs.runs[0].id, "run-new");
            assert!(mission_runs.truncated);
            let remaining = store
                .list_mission_runs_page("mission-new", mission_runs.next_cursor.as_ref(), 1)
                .expect("second mission run page");
            assert_eq!(remaining.runs[0].id, "run-late-old");
            assert!(!remaining.truncated);

            let mut conflicting = run("run-new", "2026-01-02T00:00:00Z");
            conflicting.status = "failed".to_string();
            store
                .upsert_imported_run_with_mission(&conflicting, "mission-other", false)
                .expect_err("run cannot move missions");
            assert_eq!(
                store
                    .get_run("run-new")
                    .expect("run")
                    .expect("persisted run")
                    .status,
                "queued"
            );
            assert!(store
                .get_mission("mission-other")
                .expect("mission lookup")
                .is_none());
        });
    }

    #[test]
    fn run_admission_atomically_binds_canonical_mission() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run_with_id_in_mission(
                    crate::observation::NewRunRecordBuilder::new("release")
                        .component_id("homeboy")
                        .build(),
                    "release-run-13697".to_string(),
                    "release-mission-13697",
                )
                .expect("start mission run");
            store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("unrelated").build(),
                    "unrelated-observation".to_string(),
                )
                .expect("start unrelated observation");

            assert_eq!(run.id, "release-run-13697");
            assert_eq!(
                store
                    .get_mission("release-mission-13697")
                    .expect("mission")
                    .expect("bound mission")
                    .run_count,
                1
            );
            assert_eq!(
                store
                    .list_mission_runs_page("release-mission-13697", None, 10)
                    .expect("mission runs")
                    .runs[0]
                    .id,
                run.id
            );
            let page = store
                .list_control_plane_runs_page(None, 10)
                .expect("canonical runs");
            assert_eq!(page.runs.len(), 1);
            assert_eq!(page.runs[0].id, "release-run-13697");

            // An agent-task run with no mission is still a control-plane run.
            store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("agent-task").build(),
                    "unbound-agent-task".to_string(),
                )
                .expect("start unbound agent-task run");
            let ids = store
                .list_control_plane_runs_page(None, 10)
                .expect("canonical runs")
                .runs
                .into_iter()
                .map(|run| run.id)
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(
                ids,
                ["release-run-13697", "unbound-agent-task"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            );
        });
    }

    #[test]
    fn lifecycle_runner_job_identity_can_be_claimed_as_a_recovery_source() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run_id = "lifecycle-runner-source";
            store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("agent-task")
                        .metadata(serde_json::json!({
                            "agent_task_run": {
                                "runner_binding": { "runner_id": "lab", "job_id": "daemon-job" }
                            }
                        }))
                        .build(),
                    run_id.to_string(),
                )
                .expect("lifecycle observation run");

            assert!(store
                .claim_running_runner_exec_recovery_source(
                    run_id,
                    "foreground",
                    "token",
                    "daemon-job",
                )
                .expect("claim lifecycle source"));
            assert!(store
                .fail_running_runner_exec_recovery_source(
                    run_id,
                    "token",
                    "daemon-job",
                    serde_json::json!({ "terminal": "fixture" }),
                )
                .expect("terminalize lifecycle source"));
        });
    }

    #[test]
    fn generic_runner_exec_binding_and_foreground_claim_are_one_update() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run_id = "generic-runner-exec-source";
            store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("runner_execution")
                        .metadata(serde_json::json!({
                            "kind": "runner_exec",
                            "runner_exec_artifact_declarations": {
                                "artifact_dirs": ["output"]
                            }
                        }))
                        .build(),
                    run_id.to_string(),
                )
                .expect("generic runner exec run");

            assert!(store
                .bind_and_claim_running_runner_exec_source(
                    run_id,
                    "foreground-runner-exec",
                    "source-token",
                    "daemon-job",
                )
                .expect("bind and claim source"));

            let run = store
                .get_run(run_id)
                .expect("read run")
                .expect("persisted run");
            assert_eq!(run.metadata_json["runner_job_id"], "daemon-job");
            assert_eq!(
                run.metadata_json["runner_exec_source_lease"]["source_token"],
                "source-token"
            );
            assert_eq!(
                run.metadata_json["runner_exec_artifact_declarations"]["artifact_dirs"][0],
                "output"
            );
        });
    }

    #[test]
    fn generic_runner_exec_atomic_binding_refuses_a_foreign_job() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            let run_id = "foreign-generic-runner-exec-source";
            store
                .start_run_with_id(
                    crate::observation::NewRunRecordBuilder::new("runner_execution")
                        .metadata(serde_json::json!({
                            "kind": "runner_exec",
                            "runner_job_id": "other-daemon-job"
                        }))
                        .build(),
                    run_id.to_string(),
                )
                .expect("generic runner exec run");

            assert!(!store
                .bind_and_claim_running_runner_exec_source(
                    run_id,
                    "foreground-runner-exec",
                    "source-token",
                    "accepted-daemon-job",
                )
                .expect("foreign binding is rejected"));
            let run = store
                .get_run(run_id)
                .expect("read run")
                .expect("persisted run");
            assert_eq!(run.metadata_json["runner_job_id"], "other-daemon-job");
            assert!(run.metadata_json.get("runner_exec_source_lease").is_none());
        });
    }

    /// Seed rows with explicit ids and timestamps so the canonical
    /// `started_at DESC, id DESC` order is deterministic rather than dependent
    /// on how fast the inserts happened to run. Returns the ids in the order
    /// queries hand them back: newest first.
    fn seed_runs(store: &ObservationStore, kind: &str, count: usize) -> Vec<String> {
        let mut ids: Vec<String> = (0..count)
            .map(|index| {
                let id = format!("{kind}-{index:03}");
                seed_run(
                    store,
                    kind,
                    &id,
                    &format!("2026-01-01T00:{index:02}:00+00:00"),
                    None,
                );
                id
            })
            .collect();
        ids.reverse();
        ids
    }

    fn seed_run(
        store: &ObservationStore,
        kind: &str,
        id: &str,
        started_at: &str,
        retry_of: Option<&str>,
    ) {
        let metadata_json = match retry_of {
            Some(retry_of) => serde_json::json!({
                "agent_task_run": { "retry_lineage": { "retry_of": retry_of } }
            }),
            None => serde_json::json!({}),
        };
        store
            .import_run(&RunRecord {
                id: id.to_string(),
                kind: kind.to_string(),
                started_at: started_at.to_string(),
                status: RunStatus::Running.as_str().to_string(),
                metadata_json,
                ..RunRecord::default()
            })
            .expect("seed run");
    }

    fn ids(runs: &[RunRecord]) -> Vec<String> {
        runs.iter().map(|run| run.id.clone()).collect()
    }

    /// A cut-short page must not look like a complete one (#11177): a page
    /// reports truncation and a resume point only when the limit cut it, and
    /// always reports the limit it actually applied.
    #[test]
    fn pages_report_truncation_resume_points_and_the_applied_limit() {
        with_isolated_home(|_home| {
            let store = ObservationStore::open_initialized().expect("store");
            let seeded = seed_runs(&store, "page", 5);
            let page = |limit: Option<i64>| {
                store
                    .list_runs_page(RunListFilter {
                        kind: Some("page".to_string()),
                        limit,
                        ..RunListFilter::default()
                    })
                    .expect("page")
            };

            // (requested, applied, rows, truncated)
            for (requested, applied, rows, truncated) in [
                (Some(5), 5, 5, false),
                (Some(2), 2, 2, true),
                (Some(5_000), MAX_RUN_PAGE_LIMIT, 5, false),
                (None, DEFAULT_RUN_PAGE_LIMIT, 5, false),
            ] {
                let page = page(requested);
                assert_eq!(page.applied_limit, applied, "{requested:?}");
                assert_eq!(ids(&page.runs), seeded[..rows].to_vec(), "{requested:?}");
                assert_eq!(page.truncated, truncated, "{requested:?}");
                if truncated {
                    assert_eq!(page.next_offset, Some(rows as i64));
                    assert_eq!(
                        page.next_cursor,
                        page.runs.last().map(RunCursor::from_run),
                        "the resume point is the last row handed out"
                    );
                } else {
                    assert_eq!(page.next_offset, None, "{requested:?}");
                    assert_eq!(page.next_cursor, None, "{requested:?}");
                }
            }
        });
    }

    /// Offset and cursor walks must both cross every page boundary and visit
    /// every row exactly once, or the truncation signal is a dead end.
    #[test]
    fn offset_and_cursor_walks_visit_every_row_exactly_once() {
        with_isolated_home(|_home| {
            let store = ObservationStore::open_initialized().expect("store");
            let seeded = seed_runs(&store, "page-walk", 5);

            for by_cursor in [false, true] {
                let mut walked = Vec::new();
                let mut offset = None;
                let mut after = None;
                loop {
                    let page = store
                        .list_runs_page(RunListFilter {
                            kind: Some("page-walk".to_string()),
                            limit: Some(2),
                            offset,
                            after: after.clone(),
                            ..RunListFilter::default()
                        })
                        .expect("page");
                    walked.extend(ids(&page.runs));
                    if !page.truncated {
                        break;
                    }
                    if by_cursor {
                        after = page.next_cursor;
                    } else {
                        offset = page.next_offset;
                    }
                }
                assert_eq!(walked, seeded, "by_cursor={by_cursor}");
            }
        });
    }

    /// A row inserted mid-walk shifts every offset. That is the case an offset
    /// walk gets wrong and a keyset cursor walk does not.
    #[test]
    fn a_cursor_walk_survives_an_insert_that_would_shift_an_offset_walk() {
        with_isolated_home(|_home| {
            let store = ObservationStore::open_initialized().expect("store");
            let seeded = seed_runs(&store, "page-shift", 4);
            let filter = |after: Option<RunCursor>, offset: Option<i64>| RunListFilter {
                kind: Some("page-shift".to_string()),
                limit: Some(2),
                offset,
                after,
                ..RunListFilter::default()
            };

            let first = store
                .list_runs_page(filter(None, None))
                .expect("first page");
            // A newer row sorts ahead of everything the first page returned.
            seed_run(
                &store,
                "page-shift",
                "page-shift-newer",
                "2026-01-01T23:00:00+00:00",
                None,
            );

            let by_cursor = store
                .list_runs_page(filter(first.next_cursor.clone(), None))
                .expect("cursor page");
            let by_offset = store
                .list_runs_page(filter(None, first.next_offset))
                .expect("offset page");

            let cursor_walk: Vec<String> = ids(&first.runs)
                .into_iter()
                .chain(ids(&by_cursor.runs))
                .collect();
            assert_eq!(
                cursor_walk, seeded,
                "a cursor walk must not skip a row because a newer one arrived"
            );
            assert_ne!(
                ids(&by_offset.runs),
                ids(&by_cursor.runs),
                "the offset walk is expected to be the one that shifts; if it stops \
                 shifting this test no longer proves anything"
            );
        });
    }

    /// The exhaustive accessor exists so a correctness-sensitive caller can ask
    /// for completeness explicitly; a display limit must not silently cap it.
    #[test]
    fn the_exhaustive_walk_ignores_the_display_limit_and_returns_every_row() {
        with_isolated_home(|_home| {
            let store = ObservationStore::open_initialized().expect("store");
            let seeded = seed_runs(&store, "page-all", 7);
            seed_runs(&store, "page-all-other", 3);

            let runs = store
                .list_runs_all(RunListFilter {
                    kind: Some("page-all".to_string()),
                    limit: Some(2),
                    ..RunListFilter::default()
                })
                .expect("exhaustive walk");

            assert_eq!(
                ids(&runs),
                seeded,
                "the filter still applies; the limit does not"
            );
        });
    }

    /// Retry lineage carried the identical unsignalled clamp. A truncated
    /// lineage is a wrong answer, not a slow one.
    #[test]
    fn a_truncated_retry_lineage_reports_truncation() {
        with_isolated_home(|_home| {
            let store = ObservationStore::open_initialized().expect("store");
            for index in 0..3 {
                seed_run(
                    &store,
                    "agent-task",
                    &format!("retry-{index:03}"),
                    &format!("2026-01-01T00:{index:02}:00+00:00"),
                    Some("source-run"),
                );
            }

            let cut = store
                .list_runs_by_retry_of_page("agent-task", "source-run", "retry-", 2)
                .expect("lineage page");
            assert_eq!(cut.runs.len(), 2);
            assert!(cut.truncated);
            assert_eq!(cut.applied_limit, 2);

            let complete = store
                .list_runs_by_retry_of_page("agent-task", "source-run", "retry-", 8)
                .expect("lineage page");
            assert_eq!(complete.runs.len(), 3);
            assert!(!complete.truncated);

            let other_attempt = store
                .list_runs_by_retry_of_page("agent-task", "source-run", "retry-001", 8)
                .expect("lineage page");
            assert_eq!(ids(&other_attempt.runs), ["retry-001"]);

            let plan = store
                .connection
                .prepare(&format!("EXPLAIN QUERY PLAN {RETRY_SUCCESSORS_QUERY}"))
                .unwrap()
                .query_map(
                    params!["agent-task", "source-run", "retry-", "retry.", 2],
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("; ");
            assert!(
                plan.contains("SEARCH runs USING INDEX sqlite_autoindex_runs_1 (id>? AND id<?)"),
                "{plan}"
            );
        });
    }

    #[test]
    fn singleton_claim_reads_back_its_exact_id_among_many_running_rows() {
        with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().expect("store");
            for index in 0..100 {
                store
                    .start_run_with_id(
                        crate::observation::NewRunRecordBuilder::new("recovery-child").build(),
                        format!("other-running-child-{index}"),
                    )
                    .expect("other running child");
            }
            let claimed = store
                .claim_expiring_singleton_run(
                    crate::observation::NewRunRecordBuilder::new("recovery-child").build(),
                    "target-child".to_string(),
                    "target-token",
                    chrono::Utc::now().timestamp_millis() + 60_000,
                )
                .expect("claim")
                .expect("target claim");
            assert_eq!(claimed.id, "target-child");
            assert_eq!(claimed.metadata_json["owner_token"], "target-token");
        });
    }
}
