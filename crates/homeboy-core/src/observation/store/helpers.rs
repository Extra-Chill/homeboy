use std::fs;
use std::path::{Component, Path, PathBuf};

use super::*;

/// Every table that declares `FOREIGN KEY(run_id) REFERENCES runs(id)`.
///
/// A run row must never be deleted while a row that references it survives.
/// With `PRAGMA foreign_keys` on (#11129) that is enforced rather than merely
/// intended, so a delete path that forgets a table now fails loudly instead of
/// leaving orphans behind. The list is asserted against the live schema in
/// `store_test`, so adding another child table without adding it here breaks a
/// test rather than a database.
pub(crate) const RUN_OWNED_CHILD_TABLES: [&str; 7] = [
    "artifacts",
    "control_plane_action_claims",
    "control_plane_event_appends",
    "control_plane_work_intents",
    "findings",
    "trace_spans",
    "trace_runs",
];

pub(crate) fn validate_required(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::validation_invalid_argument(
            field,
            "value cannot be empty",
            None,
            None,
        ));
    }
    Ok(())
}

pub(crate) fn ensure_identical<T: PartialEq>(
    kind: &str,
    id: &str,
    existing: &T,
    incoming: &T,
) -> Result<()> {
    if existing == incoming {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        format!("{kind}.id"),
        format!("existing {kind} record conflicts with imported bundle record: {id}"),
        Some(id.to_string()),
        None,
    ))
}

pub(crate) fn serialize_metadata(metadata_json: &serde_json::Value) -> Result<String> {
    serde_json::to_string(metadata_json).map_err(|e| {
        Error::internal_json(e.to_string(), Some("serialize run metadata".to_string()))
    })
}

pub(crate) fn with_run_context_metadata(
    mut metadata: serde_json::Value,
    context: &RunContext,
) -> serde_json::Value {
    let owner = serde_json::json!({
        "pid": std::process::id(),
        "recorded_at": chrono::Utc::now().to_rfc3339(),
    });

    let mut additions = vec![("homeboy_run_owner".to_string(), owner)];
    if let Some(source_snapshot) = &context.provenance.source_snapshot {
        additions.push(("source_snapshot".to_string(), source_snapshot.clone()));
    }
    if let Some(lab_offload) = &context.provenance.lab_offload {
        additions.push(("lab_offload".to_string(), lab_offload.clone()));
    } else if crate::parsed_command_preflight::captured_result().is_some_and(|result| {
        result.placement.override_authorization.authorized
            && matches!(
                result.input.lab_route,
                crate::parsed_command_preflight::LabRouteIntent::Supported { automatic: true }
            )
    }) {
        additions.push((
            "lab_offload".to_string(),
            serde_json::json!({
                "schema": crate::execution_contract::EXECUTION_CONTRACT.lab_offload.metadata_schema,
                "source": "explicit",
                "status": "skipped",
                "fallback_reason": "placement_local_override",
            }),
        ));
    }
    if let Some(preview) = &context.provenance.preview {
        additions.push(("preview".to_string(), preview.clone()));
    }
    if let Some(artifact_mirror) = &context.provenance.artifact_mirror {
        additions.push(("artifact_mirror".to_string(), artifact_mirror.clone()));
    }

    let target = if metadata.is_object() {
        &mut metadata
    } else {
        metadata = serde_json::json!({
            "homeboy_original_metadata": metadata,
        });
        &mut metadata
    };

    if let Some(object) = target.as_object_mut() {
        for (key, value) in additions {
            object.insert(key, value);
        }
    }

    metadata
}

pub(crate) fn parse_metadata(raw: String) -> rusqlite::Result<serde_json::Value> {
    serde_json::from_str(&raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            raw.len(),
            rusqlite::types::Type::Text,
            Box::new(e),
        )
    })
}

pub(crate) fn row_to_run_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRecord> {
    Ok(RunRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        component_id: row.get(2)?,
        started_at: row.get(3)?,
        finished_at: row.get(4)?,
        status: row.get(5)?,
        command: row.get(6)?,
        cwd: row.get(7)?,
        homeboy_version: row.get(8)?,
        git_sha: row.get(9)?,
        rig_id: row.get(10)?,
        metadata_json: parse_metadata(row.get(11)?)?,
    })
}

