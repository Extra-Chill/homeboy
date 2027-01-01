//! Content-addressed payloads for run metadata: runner evidence, known Cook
//! payloads above the threshold, and values needed to stay under the row cap.
use super::*;
use rusqlite::OptionalExtension;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

pub const METADATA_PAYLOAD_THRESHOLD: usize = 16 * 1024;
pub const RUN_METADATA_CAP: usize = 256 * 1024;
pub const REFERENCE: &str = "metadata_payload";
const RUNNER_EVIDENCE_PROJECTION: &str = "runner_evidence_projection";
const DEFERRED: &str = "deferred";
pub const AGENT_TASK_PR_FINALIZATION_SCHEMA: &str = "homeboy/agent-task-pr-finalization/v1";

fn io(error: std::io::Error) -> Error {
    Error::internal_io(error.to_string(), Some("run metadata payload".into()))
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The artifact root resolves only once a value actually leaves the row, so a
/// store opened at a bare path never consults an ambient root for small rows.
type PayloadRoot<'a> = &'a dyn Fn() -> Result<PathBuf>;

fn externalize(value: &mut Value, root: PayloadRoot) -> Result<()> {
    if value.get(REFERENCE).is_some() {
        return Ok(());
    }
    let bytes = serde_json::to_vec(value).map_err(|e| Error::internal_json(e.to_string(), None))?;
    if bytes.len() <= METADATA_PAYLOAD_THRESHOLD {
        return Ok(());
    }
    let sha256 = digest(&bytes);
    write_payload(&bytes, &sha256, root)?;
    *value = serde_json::json!({REFERENCE: {"sha256": sha256, "bytes": bytes.len()}});
    Ok(())
}

fn write_payload(bytes: &[u8], sha256: &str, root: PayloadRoot) -> Result<()> {
    let directory = root()?.join("metadata-payloads");
    fs::create_dir_all(&directory).map_err(io)?;
    let path = directory.join(sha256);
    if !path.exists() {
        let mut temporary = tempfile::NamedTempFile::new_in(&directory).map_err(io)?;
        use std::io::Write;
        temporary.write_all(bytes).map_err(io)?;
        temporary.as_file().sync_all().map_err(io)?;
        temporary.persist(&path).map_err(|e| io(e.error))?;
        fs::File::open(&directory)
            .and_then(|f| f.sync_all())
            .map_err(io)?;
    }
    Ok(())
}

fn aggregate_outcome_metadata(aggregate: &mut Value) -> impl Iterator<Item = &mut Value> {
    aggregate
        .get_mut("outcomes")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|outcome| outcome.get_mut("metadata"))
}

fn runner_evidence_contents(projections: &mut Value) -> impl Iterator<Item = &mut Value> {
    projections
        .as_object_mut()
        .into_iter()
        .flat_map(|entries| entries.values_mut())
        .filter_map(|entry| entry.get_mut("content"))
}

/// Compute the persisted projection shape without accessing the artifact store.
/// Used to compare runner transport snapshots to already committed aggregates.
pub fn normalize_runner_evidence_refs(metadata: &mut Value) {
    if let Some(projections) = metadata.get_mut(RUNNER_EVIDENCE_PROJECTION) {
        reference_runner_evidence(projections, None).expect("JSON values are serializable");
    }
}

fn reference_runner_evidence(
    projections: &mut Value,
    root: Option<PayloadRoot<'_>>,
) -> Result<bool> {
    let mut changed = false;
    for value in runner_evidence_contents(projections) {
        if is_deferred(value) {
            continue;
        }
        let bytes =
            serde_json::to_vec(value).map_err(|e| Error::internal_json(e.to_string(), None))?;
        let sha256 = digest(&bytes);
        if let Some(root) = root {
            write_payload(&bytes, &sha256, root)?;
        }
        *value = serde_json::json!({REFERENCE: {
            "sha256": sha256,
            "bytes": bytes.len(),
            "content_type": value.get("format"),
            DEFERRED: true,
        }});
        changed = true;
    }
    Ok(changed)
}

