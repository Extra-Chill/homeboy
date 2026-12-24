use std::collections::HashSet;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use fs4::fs_std::FileExt;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{declared_triggers, sqlite_error, ObservationDbStatus};
use crate::{paths, Result};

/// The current observation-store schema. Only v32 has an in-place upgrade;
/// keep its filename so the existing ledger (including daemon jobs) is found.
pub(crate) const SCHEMA_VERSION: i64 = 33;
const PREVIOUS_SCHEMA_VERSION: i64 = 32;
const UPGRADE_V32: &str = "migrate schema 32 to 33";

/// The observation-store baseline, with the event table defined separately
/// so the in-place upgrade and fresh stores share the same DDL.
const BASELINE_SCHEMA: &str = r#"
CREATE TABLE schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL
);

CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    component_id TEXT,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    status TEXT NOT NULL,
    command TEXT,
    cwd TEXT,
    homeboy_version TEXT,
    git_sha TEXT,
    rig_id TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    -- Control-plane mission this run belongs to. A run is its own mission
    -- when unset; missions are derived from runs, never stored separately.
    mission_id TEXT
);

-- Equality filters followed by started_at let latest/list queries walk a
-- bounded index instead of sorting the full observation history.
CREATE INDEX idx_runs_started_at_desc
    ON runs(started_at DESC, id DESC);
CREATE INDEX idx_runs_status_started_at_desc
    ON runs(status, started_at DESC, id DESC);
CREATE INDEX idx_runs_kind_component_started_at_desc
    ON runs(kind, component_id, started_at DESC, id DESC);
-- Mission reads group a mission's runs and order missions by recency.
CREATE INDEX idx_runs_mission_started_at
    ON runs(mission_id, started_at ASC, id ASC)
    WHERE mission_id IS NOT NULL;
-- A run joins at most one mission, once: rebinding it to another mission
-- would silently move it between control-plane resources.
CREATE TRIGGER runs_mission_is_immutable
    BEFORE UPDATE OF mission_id ON runs
    WHEN OLD.mission_id IS NOT NULL AND NEW.mission_id IS NOT OLD.mission_id
BEGIN
    SELECT RAISE(ABORT, 'run cannot move to a different mission');
END;
-- Terminal retention selects known statuses before its finished-at cutoff.
CREATE INDEX idx_runs_status_finished_at
    ON runs(status, finished_at ASC, id ASC);
-- Retry reconciliation starts from its durable predecessor identity.
CREATE INDEX idx_runs_metadata_retry_of
    ON runs(json_extract(metadata_json, '$.agent_task_run.metadata.retry_of'));
-- A running runner-exec recovery is a controller-wide singleton; the unique
-- partial index makes the durable record itself the atomic claim.
CREATE UNIQUE INDEX idx_runs_one_running_runner_exec_recovery
    ON runs(kind)
    WHERE kind = 'runner_exec_recovery' AND status = 'running';
CREATE INDEX idx_agent_task_active_scope
    ON runs (
        json_extract(metadata_json, '$.agent_task_run.metadata.client_context.caller_context'),
        json_extract(metadata_json, '$.agent_task_run.metadata.caller_workspace.repository'),
        json_extract(metadata_json, '$.agent_task_run.metadata.caller_workspace.working_directory'),
        id
    )
    WHERE kind = 'agent-task'
      AND json_extract(metadata_json, '$.agent_task_run.state') IN ('queued', 'running')
      AND (json_type(metadata_json, '$.agent_task_run.metadata.caller_workspace') IS NOT NULL
           OR json_type(metadata_json, '$.agent_task_run.metadata.cook_id') = 'text');

CREATE TABLE artifacts (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    path TEXT NOT NULL,
    sha256 TEXT,
    size_bytes INTEGER,
    mime TEXT,
    created_at TEXT NOT NULL,
    artifact_type TEXT NOT NULL DEFAULT 'file',
    metadata_json TEXT NOT NULL DEFAULT '{}',
    url TEXT,
    public_url TEXT,
    viewer_url TEXT,
    viewer_links_json TEXT NOT NULL DEFAULT '[]',
    artifact_handle TEXT,
    failure_diagnostic INTEGER,
    failure_diagnostic_rank TEXT,
    FOREIGN KEY(run_id) REFERENCES runs(id)
);

-- Artifact reads are ordered within a run, while retention walks the global
-- creation order. Keep both traversals index-backed. `artifact_handle` is the
-- short opaque identifier the bounded evidence projection exposes.
CREATE INDEX idx_artifacts_run_created
    ON artifacts(run_id, created_at ASC, id ASC);
CREATE INDEX idx_artifacts_created_at
    ON artifacts(created_at ASC, id ASC);
CREATE UNIQUE INDEX idx_artifacts_handle
    ON artifacts(artifact_handle);
CREATE INDEX idx_artifacts_failure_diagnostic
    ON artifacts(run_id, failure_diagnostic, failure_diagnostic_rank);
-- Artifact inventory pagination commonly narrows by these persisted fields.
CREATE INDEX idx_artifacts_run_kind_created
    ON artifacts(run_id, kind, created_at ASC, id ASC);
CREATE INDEX idx_artifacts_run_mime_created
    ON artifacts(run_id, mime, created_at ASC, id ASC);
CREATE INDEX idx_artifacts_run_fixture_created
    ON artifacts(run_id, json_extract(metadata_json, '$.fixture_id'), created_at ASC, id ASC);
CREATE INDEX idx_artifacts_run_surface_created
    ON artifacts(run_id, json_extract(metadata_json, '$.surface_id'), created_at ASC, id ASC);
CREATE INDEX idx_artifacts_run_scenario_created
    ON artifacts(run_id, json_extract(metadata_json, '$.scenario_id'), created_at ASC, id ASC);

-- A publication is journaled before final paths are materialized. On startup
-- unfinished intents are removed with their unowned files.
CREATE TABLE artifact_publication_intents (
    publication_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    staging_path TEXT NOT NULL,
    final_path TEXT NOT NULL,
    owner_token TEXT,
    lease_expires_at_ms INTEGER,
    PRIMARY KEY(publication_id, artifact_id)
);
CREATE INDEX idx_artifact_publication_intents_publication
    ON artifact_publication_intents(publication_id);
CREATE INDEX idx_artifact_publication_intents_lease
    ON artifact_publication_intents(lease_expires_at_ms);

CREATE TABLE trace_runs (
    run_id TEXT PRIMARY KEY,
    component_id TEXT NOT NULL,
    rig_id TEXT,
    scenario_id TEXT NOT NULL,
    status TEXT NOT NULL,
    baseline_status TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    FOREIGN KEY(run_id) REFERENCES runs(id)
);
CREATE INDEX idx_trace_runs_component_scenario
    ON trace_runs(component_id, scenario_id);
CREATE INDEX idx_trace_runs_rig
    ON trace_runs(rig_id);

CREATE TABLE trace_spans (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    span_id TEXT NOT NULL,
    status TEXT NOT NULL,
    duration_ms REAL,
    from_event TEXT,
    to_event TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    FOREIGN KEY(run_id) REFERENCES runs(id)
);
CREATE INDEX idx_trace_spans_run
    ON trace_spans(run_id);

CREATE TABLE findings (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    tool TEXT NOT NULL,
    rule TEXT,
    file TEXT,
    line INTEGER,
    severity TEXT,
    fingerprint TEXT,
    message TEXT NOT NULL,
    fixable INTEGER,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    FOREIGN KEY(run_id) REFERENCES runs(id)
);
CREATE INDEX idx_findings_run
    ON findings(run_id);
CREATE INDEX idx_findings_tool_file
    ON findings(tool, file);
CREATE INDEX idx_findings_fingerprint
    ON findings(fingerprint);