pub(crate) fn row_to_artifact_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArtifactRecord> {
    row_to_artifact_record_at(row, 0)
}

pub(crate) fn row_to_artifact_record_at(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<ArtifactRecord> {
    let artifact_type: String = row.get(offset + 3)?;
    let path: String = row.get(offset + 4)?;
    let url: Option<String> = row.get(offset + 5)?;
    let viewer_links_json: String = row.get(offset + 8)?;
    let viewer_links = serde_json::from_str(&viewer_links_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            offset + 8,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    let metadata_json = parse_metadata(row.get(offset + 12)?)?;
    let metadata_url = |key: &str| {
        metadata_json
            .get(key)
            .and_then(|value| value.as_str())
            .map(ToString::to_string)
    };
    Ok(ArtifactRecord {
        id: row.get(offset)?,
        run_id: row.get(offset + 1)?,
        kind: row.get(offset + 2)?,
        artifact_type: artifact_type.clone(),
        path: path.clone(),
        url: url
            .or_else(|| (artifact_type == "url").then_some(path.clone()))
            .or_else(|| metadata_url("url")),
        public_url: row
            .get::<_, Option<String>>(offset + 6)?
            .or_else(|| metadata_url("public_url")),
        viewer_url: row
            .get::<_, Option<String>>(offset + 7)?
            .or_else(|| metadata_url("viewer_url")),
        viewer_links,
        sha256: row.get(offset + 9)?,
        size_bytes: row.get(offset + 10)?,
        mime: row.get(offset + 11)?,
        metadata_json,
        created_at: row.get(offset + 13)?,
    })
}

pub(crate) fn row_to_run_artifact_record(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<RunArtifactRecord> {
    Ok(RunArtifactRecord {
        run: row_to_run_record(row)?,
        artifact: row_to_artifact_record_at(row, 12)?,
    })
}

pub(crate) fn row_to_artifact_cleanup_candidate(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<ArtifactCleanupCandidateRecord> {
    Ok(ArtifactCleanupCandidateRecord {
        artifact: row_to_artifact_record(row)?,
        run_kind: row.get(14)?,
        component_id: row.get(15)?,
        run_started_at: row.get(16)?,
        run_status: row.get(17)?,
    })
}

pub(crate) fn row_to_trace_span_record(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<TraceSpanRecord> {
    Ok(TraceSpanRecord {
        id: row.get(0)?,
        run_id: row.get(1)?,
        span_id: row.get(2)?,
        status: row.get(3)?,
        duration_ms: row.get(4)?,
        from_event: row.get(5)?,
        to_event: row.get(6)?,
        metadata_json: parse_metadata(row.get(7)?)?,
    })
}

/// Run the joined run-artifact `query_map` on a prepared statement with the
/// given `params` and collect the rows, using the shared error contexts.
pub(crate) fn query_run_artifact_records(
    statement: &mut rusqlite::Statement<'_>,
    params: impl rusqlite::Params,
) -> Result<Vec<RunArtifactRecord>> {
    let rows = statement
        .query_map(params, row_to_run_artifact_record)
        .map_err(sqlite_error("list joined run artifact records"))?;
    collect_rows(rows, "collect joined run artifact records")
}

pub(crate) fn collect_rows<T>(
    rows: rusqlite::MappedRows<'_, impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>>,
    context: &'static str,
) -> Result<Vec<T>> {
    let mut records = Vec::new();
    for row in rows {
        records.push(row.map_err(sqlite_error(context))?);
    }
    Ok(records)
}

#[cfg(test)]
pub(crate) fn persisted_artifact_path(
    run_id: &str,
    artifact_id: &str,
    source: &Path,
) -> Result<PathBuf> {
    persisted_artifact_path_at(&crate::paths::artifact_root()?, run_id, artifact_id, source)
}

pub(crate) fn persisted_artifact_path_at(
    artifact_root: &Path,
    run_id: &str,
    artifact_id: &str,
    source: &Path,
) -> Result<PathBuf> {
    validate_artifact_path_component("run_id", run_id)?;
    validate_artifact_path_component("artifact_id", artifact_id)?;
    let file_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(|name| format!("{artifact_id}-{name}"))
        .unwrap_or_else(|| artifact_id.to_string());
    Ok(artifact_root.join(run_id).join(file_name))
}

fn validate_artifact_path_component(field: &str, value: &str) -> Result<()> {
    if !matches!(
        Path::new(value).components().next(),
        Some(Component::Normal(_))
    ) || Path::new(value).components().count() != 1
    {
        return Err(Error::validation_invalid_argument(
            field,
            format!("{field} must be a single path component"),
            Some(value.to_string()),
            None,
        ));
    }
    Ok(())
}

pub(crate) fn copy_artifact_file(source: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some(format!("create artifact directory {}", parent.display())),
            )
        })?;
        let metadata = fs::symlink_metadata(parent).map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some(format!("inspect artifact directory {}", parent.display())),
            )
        })?;
        if metadata.file_type().is_symlink() {
            return Err(Error::validation_invalid_argument(
                "path",
                format!(
                    "artifact directory parent is a symlink: {}",
                    parent.display()
                ),
                Some(parent.display().to_string()),
                None,
            ));
        }
    }
    fs::copy(source, target).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!(
                "persist artifact {} to {}",
                source.display(),
                target.display()
            )),
        )
    })?;
    Ok(())
}