/// Restore the transport/display shape for one persisted outcome.
pub fn resolve_runner_evidence(metadata: &mut Value, root: &Path) -> Result<()> {
    if let Some(projections) = metadata.get_mut(RUNNER_EVIDENCE_PROJECTION) {
        for content in runner_evidence_contents(projections) {
            *content = resolve_runner_evidence_content(content, root)?;
        }
    }
    Ok(())
}

/// Restore the aggregate's portable evidence content before exporting it.
pub fn resolve_aggregate_runner_evidence(aggregate: &mut Value, root: &Path) -> Result<()> {
    *aggregate = resolve_metadata_payload(aggregate, root)?;
    for metadata in aggregate_outcome_metadata(aggregate) {
        resolve_runner_evidence(metadata, root)?;
    }
    Ok(())
}

fn inline_reference(store: &ObservationStore, value: &mut Value) -> Result<()> {
    if value.get(REFERENCE).is_some() {
        if let Some(payload) = load_metadata_reference(value, &store.artifact_root()?)? {
            *value = (*payload).clone();
        }
    }
    Ok(())
}

fn is_deferred(value: &Value) -> bool {
    value
        .get(REFERENCE)
        .and_then(|reference| reference.get(DEFERRED))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Evidence is opaque JSON, even if it contains names used by the store.
pub fn resolve_runner_evidence_content(content: &Value, root: &Path) -> Result<Value> {
    let payload = load_metadata_reference(content, root)?.ok_or_else(|| {
        Error::internal_unexpected(
            "Persisted runner evidence is missing its metadata payload reference",
        )
    })?;
    Ok((*payload).clone())
}

fn prepare(value: &mut Value, root: PayloadRoot) -> Result<()> {
    match value {
        Value::Object(object) => {
            // Process reports before their nested diffs so identical reports at
            // all three locations have the same digest.
            if let Some(artifacts) = object
                .get_mut("cook_delivery")
                .and_then(|v| v.get_mut("artifacts"))
            {
                if let Some(report) = artifacts.get_mut("promotion") {
                    externalize(report, root)?;
                }
                if let Some(history) = artifacts
                    .get_mut("promotions")
                    .and_then(Value::as_array_mut)
                {
                    for report in history {
                        externalize(report, root)?;
                    }
                }
            }
            if let Some(diff) = object
                .get_mut("gate_feedback_baseline")
                .and_then(|v| v.get_mut("current_diff"))
            {
                externalize(diff, root)?;
            }
            for child in object.values_mut() {
                prepare(child, root)?;
            }
        }
        Value::Array(array) => {
            for child in array {
                prepare(child, root)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Count compact JSON bytes without allocating a temporary copy of evidence.
fn serialized_size(value: &Value) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).expect("JSON values are serializable");
    counter.0
}

/// The deepest value on the largest-child path that is still above the
/// externalization threshold and not already a payload reference.
fn largest_inline_payload(value: &mut Value, size: usize) -> Option<(&mut Value, usize)> {
    if value.get(REFERENCE).is_some() || size <= METADATA_PAYLOAD_THRESHOLD {
        return None;
    }
    let largest_child = match value {
        Value::Object(object) => object
            .iter()
            .map(|(key, child)| (key.clone(), serialized_size(child)))
            .max_by_key(|(_, size)| *size),
        Value::Array(array) => array
            .iter()
            .enumerate()
            .map(|(index, child)| (index.to_string(), serialized_size(child)))
            .max_by_key(|(_, size)| *size),
        _ => None,
    };
    let descends = largest_child.as_ref().is_some_and(|(key, size)| {
        let child = match &*value {
            Value::Object(object) => object.get(key),
            Value::Array(array) => key.parse::<usize>().ok().and_then(|i| array.get(i)),
            _ => None,
        };
        child.is_some_and(|child| {
            child.get(REFERENCE).is_none() && *size > METADATA_PAYLOAD_THRESHOLD
        })
    });
    if !descends {
        return Some((value, size));
    }
    let (key, size) = largest_child.expect("descends implies a child");
    match value {
        Value::Object(object) => largest_inline_payload(object.get_mut(&key)?, size),
        Value::Array(array) => {
            largest_inline_payload(array.get_mut(key.parse::<usize>().ok()?)?, size)
        }
        _ => None,
    }
}

/// Total payload bytes held by the process-wide parsed payload cache.
const PAYLOAD_CACHE_BUDGET: usize = 64 * 1024 * 1024;

/// Parsed payloads keyed by digest. Payload files are immutable (named by
/// their sha256), so a verified parse stays valid for the process lifetime.
#[derive(Default)]
struct PayloadCache {
    entries: std::collections::HashMap<String, CachedPayload>,
    total_bytes: usize,
    tick: u64,
}

struct CachedPayload {
    value: std::sync::Arc<Value>,
    bytes: usize,
    last_used: u64,
}

impl PayloadCache {
    fn get(&mut self, sha: &str) -> Option<(std::sync::Arc<Value>, usize)> {
        self.tick += 1;
        let tick = self.tick;
        self.entries.get_mut(sha).map(|entry| {
            entry.last_used = tick;
            (entry.value.clone(), entry.bytes)
        })
    }

    fn insert(&mut self, sha: String, value: std::sync::Arc<Value>, bytes: usize) {
        if bytes > PAYLOAD_CACHE_BUDGET || self.entries.contains_key(&sha) {
            return;
        }
        while self.total_bytes + bytes > PAYLOAD_CACHE_BUDGET {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_bytes -= evicted.bytes;
            }
        }
        self.tick += 1;
        self.total_bytes += bytes;
        self.entries.insert(
            sha,
            CachedPayload {
                value,
                bytes,
                last_used: self.tick,
            },
        );
    }
}

fn payload_cache() -> std::sync::MutexGuard<'static, PayloadCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<PayloadCache>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn integrity_mismatch() -> Error {
    Error::internal_unexpected("Metadata payload integrity mismatch")
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static PAYLOAD_FILE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Count metadata payload file read attempts on the calling thread.
#[cfg(any(test, feature = "test-support"))]
pub fn payload_file_reads_for_test() -> usize {
    PAYLOAD_FILE_READS.with(std::cell::Cell::get)
}

/// Load one payload, verifying digest and length only when it is read from disk.
fn load_payload(
    sha: &str,
    expected_bytes: Option<u64>,
    root: &Path,
) -> Result<std::sync::Arc<Value>> {
    if let Some((value, bytes)) = payload_cache().get(sha) {
        if expected_bytes != Some(bytes as u64) {
            return Err(integrity_mismatch());
        }
        return Ok(value);
    }
    #[cfg(any(test, feature = "test-support"))]
    PAYLOAD_FILE_READS.with(|reads| reads.set(reads.get() + 1));
    let bytes = fs::read(root.join("metadata-payloads").join(sha)).map_err(io)?;
    if digest(&bytes) != sha || expected_bytes != Some(bytes.len() as u64) {
        return Err(integrity_mismatch());
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|e| Error::internal_json(e.to_string(), None))?;
    let value = std::sync::Arc::new(value);
    payload_cache().insert(sha.to_string(), value.clone(), bytes.len());
    Ok(value)
}

/// Resolve only at a content-consuming boundary, using the caller's roots.
/// Parsed payloads are cached process-wide by digest, so repeated resolution
/// of the same immutable payload skips the file read, digest and parse.
pub fn resolve_metadata_payload(value: &Value, root: &Path) -> Result<Value> {
    // Evidence content has a dedicated on-demand renderer. Structural
    // consumers (including lifecycle reads) keep the compact reference.
    if is_deferred(value) {
        return Ok(value.clone());
    }
    if let Some(payload) = load_metadata_reference(value, root)? {
        return resolve_metadata_payload(&payload, root);
    }
    // Build the resolved tree once; cloning the subtree at every level makes
    // deeply nested aggregate evidence cost proportional to its depth.
    match value {
        Value::Object(object) => object
            .iter()
            .map(|(key, child)| Ok((key.clone(), resolve_metadata_payload(child, root)?)))
            .collect::<Result<serde_json::Map<String, Value>>>()
            .map(Value::Object),
        Value::Array(array) => array
            .iter()
            .map(|child| resolve_metadata_payload(child, root))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        _ => Ok(value.clone()),
    }
}

/// Load just the referenced node, leaving any nested references intact.
fn load_metadata_reference(value: &Value, root: &Path) -> Result<Option<std::sync::Arc<Value>>> {
    if let Some(reference) = value.get(REFERENCE) {
        let sha = reference
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::internal_unexpected(
                "Invalid metadata payload digest",
            ));
        }
        return load_payload(sha, reference.get("bytes").and_then(Value::as_u64), root).map(Some);
    }
    Ok(None)
}