-- The kernel owns action acceptance and replay even when a domain extension
-- owns the effect: the claim is the transactional intent/outbox a replacement
-- controller reconciles instead of repeating an interrupted effect.
CREATE TABLE control_plane_action_claims (
    run_id TEXT NOT NULL,
    idempotency_digest TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    state TEXT NOT NULL,
    owner_pid INTEGER NOT NULL,
    owner_start_identity_json TEXT,
    accepted_at TEXT NOT NULL,
    completed_at TEXT,
    intent_json TEXT,
    fence_json TEXT,
    effect_id TEXT,
    outbox_state TEXT,
    lease_owner TEXT,
    lease_fence INTEGER NOT NULL DEFAULT 0,
    lease_expires_at TEXT,
    terminal_json TEXT,
    PRIMARY KEY(run_id, idempotency_digest),
    FOREIGN KEY(run_id) REFERENCES runs(id),
    CHECK(length(idempotency_digest) = 64),
    CHECK(length(request_digest) = 64),
    CHECK(state IN ('running', 'completed'))
);
CREATE INDEX idx_control_plane_action_claims_run_state
    ON control_plane_action_claims(run_id, state);
CREATE UNIQUE INDEX idx_control_plane_action_claims_effect_id
    ON control_plane_action_claims(effect_id) WHERE effect_id IS NOT NULL;
CREATE INDEX idx_control_plane_action_claims_outbox
    ON control_plane_action_claims(outbox_state, lease_expires_at, accepted_at);

-- Action admission resource projections. Aliases are indexed separately so
-- reassignment is an explicit transaction.
CREATE TABLE control_plane_resources (
    resource_type TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    version TEXT NOT NULL,
    state TEXT NOT NULL,
    eligibility_json TEXT NOT NULL DEFAULT '{}',
    provenance_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY(resource_type, resource_id)
);
CREATE TABLE control_plane_resource_aliases (
    resource_type TEXT NOT NULL,
    alias TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    PRIMARY KEY(resource_type, alias),
    FOREIGN KEY(resource_type, resource_id)
        REFERENCES control_plane_resources(resource_type, resource_id)
);
CREATE INDEX idx_control_plane_resource_aliases_target
    ON control_plane_resource_aliases(resource_type, resource_id);

-- A domain's pending work and its lifecycle record are committed together.
-- The daemon drains this indexed outbox into its separate durable job store.
-- A failed delivery keeps custody with its own durable backoff so it never
-- blocks newer intents.
CREATE TABLE control_plane_work_intents (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    version INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',
    receipt_json TEXT,
    created_at TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_ms INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    FOREIGN KEY(run_id) REFERENCES runs(id) ON DELETE CASCADE,
    CHECK(state IN ('pending', 'submitted')),
    CHECK(version > 0)
);
CREATE INDEX idx_control_plane_work_intents_pending
    ON control_plane_work_intents(created_at, id) WHERE state = 'pending';