/// Reserve a new target directory before copying so a failed publication can
/// remove only the tree created by this invocation.
pub(crate) fn copy_artifact_directory(source: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some(format!("create artifact directory {}", parent.display())),
            )
        })?;
        let metadata = fs::symlink_metadata(parent).map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some(format!("inspect artifact directory {}", parent.display())),
            )
        })?;
        if metadata.file_type().is_symlink() {
            return Err(Error::validation_invalid_argument(
                "path",
                format!(
                    "artifact directory parent is a symlink: {}",
                    parent.display()
                ),
                Some(parent.display().to_string()),
                None,
            ));
        }
    }
    fs::create_dir(target).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!("reserve artifact directory {}", target.display())),
        )
    })?;
    if let Err(error) = copy_artifact_directory_contents(source, target) {
        fs::remove_dir_all(target).ok();
        return Err(error);
    }
    Ok(())
}

fn copy_artifact_directory_contents(source: &Path, target: &Path) -> Result<()> {
    for entry in fs::read_dir(source).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!("read artifact directory {}", source.display())),
        )
    })? {
        let entry = entry.map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some(format!(
                    "read artifact directory entry {}",
                    source.display()
                )),
            )
        })?;
        let entry_source = entry.path();
        let entry_target = target.join(entry.file_name());
        let entry_type = entry.file_type().map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some(format!(
                    "read artifact entry type {}",
                    entry_source.display()
                )),
            )
        })?;
        if entry_type.is_dir() {
            fs::create_dir(&entry_target).map_err(|e| {
                Error::internal_io(
                    e.to_string(),
                    Some(format!(
                        "create artifact directory {}",
                        entry_target.display()
                    )),
                )
            })?;
            copy_artifact_directory_contents(&entry_source, &entry_target)?;
        } else if entry_type.is_file() {
            copy_artifact_file(&entry_source, &entry_target)?;
        } else {
            return Err(Error::validation_invalid_argument(
                "path",
                format!(
                    "artifact directory contains unsupported entry: {}",
                    entry_source.display()
                ),
                Some(entry_source.display().to_string()),
                None,
            ));
        }
    }
    Ok(())
}