impl ObservationStore {
    pub(crate) fn metadata_payload_lock(&self, exclusive: bool) -> Result<fs::File> {
        use fs4::fs_std::FileExt;
        // Lock a sidecar, never the database inode: closing any descriptor for
        // the database would drop the POSIX locks SQLite holds on it.
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path.with_extension("sqlite.metadata-payloads.lock"))
            .map_err(io)?;
        if super::control_plane_write_wait().is_zero() {
            let acquired = if exclusive {
                FileExt::try_lock_exclusive(&file)
            } else {
                FileExt::try_lock_shared(&file)
            }
            .map_err(io)?;
            if !acquired {
                return Err(crate::Error::observation_store_busy(
                    self.path.to_string_lossy(),
                    "lock observation metadata payloads",
                    0,
                ));
            }
        } else if exclusive {
            file.lock_exclusive().map_err(io)?;
        } else {
            file.lock_shared().map_err(io)?;
        }
        Ok(file)
    }
    /// The write path canonicalizes evidence here. Capped rows may have structural references along the path to the preview.
    fn rewrite_run_runner_evidence(&self, document: &mut Value) -> Result<bool> {
        let Some(aggregate) = document.get_mut("agent_task_aggregate") else {
            return Ok(false);
        };
        inline_reference(self, aggregate)?;
        if let Some(outcomes) = aggregate.get_mut("outcomes") {
            inline_reference(self, outcomes)?;
            for outcome in outcomes.as_array_mut().into_iter().flatten() {
                inline_reference(self, outcome)?;
                if let Some(metadata) = outcome.get_mut("metadata") {
                    inline_reference(self, metadata)?;
                }
            }
        }
        let mut changed = false;
        let root = || self.artifact_root();
        for metadata in aggregate_outcome_metadata(aggregate) {
            let Some(projections) = metadata.get_mut(RUNNER_EVIDENCE_PROJECTION) else {
                continue;
            };
            inline_reference(self, projections)?;
            for entry in projections
                .as_object_mut()
                .into_iter()
                .flat_map(|v| v.values_mut())
            {
                inline_reference(self, entry)?;
                if let Some(content) = entry.get_mut("content").filter(|v| !is_deferred(v)) {
                    inline_reference(self, content)?;
                }
            }
            changed |= reference_runner_evidence(projections, Some(&root))?;
        }
        Ok(changed)
    }

    /// Keep one proof on a persisted finalization report. Other receipt kinds
    /// (such as preflight blockers) do not use this proof contract. `owner` is
    /// the object that holds `cook_delivery`.
    fn rewrite_finalization_receipt(&self, owner: &mut Value) -> Result<bool> {
        let mut receipt = owner;
        for key in ["cook_delivery", "artifacts", "finalization"] {
            let Some(child) = receipt.get_mut(key) else {
                return Ok(false);
            };
            inline_reference(self, child)?;
            receipt = child;
        }
        if receipt["schema"] != AGENT_TASK_PR_FINALIZATION_SCHEMA {
            return Ok(false);
        }
        let Some(proof) = receipt.get_mut("proof") else {
            return Ok(false);
        };
        inline_reference(self, proof)?;
        if !proof.is_object() {
            return Ok(false);
        }
        let mut changed = receipt
            .as_object_mut()
            .expect("finalization report")
            .remove("normalized_gate_results")
            .is_some();
        for key in ["publication_intent", "publication_proof"] {
            if let Some(publication) = receipt.get_mut(key) {
                inline_reference(self, publication)?;
                if let Some(publication) = publication.as_object_mut() {
                    changed |= publication.remove("proof").is_some();
                }
            }
        }
        Ok(changed)
    }

    /// Serialize a stored JSON document with its large values externalized:
    /// run metadata and control-plane effect terminal facts.
    pub(crate) fn serialize_with_payloads(&self, value: &Value) -> Result<String> {
        let mut value = value.clone();
        let root = || self.artifact_root();
        // Both scheduler results and imported Lab results meet at this commit
        // boundary. The payload lock covers the blob write and row commit.
        self.rewrite_run_runner_evidence(&mut value)?;
        if let Some(record) = value.get_mut("agent_task_run") {
            self.rewrite_finalization_receipt(record)?;
        }
        prepare(&mut value, &root)?;
        let mut size = serialized_size(&value);
        // Replacing a subtree changes compact JSON length by exactly the
        // difference in subtree lengths. Do not serialize the entire remaining
        // aggregate again for every payload removed from it.
        while size > RUN_METADATA_CAP {
            let Some((oversized, old_size)) = largest_inline_payload(&mut value, size) else {
                return Err(Error::internal_unexpected(format!(
                    "run metadata exceeds {RUN_METADATA_CAP} byte cap with no value above {METADATA_PAYLOAD_THRESHOLD} bytes left to externalize"
                )));
            };
            externalize(oversized, &root)?;
            size = size - old_size + serialized_size(oversized);
        }
        serialize_metadata(&value)
    }

    /// Retire up to 32 oversized terminal legacy rows per retention pass.
    /// Payload IO and serialization happen outside the writer; each CAS update
    /// commits independently. Freed pages are reclaimed incrementally, never
    /// with a whole-store VACUUM while lifecycle writers are live.
    pub fn compact_run_metadata(&self) -> Result<()> {
        let _guard = self.metadata_payload_lock(false)?;
        let mut after = String::new();
        for _ in 0..32 {
            let row: Option<(String, String)> = self
                .connection
                .query_row(
                    "SELECT id, metadata_json FROM runs WHERE id > ?1 AND length(CAST(metadata_json AS BLOB)) > ?2 AND status IN ('pass', 'fail', 'error', 'skipped', 'stale') ORDER BY id LIMIT 1",
                    rusqlite::params![after, RUN_METADATA_CAP as i64],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(sqlite_error("read metadata for compaction"))?;
            let Some((id, raw)) = row else {
                break;
            };
            after.clone_from(&id);
            let value = serde_json::from_str(&raw)
                .map_err(|e| Error::internal_json(e.to_string(), None))?;
            let serialized = self.serialize_with_payloads(&value)?;
            let transaction =
                super::begin_control_plane_write(&self.connection, "compact legacy run metadata")?;
            transaction.execute(
                    "UPDATE runs SET metadata_json = ?1 WHERE id = ?2 AND metadata_json = ?3 AND status IN ('pass', 'fail', 'error', 'skipped', 'stale')",
                    rusqlite::params![serialized, id, raw],
                )
                .map_err(sqlite_error("compact run metadata"))?;
            transaction
                .commit()
                .map_err(sqlite_error("commit compacted metadata"))?;
        }
        Ok(())
    }

    /// Mark all surviving rows, including references nested in canonical reports.
    pub fn sweep_metadata_payloads(&self, apply: bool) -> Result<(usize, u64)> {
        let _guard = self.metadata_payload_lock(true)?;
        fn mark(
            value: &Value,
            root: &Path,
            live: &mut HashSet<String>,
            scanned: &mut HashSet<String>,
        ) -> Result<()> {
            if let Some(sha) = value
                .get(REFERENCE)
                .and_then(|v| v.get("sha256"))
                .and_then(Value::as_str)
            {
                if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(Error::internal_unexpected(
                        "Invalid metadata payload digest",
                    ));
                }
                live.insert(sha.to_string());
                if is_deferred(value) {
                    // Captured evidence is opaque, not a tree of store references.
                    return Ok(());
                }
                if scanned.insert(sha.to_string()) {
                    let bytes = fs::read(root.join("metadata-payloads").join(sha)).map_err(io)?;
                    let nested = serde_json::from_slice(&bytes)
                        .map_err(|e| Error::internal_json(e.to_string(), None))?;
                    mark(&nested, root, live, scanned)?;
                }
            }
            match value {
                Value::Object(object) => {
                    for child in object.values() {
                        mark(child, root, live, scanned)?;
                    }
                }
                Value::Array(array) => {
                    for child in array {
                        mark(child, root, live, scanned)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        let root = self.artifact_root()?;
        let directory = root.join("metadata-payloads");
        if !directory.exists() {
            return Ok((0, 0));
        }
        let mut live = HashSet::new();
        let mut scanned = HashSet::new();
        let mut statement = self
            .connection
            .prepare("SELECT metadata_json FROM runs")
            .map_err(sqlite_error("mark metadata payloads"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sqlite_error("scan metadata payload references"))?;
        for row in rows {
            let raw = row.map_err(sqlite_error("read metadata payload references"))?;
            let value = serde_json::from_str(&raw)
                .map_err(|e| Error::internal_json(e.to_string(), None))?;
            mark(&value, &root, &mut live, &mut scanned)?;
        }
        drop(statement);
        let mut statement = self
            .connection
            .prepare("SELECT terminal_json FROM control_plane_action_claims WHERE terminal_json IS NOT NULL")
            .map_err(sqlite_error("mark effect terminal payloads"))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sqlite_error("scan effect terminal payload references"))?;
        for row in rows {
            let raw = row.map_err(sqlite_error("read effect terminal payload references"))?;
            let value = serde_json::from_str(&raw)
                .map_err(|e| Error::internal_json(e.to_string(), None))?;
            mark(&value, &root, &mut live, &mut scanned)?;
        }
        let mut count = 0;
        let mut bytes = 0;
        for entry in fs::read_dir(directory).map_err(io)? {
            let entry = entry.map_err(io)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len() == 64 && !live.contains(&name) && entry.file_type().map_err(io)?.is_file()
            {
                count += 1;
                bytes += entry.metadata().map_err(io)?.len();
                if apply {
                    fs::remove_file(entry.path()).map_err(io)?;
                }
            }
        }
        Ok((count, bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_payloads_are_cached_and_tampered_files_fail_first_load() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Unique content so no other test can have warmed the cache.
        let mut value = serde_json::json!({
            "payload": format!("cache-{}-{}", std::process::id(), "c".repeat(32 * 1024))
        });
        let original = value.clone();
        externalize(&mut value, &|| Ok(root.to_path_buf())).unwrap();
        let sha = value[REFERENCE]["sha256"].as_str().unwrap().to_string();
        let path = root.join("metadata-payloads").join(&sha);
        assert_eq!(resolve_metadata_payload(&value, root).unwrap(), original);
        fs::remove_file(&path).unwrap();
        assert_eq!(resolve_metadata_payload(&value, root).unwrap(), original);

        let mut tampered = serde_json::json!({
            "payload": format!("tamper-{}-{}", std::process::id(), "t".repeat(32 * 1024))
        });
        externalize(&mut tampered, &|| Ok(root.to_path_buf())).unwrap();
        let tampered_sha = tampered[REFERENCE]["sha256"].as_str().unwrap();
        let tampered_path = root.join("metadata-payloads").join(tampered_sha);
        let mut bytes = fs::read(&tampered_path).unwrap();
        bytes[20] ^= 1;
        fs::write(&tampered_path, bytes).unwrap();
        let error = resolve_metadata_payload(&tampered, root).unwrap_err();
        assert!(error.message.contains("integrity mismatch"));
    }

    #[test]
    fn retention_compacts_legacy_terminal_rows_in_bounded_passes() {
        crate::test_support::with_isolated_home(|_| {
            let mut store = ObservationStore::open_initialized().unwrap();
            let legacy =
                serde_json::json!({"legacy": "x".repeat(RUN_METADATA_CAP + 1)}).to_string();
            for index in 0..35 {
                let run = store
                    .start_run(crate::observation::NewRunRecordBuilder::new("legacy").build())
                    .unwrap();
                if index != 34 {
                    store.finish_run(&run.id, RunStatus::Pass, None).unwrap();
                }
                // Simulate a pre-externalization database, bypassing today's cap.
                store
                    .connection
                    .execute(
                        "UPDATE runs SET metadata_json = ?1 WHERE id = ?2",
                        rusqlite::params![legacy, run.id],
                    )
                    .unwrap();
            }
            let oversized = || {
                store
                    .connection
                    .query_row(
                        "SELECT COUNT(*) FROM runs WHERE length(metadata_json) > ?1",
                        [RUN_METADATA_CAP as i64],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap()
            };
            assert_eq!(oversized(), 35);
            store.delete_terminal_runs(&[]).unwrap();
            let count: i64 = store
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM runs WHERE length(metadata_json) > ?1",
                    [RUN_METADATA_CAP as i64],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 3);
            store.delete_terminal_runs(&[]).unwrap();
            let runs = store.list_runs_all(RunListFilter::default()).unwrap();
            assert_eq!(
                runs.iter()
                    .filter(|r| r.metadata_json.to_string().len() > RUN_METADATA_CAP)
                    .count(),
                1,
                "active legacy rows remain untouched"
            );
        });
    }

    #[test]
    fn payload_lock_never_opens_the_database_inode() {
        use std::os::unix::fs::MetadataExt;
        crate::test_support::with_isolated_home(|_| {
            let store = ObservationStore::open_initialized().unwrap();
            let guard = store.metadata_payload_lock(false).unwrap();
            assert_ne!(
                guard.metadata().unwrap().ino(),
                fs::metadata(&store.path).unwrap().ino()
            );
        });
    }

    #[test]
    fn artifact_cleanup_sweeps_unreferenced_metadata_payloads() {
        crate::test_support::with_isolated_home(|_| {
            let mut store = ObservationStore::open_initialized().unwrap();
            let first = store
                .start_run(crate::observation::NewRunRecordBuilder::new("test").build())
                .unwrap();
            let second = store
                .start_run(crate::observation::NewRunRecordBuilder::new("test").build())
                .unwrap();
            for (run, diff) in [
                (&first, "a".repeat(32 * 1024)),
                (&second, "b".repeat(32 * 1024)),
            ] {
                store
                    .update_run_metadata(
                        &run.id,
                        serde_json::json!({"gate_feedback_baseline": {"current_diff": diff}}),
                    )
                    .unwrap();
                store.finish_run(&run.id, RunStatus::Pass, None).unwrap();
            }
            let root = store.artifact_root().unwrap();
            let first_value = store.get_run(&first.id).unwrap().unwrap().metadata_json;
            let second_value = store.get_run(&second.id).unwrap().unwrap().metadata_json;
            let first_sha = first_value["gate_feedback_baseline"]["current_diff"][REFERENCE]
                ["sha256"]
                .as_str()
                .unwrap();
            let second_sha = second_value["gate_feedback_baseline"]["current_diff"][REFERENCE]
                ["sha256"]
                .as_str()
                .unwrap();
            store.delete_terminal_runs(&[first.id]).unwrap();
            let options = super::super::super::runs_service::PersistedArtifactCleanupOptions {
                apply: true,
                age_policy: crate::observation::TerminalRunAgePolicy::configured(0),
                run_id: None,
                kind: None,
                artifact_type: None,
                run_kind: None,
                component_id: None,
                limit: 100,
            };
            assert!(root.join("metadata-payloads").join(first_sha).exists());
            let outcome =
                super::super::super::runs_service::cleanup_persisted_artifacts(options).unwrap();
            assert_eq!(outcome.removed_file_count, 1);
            assert!(!root.join("metadata-payloads").join(first_sha).exists());
            assert!(root.join("metadata-payloads").join(second_sha).exists());
            assert_eq!(
                resolve_metadata_payload(&second_value, &root).unwrap()["gate_feedback_baseline"]
                    ["current_diff"],
                "b".repeat(32 * 1024)
            );
        });
    }
}