-- Generic coordination primitives (#15947). Each domain owns a namespace;
-- none of these rows reference runs, so coordination outlives run retention.
-- Mutable keyed state guarded by revision compare-and-set.
CREATE TABLE coordination_records (
    namespace TEXT NOT NULL,
    record_key TEXT NOT NULL,
    revision INTEGER NOT NULL,
    state TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER,
    PRIMARY KEY(namespace, record_key),
    CHECK(revision > 0)
);
-- Claims, exclusive leases and counting semaphores: one row per holder.
-- Exclusivity or capacity is decided inside one IMMEDIATE transaction.
CREATE TABLE coordination_leases (
    namespace TEXT NOT NULL,
    lease_key TEXT NOT NULL,
    holder_token TEXT NOT NULL,
    fence INTEGER NOT NULL,
    owner_pid INTEGER,
    owner_host TEXT,
    owner_start_identity_json TEXT,
    acquired_at_ms INTEGER NOT NULL,
    renewed_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    weight_json TEXT NOT NULL DEFAULT '{}',
    payload_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY(namespace, lease_key, holder_token),
    CHECK(fence > 0)
);
CREATE INDEX idx_coordination_leases_expiry
    ON coordination_leases(namespace, expires_at_ms);
-- The last fence issued per lease key. It survives lease deletion so a fence
-- never repeats across release and reacquire.
CREATE TABLE coordination_fences (
    namespace TEXT NOT NULL,
    lease_key TEXT NOT NULL,
    last_fence INTEGER NOT NULL,
    PRIMARY KEY(namespace, lease_key),
    CHECK(last_fence > 0)
);
-- Append-only coordination audit trail.
CREATE TABLE coordination_audit (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    subject_key TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    event TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX idx_coordination_audit_subject
    ON coordination_audit(namespace, subject_key, sequence DESC);

-- The daemon's durable job ledger (`api_jobs::sql_store`). Ledger writers run
-- with `PRAGMA synchronous=FULL` on their own connections.
-- Compacted submission keys: permanent exactly-once replay evidence.
CREATE TABLE replay_tombstones (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    job_id TEXT NOT NULL,
    terminal_job TEXT,
    PRIMARY KEY (kind, key)
);
CREATE INDEX replay_tombstones_job_identity
    ON replay_tombstones (kind, job_id);
CREATE TABLE controller_completions (
    job_id TEXT PRIMARY KEY NOT NULL,
    payload TEXT NOT NULL
);
CREATE TABLE step_terminal_deliveries (
    job_id TEXT PRIMARY KEY NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_ms INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    receipt TEXT
);
CREATE INDEX step_terminal_deliveries_pending
    ON step_terminal_deliveries(next_attempt_ms) WHERE receipt IS NULL;
CREATE TABLE daemon_store_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    generation INTEGER NOT NULL,
    compaction TEXT
);
CREATE TABLE daemon_jobs (
    job_id TEXT PRIMARY KEY NOT NULL,
    status TEXT NOT NULL,
    active INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    body TEXT NOT NULL
);
CREATE INDEX daemon_jobs_active ON daemon_jobs (active);
CREATE TABLE daemon_job_events (
    job_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (job_id, sequence)
) WITHOUT ROWID;
CREATE INDEX daemon_job_events_sequence
    ON daemon_job_events (sequence);
CREATE TABLE daemon_job_submissions (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    job_id TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (kind, key)
);
CREATE INDEX daemon_job_submissions_job
    ON daemon_job_submissions (kind, job_id);

-- Workflow cadence registrations (`daemon::workflow_cadence`).
CREATE TABLE workflow_cadences (
    workflow TEXT PRIMARY KEY NOT NULL,
    next_due_ms INTEGER NOT NULL,
    body TEXT NOT NULL
);
"#;

const EVENT_LEDGER_TABLE: &str = r#"
CREATE TABLE control_plane_event_appends (
    run_id TEXT NOT NULL,
    idempotency_digest TEXT NOT NULL,
    request_digest TEXT NOT NULL,
    event_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    event_json TEXT,
    created_at TEXT NOT NULL,
    in_window INTEGER NOT NULL DEFAULT 0 CHECK(in_window IN (0, 1)),
    durable INTEGER NOT NULL DEFAULT 0 CHECK(durable IN (0, 1)),
    PRIMARY KEY(run_id, idempotency_digest),
    UNIQUE(run_id, sequence),
    UNIQUE(event_id),
    FOREIGN KEY(run_id) REFERENCES runs(id),
    CHECK(length(idempotency_digest) = 64),
    CHECK(length(request_digest) = 64),
    CHECK(sequence > 0),
    CHECK((event_json IS NOT NULL) = (in_window OR durable))
);
"#;

const EVENT_LEDGER_INDEXES: &str = r#"
CREATE INDEX idx_control_plane_event_appends_run_sequence
    ON control_plane_event_appends(run_id, sequence);
CREATE INDEX idx_control_plane_event_appends_run_retained
    ON control_plane_event_appends(run_id, sequence) WHERE in_window = 1;
CREATE INDEX idx_control_plane_event_appends_run_durable
    ON control_plane_event_appends(run_id, sequence) WHERE durable = 1;
"#;

/// The schema of a fresh store, in the order it is created.
pub(super) const BASELINE: [&str; 3] = [BASELINE_SCHEMA, EVENT_LEDGER_TABLE, EVENT_LEDGER_INDEXES];

const COPY_LEGACY_EVENTS: &str = r#"
INSERT INTO control_plane_event_appends (
    rowid, run_id, idempotency_digest, request_digest, event_id, sequence,
    event_json, created_at, in_window, durable
)
SELECT rowid, run_id, idempotency_digest, request_digest, event_id, sequence,
       COALESCE(event_json, durable_event_json), created_at,
       event_json IS NOT NULL, durable_event_json IS NOT NULL
FROM control_plane_event_appends_v32;
DROP TABLE control_plane_event_appends_v32;
"#;

const DROP_LEGACY_CLAIM_PAYLOADS: &str = r#"
-- Before the outbox, standalone claims could carry only an acknowledgement.
-- Preserve that archival fact too; those rows have no effect_id to replay.
UPDATE control_plane_action_claims
SET terminal_json = json_object('acknowledgement', json(acknowledgement_json))
WHERE effect_id IS NULL AND terminal_json IS NULL AND acknowledgement_json IS NOT NULL;
ALTER TABLE control_plane_action_claims DROP COLUMN acknowledgement_json;
ALTER TABLE control_plane_action_claims DROP COLUMN audit_json;
"#;

fn upgrade_v32(tx: &Transaction<'_>) -> Result<()> {
    // Keep sequence, replay digests, and rowid (the intervention order tiebreaker).
    tx.execute_batch(
        "ALTER TABLE control_plane_event_appends RENAME TO control_plane_event_appends_v32;",
    )
    .and_then(|_| tx.execute_batch(EVENT_LEDGER_TABLE))
    .and_then(|_| tx.execute_batch(COPY_LEGACY_EVENTS))
    .and_then(|_| tx.execute_batch(EVENT_LEDGER_INDEXES))
    .and_then(|_| tx.execute_batch(DROP_LEGACY_CLAIM_PAYLOADS))
    .map_err(sqlite_error("upgrade control-plane ledger from v32"))?;
    record_schema_version(tx)
}

fn record_schema_version(tx: &Transaction<'_>) -> Result<()> {
    tx.execute(
        "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, ?2)",
        rusqlite::params![SCHEMA_VERSION, chrono::Utc::now().to_rfc3339()],
    )
    .map_err(sqlite_error("record observation store schema version"))?;
    Ok(())
}

static SCHEMA_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Read local observation-store status without creating the database.
pub fn status() -> Result<ObservationDbStatus> {
    let path = paths::observation_db()?;
    if !path.try_exists().map_err(|error| {
        crate::Error::internal_io(
            error.to_string(),
            Some(format!("inspect {}", path.display())),
        )
    })? {
        return Ok(ObservationDbStatus {
            path: path.to_string_lossy().to_string(),
            exists: false,
            schema_version: 0,
            migration_count: 0,
            table_count: 0,
        });
    }

    let connection = open_readonly_connection(&path)?;
    status_for_open_connection(&connection, path, true)
}

/// Create the baseline schema in an empty store, or accept a store already at
/// [`SCHEMA_VERSION`], upgrading v32 in place in one transaction. Either way the
/// store is left without triggers this version does not declare.
pub(crate) fn ensure_schema(connection: &Connection, path: &Path) -> Result<()> {
    let _guard = SCHEMA_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| crate::Error::internal_unexpected("observation schema lock poisoned"))?;

    if check_schema_initialization(connection, path)? == StoreState::Current {
        return declared_triggers::drop_undeclared(connection, path);
    }

    let tx = Transaction::new_unchecked(connection, TransactionBehavior::Immediate)
        .map_err(sqlite_error("begin observation schema initialization"))?;
    match store_state(&tx)? {
        StoreState::Current => {}
        StoreState::Empty => {
            for ddl in BASELINE {
                tx.execute_batch(ddl)
                    .map_err(sqlite_error("create observation store baseline schema"))?;
            }
            record_schema_version(&tx)?;
            super::cook_scheduler_migration::mark_repaired(&tx)?;
        }
        StoreState::UpgradeV32 => {
            check_dev_migration(path, UPGRADE_V32)?;
            upgrade_v32(&tx)?;
        }
        StoreState::Unsupported(found) => return Err(unsupported_store_error(path, found)),
    }
    tx.commit()
        .map_err(sqlite_error("commit observation schema initialization"))?;
    declared_triggers::drop_undeclared(connection, path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreState {
    /// No tables at all: a brand-new database file.
    Empty,
    Current,
    UpgradeV32,
    /// Has tables but no supported version.
    Unsupported(Option<i64>),
}

pub(super) fn is_current_schema(connection: &Connection) -> Result<bool> {
    Ok(current_schema_version(connection)? == SCHEMA_VERSION)
}

fn store_state(connection: &Connection) -> Result<StoreState> {
    if !table_exists(connection, "schema_migrations")? {
        return Ok(if table_count(connection)? == 0 {
            StoreState::Empty
        } else {
            StoreState::Unsupported(None)
        });
    }
    let version = current_schema_version(connection)?;
    Ok(match version {
        SCHEMA_VERSION => StoreState::Current,
        PREVIOUS_SCHEMA_VERSION => StoreState::UpgradeV32,
        _ => StoreState::Unsupported(Some(version)),
    })
}

fn check_schema_initialization(connection: &Connection, path: &Path) -> Result<StoreState> {
    let state = store_state(connection)?;
    match state {
        StoreState::Unsupported(found) => return Err(unsupported_store_error(path, found)),
        StoreState::UpgradeV32 => check_dev_migration(path, UPGRADE_V32)?,
        _ => {}
    }
    Ok(state)
}

const ALLOW_DEV_MIGRATION_ENV: &str = "HOMEBOY_ALLOW_DEV_STORE_MIGRATION";

/// Whether this is a development build opening the operator's own store, whose
/// schema and rows only an installed release may change.
///
/// Inside a Cook the default data root is the attempt's private home, while
/// `HOMEBOY_DATA_DIR` still points at the operator's root, so that root is also
/// recognized by the variable that names it to the attempt (#21233).
pub(super) fn is_guarded_from_dev_build(path: &Path) -> Result<bool> {
    if homeboy_product_identity::is_release_build()
        || std::env::var(ALLOW_DEV_MIGRATION_ENV).as_deref() == Ok("1")
    {
        return Ok(false);
    }
    let path = canonical_database_path(path)?;
    let cook_root = std::env::var_os(paths::COOK_OPERATOR_DATA_ROOT_ENV).map(PathBuf::from);
    for root in std::iter::once(paths::default_homeboy_data()?).chain(cook_root) {
        let store = paths::observation_db_in_root(&root);
        if store.exists() && path == canonical_database_path(&store)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuse to make `change` in the operator's store from a development build.
pub(super) fn check_dev_migration(path: &Path, change: &str) -> Result<()> {
    if !is_guarded_from_dev_build(path)? {
        return Ok(());
    }
    Err(crate::Error::new(
        crate::ErrorCode::ConfigInvalidValue,
        format!("Development build refused to {change} in the operator's observation store {}", path.display()),
        serde_json::json!({ "path": path, "required_schema_version": SCHEMA_VERSION }),
    )
    .with_hint(format!(
        "Use {} to point this build at an isolated data directory. To deliberately migrate the operator's store with a dev build, set {ALLOW_DEV_MIGRATION_ENV}=1.",
        paths::HOMEBOY_DATA_DIR_ENV
    )))
}

/// Refuse a read-only store recorded at a schema newer than this build.
///
/// This is the first statement a read-only open runs, so under writer
/// contention it is the step that spends the read-only busy budget; a busy or
/// locked result must surface as `observation_store.busy` like the open
/// itself, so callers that treat busy as "stop" do not pay a second budget.
pub(super) fn reject_newer_schema(connection: &Connection, path: &Path) -> Result<()> {
    let version = read_schema_version(connection)
        .map_err(|error| read_store_error(path, READ_SCHEMA_VERSION_OPERATION, error))?;
    if version > SCHEMA_VERSION {
        return Err(unsupported_store_error(path, Some(version)));
    }
    Ok(())
}

fn unsupported_store_error(path: &Path, found: Option<i64>) -> crate::Error {
    if let Some(version) = found.filter(|version| *version > SCHEMA_VERSION) {
        return crate::Error::new(
            crate::ErrorCode::ObservationStoreNewerSchema,
            format!("Observation store {} has schema version {version}, newer than version {SCHEMA_VERSION} supported by this Homeboy", path.display()),
            serde_json::json!({
                "path": path,
                "found_schema_version": version,
                "required_schema_version": SCHEMA_VERSION,
            }),
        )
        .with_hint("Run `homeboy upgrade`, or `homeboy runner refresh-homeboy <runner>` for a runner store, to install a Homeboy that supports the recorded schema.");
    }
    let found_label = found.map_or_else(
        || "an unversioned schema".to_string(),
        |version| format!("schema version {version}"),
    );
    let path_label = path.display().to_string();
    crate::Error::new(
        crate::ErrorCode::ConfigInvalidValue,
        format!(
            "Observation store {path_label} has {found_label}; this Homeboy only opens schema \
             version {SCHEMA_VERSION} and can upgrade version {PREVIOUS_SCHEMA_VERSION}"
        ),
        serde_json::json!({
            "path": path_label,
            "found_schema_version": found,
            "required_schema_version": SCHEMA_VERSION,
        }),
    )
    .with_hint(format!(
        "Move or delete {path_label} (together with its -wal and -shm files) and rerun; Homeboy \
         creates a fresh store at schema version {SCHEMA_VERSION}. Local run history in the old \
         store is not carried over."
    ))
}

/// Open an initializing connection under a bounded, cross-process lease.
/// SQLite needs an exclusive lock to convert a rollback journal into WAL, and
/// the process-local schema mutex cannot coordinate separate CLI processes.
pub(crate) fn open_initialized_connection(path: &Path) -> Result<Connection> {
    static INITIALIZED_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let mut initialized = INITIALIZED_PATHS
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Canonicalize the parent as well for files that have not been created yet.
    let canonical = canonical_database_path(path)?;
    if !path.exists() {
        initialized.remove(&canonical);
    }
    // The cache records that this process already verified the store at
    // SCHEMA_VERSION, so reopening it costs no schema query. A newer schema
    // lives in a differently named store file, never in place under this path.
    if initialized.contains(&canonical) {
        return open_store_connection(path);
    }
    let connection =
        with_initialization_lock(path, || initialize_store(path, open_store_connection))?;
    initialized.insert(canonical);
    Ok(connection)
}

/// Bring the store at `path` to WAL and [`SCHEMA_VERSION`] through connections
/// from `open`, and return the last one.
fn initialize_store(path: &Path, open: impl Fn(&Path) -> Result<Connection>) -> Result<Connection> {
    let mut connection = open(path)?;
    let entered_wal = check_schema_initialization(&connection, path)
        .and_then(|_| ensure_incremental_auto_vacuum(&connection))
        .and_then(|()| ensure_wal_journal_mode(&connection))
        .map_err(|error| classify_storage_exhaustion(path, error))?;
    if entered_wal {
        // Reopen so `open_connection` sees the new journal mode.
        connection = open(path)?;
    }
    ensure_schema(&connection, path).map_err(|error| classify_storage_exhaustion(path, error))?;
    Ok(connection)
}

/// [`open_connection`], except that test builds never wait for the disk. That
/// includes creating the store, which nearly every test does.
fn open_store_connection(path: &Path) -> Result<Connection> {
    let connection = open_connection(path)?;
    #[cfg(any(test, feature = "test-support"))]
    skip_disk_sync(&connection)?;
    Ok(connection)
}

fn wal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

pub(super) fn canonical_database_path(path: &Path) -> Result<PathBuf> {
    let resolved = if path.exists() {
        path.canonicalize()
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()
            .map(|parent| parent.join(path.file_name().unwrap_or_default()))
    };
    resolved.map_err(|error| {
        crate::Error::internal_io(
            error.to_string(),
            Some(format!("resolve observation store {}", path.display())),
        )
    })
}

fn with_initialization_lock<T>(path: &Path, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    const TIMEOUT: Duration = Duration::from_secs(5);
    const RETRY: Duration = Duration::from_millis(25);

    let lock_path = path.with_extension("sqlite.init.lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| {
            crate::Error::internal_io(
                error.to_string(),
                Some(format!(
                    "open observation initialization lock {}",
                    lock_path.display()
                )),
            )
        })?;
    let started = Instant::now();
    loop {
        match lock.try_lock_exclusive() {
            Ok(true) => return operation(),
            Ok(false) => {}
            Err(error) => {
                return Err(crate::Error::internal_io(
                    error.to_string(),
                    Some(format!(
                        "acquire observation initialization lock {}",
                        lock_path.display()
                    )),
                ));
            }
        }
        if started.elapsed() >= TIMEOUT {
            return Err(crate::Error::observation_store_busy(
                path.to_string_lossy(),
                "initialize observation store",
                TIMEOUT.as_millis() as u64,
            ));
        }
        std::thread::sleep(RETRY);
    }
}

pub(crate) fn status_for_open_connection(
    connection: &Connection,
    path: PathBuf,
    exists: bool,
) -> Result<ObservationDbStatus> {
    Ok(ObservationDbStatus {
        path: path.to_string_lossy().to_string(),
        exists,
        schema_version: current_schema_version(connection)?,
        migration_count: migration_count(connection)?,
        table_count: table_count(connection)?,
    })
}

pub(crate) fn open_connection(path: &Path) -> Result<Connection> {
    let connection = Connection::open(path).map_err(sqlite_error(format!(
        "open observation store {}",
        path.display()
    )))?;
    super::install_control_plane_busy_wait(&connection)?;
    enforce_foreign_keys(&connection)?;
    keep_wal_files(&connection)?;
    // NORMAL cannot corrupt a WAL store, but can corrupt one that still uses a
    // rollback journal, so such a store keeps SQLite's default, FULL. Reading
    // the mode also creates a missing WAL. Do that here, where a full
    // filesystem can still be told apart from a damaged store.
    if is_wal(&connection).map_err(|error| classify_storage_exhaustion(path, error))? {
        connection
            .pragma_update(None, "synchronous", "NORMAL")
            .map_err(sqlite_error("set observation store synchronous mode"))?;
    }
    Ok(connection)
}

/// Make every later commit on this connection wait for the disk, for records
/// that must survive a power loss. The sync covers the whole WAL, so commits
/// made earlier by other connections become durable with it.
pub(crate) fn sync_every_commit(connection: &Connection) -> Result<()> {
    connection
        .pragma_update(None, "synchronous", "FULL")
        .map_err(sqlite_error("sync every observation store commit"))
}

/// Test stores live in throwaway directories. Tests kill processes but never
/// the machine, so waiting for the disk on every commit proves nothing.
#[cfg(any(test, feature = "test-support"))]
fn skip_disk_sync(connection: &Connection) -> Result<()> {
    connection
        .pragma_update(None, "synchronous", "OFF")
        .map_err(sqlite_error("set test observation store synchronous mode"))
}

/// Leave the `-wal` and `-shm` files in place when the last connection closes.
///
/// SQLite normally deletes both, so the next open has to create them, and a
/// store on a filesystem without free inodes could not be opened by the cleanup
/// that would free some. The size limit makes the last close truncate the kept
/// WAL to nothing, and keeps a burst from pinning its peak size.
fn keep_wal_files(connection: &Connection) -> Result<()> {
    const WAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
    connection
        .pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT_BYTES)
        .map_err(sqlite_error("limit observation store WAL size"))?;
    let mut keep: std::os::raw::c_int = 1;
    // SAFETY: the handle is live for the borrow, and SQLite reads and writes
    // only the integer. A database without a WAL ignores the request.
    unsafe {
        rusqlite::ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            std::ptr::from_mut(&mut keep).cast(),
        );
    }
    Ok(())
}

/// SQLite reports a WAL it could not create as "unable to open database file"
/// and retries read-only, which replaces the errno. Ask the directory instead.
fn classify_storage_exhaustion(path: &Path, error: crate::Error) -> crate::Error {
    if error.is_storage_exhausted() || wal_path(path).exists() {
        return error;
    }
    let probe = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")));
    match probe {
        Err(cause) if crate::error::io_error_is_storage_exhausted(&cause) => {
            crate::Error::storage_exhausted(
                format!("{}: {cause}", error.message),
                Some(format!("open observation store {}", path.display())),
            )
        }
        _ => error,
    }
}

/// Request incremental auto-vacuum so retention can return freed pages to the
/// filesystem (`PRAGMA incremental_vacuum`) without a full `VACUUM`. SQLite
/// can set this without a full `VACUUM` on an empty database before first
/// entering WAL mode. The pragma is applied only to a brand-new file: on an
/// auto-vacuum database SQLite rewrites header meta[6] in a write transaction,
/// which would turn every read-only open into a file mutation.
fn ensure_incremental_auto_vacuum(connection: &Connection) -> Result<()> {
    let page_count: i64 = connection
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(sqlite_error("read observation store page count"))?;
    if page_count > 0 {
        return Ok(());
    }
    connection
        .pragma_update(None, "auto_vacuum", "INCREMENTAL")
        .map_err(sqlite_error(
            "request observation store incremental auto-vacuum",
        ))
}

fn is_wal(connection: &Connection) -> Result<bool> {
    let mode: String = connection
        .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
        .map_err(sqlite_error("read observation store journal mode"))?;
    Ok(mode.eq_ignore_ascii_case("wal"))
}

/// Returns whether the store had to be switched to WAL.
fn ensure_wal_journal_mode(connection: &Connection) -> Result<bool> {
    if is_wal(connection)? {
        return Ok(false);
    }
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(sqlite_error("set observation store journal mode to WAL"))?;
    Ok(true)
}

/// Turn on the referential integrity this schema has always declared.
///
/// Unlike the journal pragmas above this is not best effort. `journal_mode`
/// can lose a race for the writer lock and degrade to different concurrency
/// behaviour; `foreign_keys` is pure per-connection state that cannot contend,
/// so a failure here means the connection is about to write under a
/// constraint set the schema claims and the database does not enforce. That is
/// the exact condition #11129 describes and it must not be recoverable by
/// carrying on.
///
/// The value is read back rather than assumed. `PRAGMA foreign_keys` is a
/// documented no-op inside a transaction and reports no error when it is
/// ignored, so "the statement succeeded" is not evidence the setting took.
fn enforce_foreign_keys(connection: &Connection) -> Result<()> {
    connection
        .pragma_update(None, "foreign_keys", true)
        .map_err(sqlite_error("enable observation store foreign keys"))?;
    if !foreign_keys_enforced(connection)? {
        return Err(crate::Error::internal_unexpected(
            "observation store could not enable PRAGMA foreign_keys, so the FOREIGN KEY(run_id) \
             REFERENCES runs(id) constraints this schema declares would not be enforced and \
             deleting a run would orphan its artifacts, findings and trace rows",
        ));
    }
    Ok(())
}

pub(crate) fn foreign_keys_enforced(connection: &Connection) -> Result<bool> {
    let enforced: i64 = connection
        .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))
        .map_err(sqlite_error(
            "read observation store foreign key enforcement",
        ))?;
    Ok(enforced == 1)
}