pub(crate) fn sqlite_error(context: impl Into<String>) -> impl FnOnce(rusqlite::Error) -> Error {
    let context = context.into();
    move |error| {
        // The observation store is the writer whose failure produced the
        // #10603 deadlock: cleanup could not plan because opening the store
        // needs an inode for its journal. Collapsing SQLITE_FULL into
        // `internal.unexpected` is what made that unreadable, and what stopped
        // any caller from degrading to a store-free path (#11127).
        if sqlite_error_is_storage_exhausted(&error) {
            return Error::storage_exhausted(
                error.to_string(),
                Some(format!("SQLite observation store: {context}")),
            );
        }
        Error::internal_unexpected(format!(
            "SQLite observation store error: {context}: {error}"
        ))
    }
}

/// Whether a SQLite failure reports an out-of-capacity filesystem.
///
/// `SQLITE_FULL` is the direct signal. `SQLITE_IOERR` is checked through the
/// message because SQLite reports an underlying `ENOSPC` from a journal or WAL
/// write as a generic IO error with the operating-system text attached — which
/// is exactly the write that fails first when inodes run out.
pub(crate) fn sqlite_error_is_storage_exhausted(error: &rusqlite::Error) -> bool {
    use rusqlite::ffi::ErrorCode;
    match error {
        rusqlite::Error::SqliteFailure(inner, message) => {
            matches!(inner.code, ErrorCode::DiskFull)
                || message
                    .as_deref()
                    .is_some_and(crate::error::message_reports_storage_exhaustion)
        }
        _ => false,
    }
}

/// Number of attempts (1 initial + retries) used for transient-lock recovery.
pub(crate) const SQLITE_WRITE_MAX_ATTEMPTS: u32 = 6;
/// Base backoff between retries; doubles each attempt (25, 50, 100, 200, ...ms).
pub(crate) const SQLITE_WRITE_BASE_BACKOFF_MS: u64 = 25;
/// Shared wait for connections that admit observation-store writes.
///
/// A busy writer slot is contention, not failure: on a large store a competing
/// writer can hold the slot for many seconds, and a fixed 10s budget turned
/// that wait into terminal Cook failures (#17381). Writers queue for the
/// shared substrate deadline instead. SQLite never invokes the busy handler
/// where waiting could deadlock, so the wait ends when the slot frees.
/// Installed when connections open, so a failed admission leaks no state.
pub(crate) const SQLITE_CONTROL_PLANE_WRITE_TIMEOUT: std::time::Duration =
    crate::substrate_wait::SUBSTRATE_WAIT_DEADLINE;

const PHASE_WRITE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

thread_local! {
    static PHASE_WRITE_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    #[cfg(test)]
    static WRITE_WAIT_OVERRIDE: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
}

/// Share one contention budget across the connection open and all SQLite
/// busy episodes of a best-effort phase write.
pub(crate) fn with_phase_write_deadline<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::time::Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PHASE_WRITE_DEADLINE.with(|cell| cell.set(self.0));
        }
    }
    let deadline = std::time::Instant::now() + PHASE_WRITE_WAIT;
    let _restore = Restore(PHASE_WRITE_DEADLINE.with(|cell| {
        cell.replace(Some(
            cell.get().map_or(deadline, |outer| outer.min(deadline)),
        ))
    }));
    operation()
}

pub(super) fn phase_write_deadline() -> Option<std::time::Instant> {
    PHASE_WRITE_DEADLINE.with(std::cell::Cell::get)
}

/// Shorten the normal writer wait so tests can exercise exhaustion.
#[cfg(test)]
pub(crate) fn with_write_wait<T>(budget: std::time::Duration, operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::time::Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WRITE_WAIT_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(WRITE_WAIT_OVERRIDE.with(|cell| cell.replace(Some(budget))));
    operation()
}

/// The writer wait in force on this thread.
pub(crate) fn control_plane_write_wait() -> std::time::Duration {
    if phase_write_deadline().is_some() {
        return PHASE_WRITE_WAIT;
    }
    #[cfg(test)]
    if let Some(budget) = WRITE_WAIT_OVERRIDE.with(std::cell::Cell::get) {
        return budget;
    }
    SQLITE_CONTROL_PLANE_WRITE_TIMEOUT
}

/// Bounded wait for read-only inspection connections. Inspection must give up
/// well before a writer would, so status stays responsive under contention.
pub(crate) const SQLITE_READ_ONLY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(750);

/// Install the [`SQLITE_CONTROL_PLANE_WRITE_TIMEOUT`] busy wait, measured in
/// wall-clock time.
///
/// SQLite's built-in `busy_timeout` sums its *requested* sleeps, not elapsed
/// time. Sleeps overshoot (macOS timer coalescing adds ~10%), so a nominal 10s wait
/// really lasts longer and can outlive a competing writer it was meant to give
/// up on. This handler checks the real deadline before every sleep.
pub(crate) fn install_control_plane_busy_wait(connection: &rusqlite::Connection) -> Result<()> {
    connection
        .busy_handler(Some(control_plane_busy_wait))
        .map_err(sqlite_error("configure observation store busy wait"))
}

fn control_plane_busy_wait(attempt: i32) -> bool {
    wall_clock_busy_wait(attempt, control_plane_write_wait())
}

/// [`SQLITE_READ_ONLY_TIMEOUT`] busy wait, measured in wall-clock time for the
/// same reason as [`install_control_plane_busy_wait`]. On a loaded host each of
/// `busy_timeout`'s ~20 short sleeps oversleeps by the time it takes to be
/// rescheduled, so a nominal 750ms read wait overran its bound (#14832).
pub(crate) fn read_only_busy_wait(attempt: i32) -> bool {
    wall_clock_busy_wait(attempt, SQLITE_READ_ONLY_TIMEOUT)
}

fn wall_clock_busy_wait(attempt: i32, budget: std::time::Duration) -> bool {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    // SQLite calls the handler on the blocked thread with `attempt == 0` at the
    // start of each busy episode, so a thread-local marks that episode's start.
    thread_local!(static EPISODE_STARTED: Cell<Option<Instant>> = const { Cell::new(None) });
    const BACKOFF_MS: [u64; 7] = [1, 2, 5, 10, 25, 50, 100];

    let now = Instant::now();
    let started = EPISODE_STARTED.with(|started| {
        if attempt == 0 || started.get().is_none() {
            started.set(Some(now));
        }
        started.get().unwrap_or(now)
    });
    let deadline = started + budget;
    let deadline = phase_write_deadline().map_or(deadline, |bound| bound.min(deadline));
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return false;
    }
    let step = BACKOFF_MS[usize::try_from(attempt)
        .unwrap_or(0)
        .min(BACKOFF_MS.len() - 1)];
    std::thread::sleep(remaining.min(Duration::from_millis(step)));
    true
}
/// Begin a control-plane write using the connection's canonical bounded
/// SQLite busy handler and RAII transaction ownership. `BEGIN IMMEDIATE`
/// acquires the single-writer slot before any reads, so SQLite never promotes
/// a stale read snapshot into a write transaction. The returned transaction
/// rolls back on drop, including when a later decision or commit fails.
pub(crate) fn begin_control_plane_write<'conn>(
    connection: &'conn rusqlite::Connection,
    operation: &str,
) -> Result<TimedWrite<'conn>> {
    use std::time::Instant;

    let started = Instant::now();
    rusqlite::Transaction::new_unchecked(connection, rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| {
            if is_transient_lock_error(&error) {
                super::write_health::record(
                    connection,
                    serde_json::json!({
                        "event": "observation.writer_contention", "operation": operation,
                        "waited_ms": started.elapsed().as_millis(),
                    }),
                );
                sqlite_error(format!(
                    "{operation} (writer admission exhausted; elapsed {}ms of {}ms budget)",
                    started.elapsed().as_millis(),
                    control_plane_write_wait().as_millis()
                ))(error)
            } else {
                sqlite_error(operation)(error)
            }
        })
        .map(|transaction| TimedWrite {
            transaction: Some(transaction),
            connection,
            operation: operation.to_string(),
            started: Instant::now(),
            initial_changes: connection.total_changes(),
            initial_bytes: cache_write_bytes(connection),
        })
}