/// Open an existing observation store for a bounded metadata read.
///
/// This deliberately skips schema initialization and journal-mode configuration: both can
/// acquire writer locks even though the caller only needs persisted metadata.
pub(crate) fn open_readonly_connection(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| read_store_error(path, "open read-only observation store", error))?;
    connection
        .busy_handler(Some(super::read_only_busy_wait))
        .map_err(|error| read_store_error(path, "configure read-only observation store", error))?;
    Ok(connection)
}

/// Lock-free evidence about a store a read-only open found busy (#17410).
///
/// Everything here is read without SQLite: the journal mode from the file
/// header (bytes 18-19 are 1 for a rollback journal, 2 for WAL), the WAL and
/// shared-memory sidecars, and whether a writer holds the initialization
/// lock. `elapsed` distinguishes a spent busy budget from an immediate busy
/// result that never reached the busy handler (for example WAL recovery).
/// `None` when `error` is not a busy or locked result.
pub(crate) fn read_only_busy_evidence(
    path: &Path,
    elapsed: Duration,
    error: &rusqlite::Error,
) -> Option<serde_json::Value> {
    let rusqlite::Error::SqliteFailure(failure, _) = error else {
        return None;
    };
    if !super::is_transient_lock_error(error) {
        return None;
    }
    let sidecar = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        std::fs::metadata(PathBuf::from(name))
            .ok()
            .map(|metadata| metadata.len())
    };
    let mut header = [0u8; 20];
    let journal_mode = match std::fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut header))
    {
        Ok(()) => match (header[18], header[19]) {
            (1, 1) => "rollback",
            (2, 2) => "wal",
            _ => "unknown",
        },
        Err(_) => "no_header",
    };
    let initialization_lock_held = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.with_extension("sqlite.init.lock"))
        .ok()
        .and_then(|lock| lock.try_lock_exclusive().ok())
        .map(|acquired| !acquired);
    Some(serde_json::json!({
        "elapsed_ms": elapsed.as_millis() as u64,
        "budget_ms": super::SQLITE_READ_ONLY_TIMEOUT.as_millis() as u64,
        "extended_code": failure.extended_code,
        "journal_mode": journal_mode,
        "file_bytes": std::fs::metadata(path).ok().map(|metadata| metadata.len()),
        "wal_bytes": sidecar("-wal"),
        "shm_bytes": sidecar("-shm"),
        "initialization_lock_held": initialization_lock_held,
    }))
}