/// Writer-slot timing starts after admission and ends after commit or rollback.
#[derive(Debug)]
pub(crate) struct TimedWrite<'a> {
    transaction: Option<rusqlite::Transaction<'a>>,
    connection: &'a rusqlite::Connection,
    operation: String,
    started: std::time::Instant,
    initial_changes: u64,
    initial_bytes: u64,
}

impl<'a> std::ops::Deref for TimedWrite<'a> {
    type Target = rusqlite::Transaction<'a>;
    fn deref(&self) -> &Self::Target {
        self.transaction.as_ref().expect("active transaction")
    }
}

impl<'a> TimedWrite<'a> {
    pub(crate) fn observe(
        transaction: rusqlite::Transaction<'a>,
        connection: &'a rusqlite::Connection,
        operation: &str,
    ) -> Self {
        Self {
            transaction: Some(transaction),
            connection,
            operation: operation.into(),
            started: std::time::Instant::now(),
            initial_changes: connection.total_changes(),
            initial_bytes: cache_write_bytes(connection),
        }
    }
    pub fn rollback(mut self) -> rusqlite::Result<()> {
        self.transaction
            .take()
            .expect("active transaction")
            .rollback()
    }
    pub fn commit(mut self) -> rusqlite::Result<()> {
        self.transaction
            .take()
            .expect("active transaction")
            .commit()
    }
}

// SQLite reports pages flushed by this connection, including WAL writes.
fn cache_write_bytes(connection: &rusqlite::Connection) -> u64 {
    let mut current = 0;
    let mut highwater = 0;
    // SAFETY: the connection owns this handle and this call does not retain it.
    let status = unsafe {
        rusqlite::ffi::sqlite3_db_status(
            connection.handle(),
            rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE,
            &mut current,
            &mut highwater,
            0,
        )
    };
    let page_size: u64 = connection
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .unwrap_or(0);
    if status == rusqlite::ffi::SQLITE_OK {
        (current.max(0) as u64) * page_size
    } else {
        0
    }
}

impl Drop for TimedWrite<'_> {
    fn drop(&mut self) {
        drop(self.transaction.take());
        if self.started.elapsed() >= std::time::Duration::from_secs(1) {
            super::write_health::record(
                self.connection,
                serde_json::json!({
                    "event": "observation.slow_write",
                    "operation": self.operation,
                    "duration_ms": self.started.elapsed().as_millis(),
                    "changed_rows": self.connection.total_changes().saturating_sub(self.initial_changes),
                    "bytes": cache_write_bytes(self.connection).saturating_sub(self.initial_bytes),
                }),
            );
        }
    }
}

/// Returns true when the SQLite error is a transient busy/locked condition that
/// is expected to self-heal once a competing writer releases the lock.
pub(crate) fn is_transient_lock_error(error: &rusqlite::Error) -> bool {
    use rusqlite::ffi::ErrorCode;
    match error {
        rusqlite::Error::SqliteFailure(inner, _) => {
            matches!(
                inner.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            )
        }
        _ => false,
    }
}

/// Runs a SQLite write closure once. Writable connections already have a
/// bounded native SQLite busy handler; layering operation retries over that
/// handler would multiply the end-to-end contention budget. Maintenance paths
/// with zero-timeout connections use `execute_with_retry_inner` explicitly.
pub(crate) fn execute_with_retry<T>(
    connection: &rusqlite::Connection,
    context: impl Into<String>,
    op: impl FnOnce() -> rusqlite::Result<T>,
) -> Result<T> {
    let context = context.into();
    let started = std::time::Instant::now();
    match op() {
        Ok(value) => Ok(value),
        Err(error) => {
            let detail = if is_transient_lock_error(&error) {
                super::write_health::record(
                    connection,
                    serde_json::json!({
                        "event": "observation.writer_contention", "operation": context,
                        "waited_ms": started.elapsed().as_millis(),
                    }),
                );
                format!("{context} (writer contention budget exhausted)")
            } else {
                context
            };
            Err(sqlite_error(detail)(error))
        }
    }
}