/// Open an existing store for a bounded scheduler write. This deliberately
/// avoids schema initialization, pragma maintenance, and artifact reconciliation: a
/// scheduler may only claim or terminalize its own durable work.
pub(crate) fn open_bounded_writer_connection(path: &Path) -> Result<Connection> {
    let connection = Connection::open(path).map_err(sqlite_error(format!(
        "open bounded observation scheduler store {}",
        path.display()
    )))?;
    super::install_control_plane_busy_wait(&connection)?;
    enforce_foreign_keys(&connection)?;
    Ok(connection)
}

/// Open a connection for best-effort store maintenance. It bypasses the normal
/// five-second busy handler so its explicit bounded retry is the whole wait.
pub(crate) fn open_maintenance_connection(path: &Path) -> Result<Connection> {
    let connection = Connection::open(path).map_err(sqlite_error(format!(
        "open observation maintenance store {}",
        path.display()
    )))?;
    connection
        .busy_timeout(Duration::ZERO)
        .map_err(sqlite_error(
            "configure observation maintenance busy timeout",
        ))?;
    enforce_foreign_keys(&connection)?;
    Ok(connection)
}

/// Busy-classified operation name for the read-only schema version check.
const READ_SCHEMA_VERSION_OPERATION: &str = "read observation store schema version";

pub(super) fn read_store_error(
    path: &Path,
    operation: &str,
    error: rusqlite::Error,
) -> crate::Error {
    if super::is_transient_lock_error(&error) {
        return crate::Error::observation_store_busy(
            path.to_string_lossy(),
            operation,
            super::SQLITE_READ_ONLY_TIMEOUT.as_millis() as u64,
        );
    }
    sqlite_error(format!("{operation} {}", path.display()))(error)
}

pub(super) fn current_schema_version(connection: &Connection) -> Result<i64> {
    read_schema_version(connection).map_err(sqlite_error("read current schema version"))
}

/// The recorded schema version, or 0 when `schema_migrations` is absent.
fn read_schema_version(connection: &Connection) -> rusqlite::Result<i64> {
    let recorded: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        [],
        |row| row.get(0),
    )?;
    if !recorded {
        return Ok(0);
    }
    connection.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )
}

fn migration_count(connection: &Connection) -> Result<i64> {
    if !table_exists(connection, "schema_migrations")? {
        return Ok(0);
    }

    connection
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .map_err(sqlite_error("count schema migrations"))
}