/// Backoff-injectable retry core for zero-timeout maintenance paths. `sleep`
/// is invoked with the upcoming attempt index and computed backoff (ms) before
/// each retry; tests can inject a no-op sleeper.
pub(crate) fn execute_with_retry_inner<T>(
    context: String,
    max_attempts: u32,
    base_backoff_ms: u64,
    mut sleep: impl FnMut(u32, u64),
    op: &mut impl FnMut() -> rusqlite::Result<T>,
) -> Result<T> {
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        match op() {
            Ok(value) => return Ok(value),
            Err(error) => {
                let transient = is_transient_lock_error(&error);
                if transient && attempt < max_attempts {
                    let backoff_ms = base_backoff_ms.saturating_mul(1u64 << (attempt - 1));
                    sleep(attempt, backoff_ms);
                    continue;
                }
                let detail = if transient {
                    format!("{context} (after {attempt} attempts, lock did not clear)")
                } else {
                    context.clone()
                };
                return Err(sqlite_error(detail)(error));
            }
        }
    }
}

#[cfg(test)]
mod control_plane_admission_tests {
    use super::*;

    #[test]
    fn admission_exhaustion_reports_the_bounded_wait() {
        const WAIT: std::time::Duration = std::time::Duration::from_secs(2);
        with_write_wait(WAIT, || {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("locked.sqlite");
            let initialized = super::ObservationStore::open_initialized_at(&path).unwrap();
            drop(initialized);
            let blocker = rusqlite::Connection::open(&path).unwrap();
            blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
            let release = std::thread::spawn(move || {
                std::thread::sleep(WAIT + std::time::Duration::from_secs(1));
                blocker.execute_batch("COMMIT").unwrap();
            });
            let connection = super::schema::open_bounded_writer_connection(&path).unwrap();
            let started = std::time::Instant::now();
            let error =
                begin_control_plane_write(&connection, "begin control-plane test admission")
                    .expect_err("held writer must exhaust the bounded wait");
            let elapsed = started.elapsed();
            println!(
                "bounded admission elapsed_ms={} diagnostic={}",
                elapsed.as_millis(),
                error.message
            );
            release.join().unwrap();
            assert!(elapsed >= WAIT);
            assert!(elapsed < WAIT + std::time::Duration::from_secs(2));
            assert!(error.message.contains("begin control-plane test admission"));
            assert!(error.message.contains("writer admission exhausted"));
            assert!(error.message.contains("2000ms budget"));
        })
    }

    #[test]
    fn retry_caller_uses_one_native_contention_budget_without_partial_write() {
        const WAIT: std::time::Duration = std::time::Duration::from_secs(2);
        with_write_wait(WAIT, || {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("retry-budget.sqlite");
            let store = super::ObservationStore::open_initialized_at(&path).unwrap();
            store
                .connection
                .execute_batch("CREATE TABLE retry_budget_effect (id INTEGER PRIMARY KEY)")
                .unwrap();

            let blocker = rusqlite::Connection::open(&path).unwrap();
            blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
            let release = std::thread::spawn(move || {
                std::thread::sleep(WAIT + std::time::Duration::from_secs(1));
                blocker.execute_batch("COMMIT").unwrap();
            });

            let started = std::time::Instant::now();
            let error = execute_with_retry(&store.connection, "insert retry-budget effect", || {
                store
                    .connection
                    .execute("INSERT INTO retry_budget_effect DEFAULT VALUES", [])
            })
            .expect_err("held writer must exhaust the single native busy timeout");
            let elapsed = started.elapsed();
            release.join().unwrap();

            println!(
                "retry caller contention elapsed_ms={} diagnostic={}",
                elapsed.as_millis(),
                error.message
            );
            assert!(elapsed >= WAIT);
            assert!(elapsed < WAIT + std::time::Duration::from_secs(2));
            assert!(error.message.contains("writer contention budget exhausted"));
            let effects: i64 = store
                .connection
                .query_row("SELECT COUNT(*) FROM retry_budget_effect", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(effects, 0, "exhaustion must not leave a partial effect");
        })
    }
}