fn table_count(connection: &Connection) -> Result<i64> {
    connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .map_err(sqlite_error("count observation tables"))
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .map_err(sqlite_error(format!("check table {}", table)))?;
    Ok(count > 0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn store_filename_is_versioned_except_for_grandfathered_v33() {
        let filename = crate::paths::OBSERVATION_DB_FILENAME;
        if (SCHEMA_VERSION, filename) != (33, "homeboy-v32.sqlite") {
            assert_eq!(filename, format!("homeboy-v{SCHEMA_VERSION}.sqlite"));
        }
    }

    use super::*;

    #[test]
    fn initialized_store_reopens_while_another_handle_holds_the_init_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("observations.sqlite");
        drop(crate::observation::ObservationStore::open_initialized_at(&path).unwrap());
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.with_extension("sqlite.init.lock"))
            .unwrap();
        assert!(lock.try_lock_exclusive().unwrap());
        // Also exercise canonical aliases rather than just identical path strings.
        let alias = directory.path().join(".").join("observations.sqlite");
        crate::observation::ObservationStore::open_initialized_at(alias).unwrap();
    }

    #[test]
    fn read_only_busy_evidence_reads_the_store_without_sqlite() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("observations.sqlite");
        let busy = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(5), None);

        let missing =
            read_only_busy_evidence(&path, Duration::from_millis(3), &busy).expect("busy evidence");
        assert_eq!(missing["journal_mode"], "no_header");
        assert_eq!(missing["elapsed_ms"], 3);
        assert_eq!(missing["extended_code"], 5);

        let _connection = open_initialized_connection(&path).expect("open");
        let wal = read_only_busy_evidence(&path, Duration::ZERO, &busy).expect("busy evidence");
        assert_eq!(wal["journal_mode"], "wal");
        assert_eq!(wal["initialization_lock_held"], false);
        assert!(wal["wal_bytes"].is_u64(), "{wal}");

        let not_busy = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(1), None);
        assert!(read_only_busy_evidence(&path, Duration::ZERO, &not_busy).is_none());
    }

    /// An initializing open must persist WAL before it exposes the store.
    #[test]
    fn an_initializing_connection_applies_both_concurrency_pragmas() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("observations.sqlite");
        let synchronous = |connection: &Connection| -> i64 {
            connection
                .query_row("PRAGMA synchronous;", [], |row| row.get(0))
                .expect("read synchronous mode")
        };
        // NORMAL (1) is only corruption-safe in WAL mode, so a store that still
        // uses a rollback journal stays at FULL (2) until it is switched.
        let rollback = open_connection(&path).expect("open rollback store");
        assert!(!is_wal(&rollback).expect("read journal mode"));
        assert_eq!(synchronous(&rollback), 2);
        drop(rollback);

        // Test builds override the setting on the connections they hand out, so
        // initialize and reopen with the opener production uses (#21057).
        let first = initialize_store(&path, open_connection).expect("initialize");
        assert!(is_wal(&first).expect("read journal mode"));
        assert_eq!(synchronous(&first), 1);
        let reopened = open_connection(&path).expect("reopen");
        assert_eq!(synchronous(&reopened), 1);
    }

    #[test]
    fn wal_initialization_returns_real_lock_failures() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("observations.sqlite");
        let blocker = Connection::open(&path).expect("open blocker");
        blocker
            .execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE;")
            .expect("hold exclusive lock");
        let contender = Connection::open(&path).expect("open contender");
        contender
            .busy_timeout(Duration::ZERO)
            .expect("disable contender wait");

        let error =
            ensure_wal_journal_mode(&contender).expect_err("WAL setup must fail while locked");

        assert!(
            error.to_string().contains("database is locked"),
            "the concrete SQLite lock failure must be preserved: {error}"
        );
    }

    /// The pragma is the whole point of #11129: without it every
    /// `FOREIGN KEY(run_id) REFERENCES runs(id)` in this schema is decorative,
    /// because SQLite enforces foreign keys per connection and defaults them
    /// off. A real open has to leave the connection enforcing them.
    #[test]
    fn a_real_open_enforces_the_foreign_keys_the_schema_declares() {
        let directory = tempfile::tempdir().expect("temp dir");
        let connection =
            open_connection(&directory.path().join("observations.sqlite")).expect("open");

        assert!(
            foreign_keys_enforced(&connection).expect("read enforcement"),
            "the schema declares foreign keys, so the connection must enforce them"
        );
    }

    /// The schema a fresh store has at [`SCHEMA_VERSION`], captured with
    /// [`schema_snapshot`]. Each object's `sql` is kept verbatim so tests can
    /// also rebuild such a store. Regenerate it with
    /// `HOMEBOY_WRITE_SCHEMA_FIXTURE=1 cargo test -p homeboy-core --lib
    /// baseline_schema_matches_the_pinned_fixture` after an intended change.
    const SCHEMA_FIXTURE_PATH: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/observation-schema/v33-baseline-schema.json"
    );
    const V32_SCHEMA_FIXTURE: &str =
        include_str!("../../../tests/fixtures/observation-schema/v32-schema.sql");

    /// The baseline must match the pinned fixture exactly: every table,
    /// column (order, type, NOT NULL, default, primary-key position), foreign
    /// key, CHECK and UNIQUE constraint, index (columns, collation, direction,
    /// uniqueness, partial predicate) and trigger. `sql` text is compared after
    /// collapsing whitespace only. Any difference is a schema change, which
    /// needs a new [`SCHEMA_VERSION`].
    #[test]
    fn baseline_schema_matches_the_pinned_fixture() {
        let directory = tempfile::tempdir().expect("temp dir");
        let connection = open_initialized_connection(&directory.path().join("observations.sqlite"))
            .expect("create baseline store");
        if std::env::var_os("HOMEBOY_WRITE_SCHEMA_FIXTURE").is_some() {
            let mut snapshot = schema_snapshot(&connection);
            snapshot["schema_version"] = SCHEMA_VERSION.into();
            snapshot["recorded_versions"] = serde_json::json!([SCHEMA_VERSION]);
            std::fs::write(
                SCHEMA_FIXTURE_PATH,
                serde_json::to_string_pretty(&snapshot).unwrap() + "\n",
            )
            .expect("write schema fixture");
        }
        let fixture: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(SCHEMA_FIXTURE_PATH).expect("read schema fixture"),
        )
        .expect("schema fixture");
        assert_eq!(fixture["schema_version"], SCHEMA_VERSION);

        let mut expected = fixture.clone();
        let expected = expected.as_object_mut().expect("fixture object");
        expected.remove("schema_version");
        expected.remove("recorded_versions");
        let expected = normalize_snapshot(serde_json::Value::Object(expected.clone()));
        let actual = normalize_snapshot(schema_snapshot(&connection));

        assert_eq!(
            serde_json::to_string_pretty(&actual).unwrap(),
            serde_json::to_string_pretty(&expected).unwrap(),
            "the baseline schema drifted from the pinned fixture; bump SCHEMA_VERSION and regenerate it"
        );
        assert_eq!(recorded_versions(&connection), vec![SCHEMA_VERSION]);
    }

    /// A store recorded at an unsupported version is refused with an actionable
    /// error, and refusing it does not write anything to it.
    #[test]
    fn a_store_at_an_older_schema_version_is_refused() {
        for version in [1, 8, 20] {
            let directory = tempfile::tempdir().expect("temp dir");
            let path = directory.path().join("observations.sqlite");
            {
                let connection = Connection::open(&path).expect("create old store");
                seed_schema_version(&connection, version);
            }
            let before = store_fingerprint(&path);

            let error = match open_initialized_connection(&path) {
                Ok(_) => panic!("a version {version} store must be refused"),
                Err(error) => error,
            };

            assert_eq!(error.code, crate::ErrorCode::ConfigInvalidValue);
            assert!(
                error
                    .message
                    .contains(&format!("has schema version {version};")),
                "the error names the version it found: {}",
                error.message
            );
            assert!(
                error.message.contains(&path.display().to_string()),
                "the error names the store: {}",
                error.message
            );
            assert_eq!(error.details["found_schema_version"], version);
            assert_eq!(error.details["required_schema_version"], SCHEMA_VERSION);
            let hint = &error.hints.first().expect("actionable hint").message;
            assert!(
                hint.contains("Move or delete") && hint.contains(&path.display().to_string()),
                "the hint tells the operator how to recover: {hint}"
            );
            assert_eq!(
                store_fingerprint(&path),
                before,
                "refusing a version {version} store must not modify it"
            );
        }
    }

    /// #20938: reopening must not need the inodes cleanup is trying to free.
    #[test]
    fn closing_the_last_connection_keeps_an_empty_wal() {
        let root = tempfile::tempdir().expect("root");
        let path = root.path().join("homeboy.sqlite");
        drop(open_initialized_connection(&path).expect("open store"));

        let wal = std::fs::metadata(wal_path(&path)).expect("WAL survives the last close");
        assert_eq!(wal.len(), 0);
        assert!(path.with_extension("sqlite-shm").exists());
    }

    #[test]
    fn dev_build_refuses_default_store_migration_before_writing() {
        if homeboy_product_identity::is_release_build() {
            return;
        }
        crate::test_support::with_isolated_home(|home| {
            let _allow =
                crate::test_support::EnvVarGuard::unset("HOMEBOY_ALLOW_DEV_STORE_MIGRATION");
            #[cfg(windows)]
            let _app_data = crate::test_support::EnvVarGuard::set("LOCALAPPDATA", home.path());
            let default_dir = paths::default_homeboy_data().unwrap();
            assert!(default_dir.starts_with(home.path()));
            // A Cook attempt's default root is private; the operator's is named.
            let operator_dir = home.path().join("operator");
            let _operator = crate::test_support::EnvVarGuard::set(
                paths::COOK_OPERATOR_DATA_ROOT_ENV,
                &operator_dir,
            );
            for root in [&default_dir, &operator_dir] {
                std::fs::create_dir_all(root).unwrap();
                let path = paths::observation_db_in_root(root);
                let connection = Connection::open(&path).unwrap();
                seed_schema_version(&connection, PREVIOUS_SCHEMA_VERSION);
                drop(connection);
                let before = std::fs::read(&path).unwrap();

                let error = open_initialized_connection(&path).unwrap_err();
                assert!(error.message.contains("refused to migrate"));
                assert!(error.hints[0].message.contains("HOMEBOY_DATA_DIR"));
                assert!(error.hints[0]
                    .message
                    .contains("HOMEBOY_ALLOW_DEV_STORE_MIGRATION=1"));
                assert_eq!(std::fs::read(&path).unwrap(), before);

                let allow =
                    crate::test_support::EnvVarGuard::set("HOMEBOY_ALLOW_DEV_STORE_MIGRATION", "1");
                let migrated = open_initialized_connection(&path).unwrap();
                assert_eq!(current_schema_version(&migrated).unwrap(), SCHEMA_VERSION);
                drop(allow);

                // At the current schema it opens, but still changes neither
                // triggers nor rows that wait for a data repair.
                let foreign =
                    "CREATE TRIGGER foreign_trigger BEFORE UPDATE ON runs BEGIN SELECT 1; END;";
                migrated.execute_batch(foreign).unwrap();
                let before = store_fingerprint(&path);
                ensure_schema(&migrated, &path).unwrap();
                let error = crate::observation::ObservationStore::open_initialized_at(&path)
                    .err()
                    .expect("a pending data repair is refused");
                assert!(error.message.contains("refused to repair rows"));
                assert_eq!(store_fingerprint(&path), before);
            }
        });
    }

    #[test]
    fn v32_upgrade_preserves_event_visibility_receipts_and_terminal_payload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(crate::paths::OBSERVATION_DB_FILENAME);
        let old = Connection::open(&path).unwrap();
        seed_schema_version(&old, PREVIOUS_SCHEMA_VERSION);
        old.execute_batch(
            "INSERT INTO runs(id, kind, started_at, status) VALUES ('run', 'test', 'now', 'pass');
             INSERT INTO control_plane_event_appends
                 (rowid, run_id, idempotency_digest, request_digest, event_id, sequence,
                  event_json, durable_event_json, created_at)
             VALUES (10, 'run', printf('%064d', 1), printf('%064d', 11), 'run:event:1', 1,
                     NULL, '{\"kind\":\"run.cancelled\"}', 'now'),
                    (12, 'run', printf('%064d', 2), printf('%064d', 12), 'run:event:2', 2,
                     NULL, NULL, 'now'),
                    (14, 'run', printf('%064d', 3), printf('%064d', 13), 'run:event:3', 3,
                     '{\"kind\":\"run.transitioned\"}', '{\"kind\":\"run.transitioned\"}', 'now');
             INSERT INTO control_plane_action_claims
                 (run_id, idempotency_digest, request_digest, state, owner_pid, accepted_at,
                  effect_id, outbox_state, terminal_json, acknowledgement_json, audit_json)
             VALUES ('run', printf('%064d', 4), printf('%064d', 14), 'completed', 1, 'now',
                     'effect', 'terminal', '{\"acknowledgement\":{\"result\":\"report\"},\"audit\":{}}',
                     '{\"result\":\"report\"}', '{}');
             INSERT INTO daemon_jobs VALUES ('job', 'running', 1, 0, 0, '{}');",
        ).unwrap();
        drop(old);

        let upgraded = open_initialized_connection(&path).unwrap();
        assert_eq!(recorded_versions(&upgraded), vec![32, 33]);
        let fresh = Connection::open_in_memory().unwrap();
        ensure_schema(&fresh, &path).unwrap();
        assert_eq!(
            normalize_snapshot(schema_snapshot(&upgraded)),
            normalize_snapshot(schema_snapshot(&fresh))
        );
        let events = query_rows(&upgraded, "SELECT rowid, request_digest, event_json, in_window, durable FROM control_plane_event_appends ORDER BY sequence", None);
        assert_eq!(
            events,
            vec![
                serde_json::json!({"rowid":10,"request_digest":format!("{:064}",11),"event_json":r#"{"kind":"run.cancelled"}"#,"in_window":0,"durable":1}),
                serde_json::json!({"rowid":12,"request_digest":format!("{:064}",12),"event_json":null,"in_window":0,"durable":0}),
                serde_json::json!({"rowid":14,"request_digest":format!("{:064}",13),"event_json":r#"{"kind":"run.transitioned"}"#,"in_window":1,"durable":1}),
            ]
        );
        let report: String = upgraded.query_row("SELECT json_extract(terminal_json, '$.acknowledgement.result') FROM control_plane_action_claims WHERE effect_id = 'effect'", [], |row| row.get(0)).unwrap();
        assert_eq!(report, "report");
        assert_eq!(
            upgraded
                .query_row(
                    "SELECT status FROM daemon_jobs WHERE job_id = 'job'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "running"
        );
        assert!(query_rows(&upgraded, "PRAGMA foreign_key_check", None).is_empty());
    }

    /// Tables without a version record are not an empty store either.
    #[test]
    fn an_unversioned_store_with_tables_is_refused() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("observations.sqlite");
        Connection::open(&path)
            .expect("create unversioned store")
            .execute_batch("CREATE TABLE runs (id TEXT PRIMARY KEY);")
            .expect("seed unversioned table");

        let error = match open_initialized_connection(&path) {
            Ok(_) => panic!("an unversioned store must be refused"),
            Err(error) => error,
        };

        assert!(
            error.message.contains("has an unversioned schema"),
            "{}",
            error.message
        );
        assert!(error.details["found_schema_version"].is_null());
        assert!(
            !error.hints.is_empty(),
            "the refusal carries a recovery hint"
        );
    }

    /// A store already at the current version, with its rows, opens without a
    /// single change.
    #[test]
    fn a_store_at_the_current_version_opens_unchanged() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("observations.sqlite");
        {
            let connection = Connection::open(&path).expect("create current store");
            ensure_schema(&connection, &path).expect("create current store");
            connection
                .execute_batch(
                    "INSERT INTO runs(id, kind, started_at, status) \
                     VALUES ('kept', 'test', '2026-01-01T00:00:00Z', 'pass'); \
                     INSERT INTO artifacts(id, run_id, kind, path, created_at) \
                     VALUES ('artifact', 'kept', 'log', '/kept', '2026-01-01T00:00:00Z');",
                )
                .expect("seed current store");
        }
        let before = store_fingerprint(&path);

        let connection = open_initialized_connection(&path).expect("open current store");
        let status = status_for_open_connection(&connection, path.clone(), true).expect("status");
        drop(connection);

        assert_eq!(status.schema_version, SCHEMA_VERSION);
        assert_eq!(status.migration_count, 1);
        assert_eq!(store_fingerprint(&path), before);
    }

    /// #21233: a trigger from a build that was never released refused finished
    /// Cooks until someone dropped it by hand.
    #[test]
    fn opening_a_store_leaves_exactly_the_declared_triggers() {
        use super::super::run_payload_migration::REPAIRED_VERSION;
        use crate::observation::ObservationStore;

        let root = tempfile::tempdir().unwrap();
        // A process verifies each path once, so a moved store is opened the way
        // the next process opens it.
        let moves = std::cell::Cell::new(0);
        let relocate = |path: &Path| {
            moves.set(moves.get() + 1);
            let directory = root.path().join(format!("process-{}", moves.get()));
            std::fs::rename(path.parent().unwrap(), &directory).unwrap();
            directory.join("observations.sqlite")
        };
        let triggers = |connection: &Connection| {
            query_rows(
                connection,
                "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' ORDER BY name",
                None,
            )
        };

        // A store that has been through the row repairs and the job store has
        // every trigger any module declares.
        std::fs::create_dir(root.path().join("created")).unwrap();
        let path = root.path().join("created/observations.sqlite");
        let store = ObservationStore::open_initialized_at(&path).unwrap();
        drop(store);
        let raw = Connection::open(&path).unwrap();
        raw.pragma_update(None, "user_version", 5).unwrap();
        drop(ObservationStore::open_initialized_at(&path).unwrap());
        drop(crate::api_jobs::JobStore::open(&path).unwrap());
        let declared = triggers(&raw);
        for prefix in ["runs_mission_", "runs_keep_", "daemon_terminal_"] {
            assert!(declared
                .iter()
                .any(|trigger| trigger["name"].as_str().unwrap().starts_with(prefix)));
        }

        raw.execute_batch(
            "CREATE TRIGGER runs_metadata_cap_insert BEFORE INSERT ON runs
             WHEN octet_length(NEW.metadata_json) > 262144
             BEGIN SELECT RAISE(ABORT, 'run_metadata_too_large:$'); END;
             CREATE TRIGGER runs_metadata_cap_update BEFORE UPDATE OF metadata_json ON runs
             WHEN octet_length(NEW.metadata_json) > 262144
             BEGIN SELECT RAISE(ABORT, 'run_metadata_too_large:$'); END;
             CREATE TABLE operator_notes (body TEXT);
             CREATE TRIGGER operator_notes_kept AFTER INSERT ON operator_notes
             BEGIN SELECT 1; END;
             INSERT INTO runs(id, kind, started_at, status)
             VALUES ('cook', 'agent-task', '2026-01-01T00:00:00Z', 'pass');",
        )
        .unwrap();
        // The document fits the cap until a keep-trigger adds a typed field.
        let mut document = serde_json::json!({"agent_task_run": {
            "run_id": "cook", "metadata": {"cook_id": "cook", "cook_attempt": 1}, "fill": ""}});
        let room = super::super::metadata_payloads::RUN_METADATA_CAP - document.to_string().len();
        document["agent_task_run"]["fill"] = "x".repeat(room).into();
        let write = |connection: &Connection| {
            connection.execute(
                "UPDATE runs SET metadata_json = ?1 WHERE id = 'cook'",
                [document.to_string()],
            )
        };
        let refused = write(&raw).unwrap_err().to_string();
        assert!(refused.contains("run_metadata_too_large:$"), "{refused}");
        drop(raw);

        let path = relocate(&path);
        let store = ObservationStore::open_initialized_at(&path).unwrap();
        drop(store);
        let raw = Connection::open(&path).unwrap();
        write(&raw).expect("the leftover cap no longer refuses the write");
        let mut expected = declared.clone();
        expected.push(serde_json::json!({
            "name": "operator_notes_kept",
            "sql": "CREATE TRIGGER operator_notes_kept AFTER INSERT ON operator_notes\n             BEGIN SELECT 1; END",
        }));
        expected.sort_by_key(|trigger| trigger["name"].to_string());
        assert_eq!(triggers(&raw), expected);
        drop(raw);

        // With nothing to repair, opening does not wait for another writer.
        let path = relocate(&path);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        drop(open_initialized_connection(&path).unwrap());
        writer.execute_batch("ROLLBACK").unwrap();

        // A newer Homeboy's triggers are its own, whether it moved the data
        // repair level or the schema version.
        writer
            .execute_batch("CREATE TRIGGER newer_release AFTER INSERT ON runs BEGIN SELECT 1; END;")
            .unwrap();
        writer
            .pragma_update(None, "user_version", REPAIRED_VERSION + 1)
            .unwrap();
        drop(writer);
        let path = relocate(&path);
        let before = store_fingerprint(&path);
        drop(open_initialized_connection(&path).unwrap());
        assert_eq!(store_fingerprint(&path), before);
        let raw = Connection::open(&path).unwrap();
        raw.pragma_update(None, "user_version", REPAIRED_VERSION)
            .unwrap();
        raw.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, 'newer')",
            [SCHEMA_VERSION + 1],
        )
        .unwrap();
        drop(raw);
        let path = relocate(&path);
        let before = store_fingerprint(&path);
        let error = open_initialized_connection(&path).unwrap_err();
        assert_eq!(error.code, crate::ErrorCode::ObservationStoreNewerSchema);
        assert_eq!(store_fingerprint(&path), before);
    }

    fn seed_schema_version(connection: &Connection, version: i64) {
        connection.execute_batch(V32_SCHEMA_FIXTURE).unwrap();
        connection
            .execute(
                "INSERT INTO schema_migrations(version, applied_at) VALUES (?1, 'fixture')",
                [version],
            )
            .unwrap();
    }

    /// Everything observable about a store: its schema, its version records,
    /// and every row of every table.
    fn store_fingerprint(path: &Path) -> serde_json::Value {
        let connection =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("inspect");
        let mut snapshot = schema_snapshot(&connection);
        let tables: Vec<String> = snapshot["tables"]
            .as_object()
            .expect("tables")
            .keys()
            .cloned()
            .collect();
        let mut contents = serde_json::Map::new();
        for table in tables {
            // Some tables are WITHOUT ROWID, so order rows by their content.
            let mut rows = query_rows(&connection, &format!("SELECT * FROM \"{table}\""), None);
            rows.sort_by_key(|row| row.to_string());
            contents.insert(table.clone(), rows.into());
        }
        snapshot["contents"] = contents.into();
        snapshot
    }

    fn recorded_versions(connection: &Connection) -> Vec<i64> {
        connection
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// Collapse whitespace in every `sql` text; nothing else is normalized.
    fn normalize_snapshot(mut snapshot: serde_json::Value) -> serde_json::Value {
        for object in snapshot["objects"].as_array_mut().expect("objects") {
            if let Some(sql) = object["sql"].as_str() {
                object["sql"] = sql.split_whitespace().collect::<Vec<_>>().join(" ").into();
            }
        }
        snapshot
    }

    /// Structural snapshot of every schema object SQLite knows about.
    fn schema_snapshot(connection: &Connection) -> serde_json::Value {
        let objects = query_rows(
            connection,
            "SELECT type, name, tbl_name, sql FROM sqlite_master \
             WHERE name NOT LIKE 'sqlite_%' OR type = 'index' ORDER BY type, name",
            None,
        );
        let mut tables = serde_json::Map::new();
        let mut indexes = serde_json::Map::new();
        for object in &objects {
            let name = object["name"].as_str().unwrap();
            match object["type"].as_str().unwrap() {
                "table" => {
                    tables.insert(
                        name.to_string(),
                        serde_json::json!({
                            "columns": query_rows(connection, "SELECT * FROM pragma_table_xinfo(?1) ORDER BY cid", Some(name)),
                            "foreign_keys": query_rows(connection, "SELECT * FROM pragma_foreign_key_list(?1) ORDER BY id, seq", Some(name)),
                            "indexes": query_rows(connection, "SELECT name, \"unique\", origin, partial FROM pragma_index_list(?1) ORDER BY name", Some(name)),
                        }),
                    );
                }
                "index" => {
                    indexes.insert(
                        name.to_string(),
                        serde_json::json!({
                            "columns": query_rows(connection, "SELECT * FROM pragma_index_xinfo(?1) ORDER BY seqno", Some(name)),
                        }),
                    );
                }
                _ => {}
            }
        }
        serde_json::json!({ "objects": objects, "tables": tables, "indexes": indexes })
    }

    fn query_rows(connection: &Connection, sql: &str, arg: Option<&str>) -> Vec<serde_json::Value> {
        let mut statement = connection.prepare(sql).unwrap();
        let names: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        let map = |row: &rusqlite::Row<'_>| {
            let mut object = serde_json::Map::new();
            for (index, name) in names.iter().enumerate() {
                let value = match row.get_ref(index)? {
                    rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                    rusqlite::types::ValueRef::Integer(value) => value.into(),
                    rusqlite::types::ValueRef::Real(value) => value.into(),
                    rusqlite::types::ValueRef::Text(value) => {
                        String::from_utf8_lossy(value).into_owned().into()
                    }
                    rusqlite::types::ValueRef::Blob(_) => "<blob>".into(),
                };
                object.insert(name.clone(), value);
            }
            Ok(serde_json::Value::Object(object))
        };
        match arg {
            Some(arg) => statement.query_map([arg], map),
            None => statement.query_map([], map),
        }
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }
}
