use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, params_from_iter, OptionalExtension};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::*;

#[derive(Debug, Clone, Default)]
pub struct ArtifactListFilter {
    pub token: Option<String>,
    pub kind: Option<String>,
    pub mime: Option<String>,
    pub original_path: Option<String>,
    pub path_suffix: Option<String>,
    pub fixture: Option<String>,
    pub surface: Option<String>,
    pub scenario: Option<String>,
    pub name_glob: Option<String>,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Clone)]
pub struct ArtifactListPage {
    pub artifacts: Vec<ArtifactRecord>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
}

fn add_artifact_filter(
    where_clauses: &mut Vec<String>,
    values: &mut Vec<String>,
    column: &str,
    value: Option<&str>,
) {
    if let Some(value) = value {
        where_clauses.push(format!("{column} = ?"));
        values.push(value.to_string());
    }
}

const PUBLICATION_LEASE_MS: i64 = 5 * 60 * 1000;
const PUBLICATION_ARTIFACT_FILENAME_LIMIT: usize = 240;

fn artifact_handle(run_id: &str, artifact_id: &str) -> String {
    let mut hasher = homeboy_engine_primitives::content_hash::Sha256::default();
    hasher.update(b"homeboy/artifact-handle/v1\0");
    hasher.update(run_id.as_bytes());
    hasher.update([0]);
    hasher.update(artifact_id.as_bytes());
    format!("ah_{:x}", hasher.finalize())
}

/// SQLite columns derived from an artifact's identity and metadata. Every
/// writer stores them with the row, so bounded evidence projections and
/// opaque-handle lookups never see an artifact without them. The handle is
/// stable (`run_id`, `artifact.id`) and the unique index makes a collision a
/// hard integrity failure instead of resolving another artifact.
struct ArtifactIndexColumns {
    handle: String,
    diagnostic: i64,
    rank: String,
}

impl ArtifactIndexColumns {
    fn of(run_id: &str, artifact_id: &str, metadata: &serde_json::Value) -> Self {
        let (diagnostic, rank) = failure_diagnostic_columns(metadata);
        Self {
            handle: artifact_handle(run_id, artifact_id),
            diagnostic,
            rank,
        }
    }
}

/// The failure-diagnostic columns projected from artifact metadata, with the
/// same `as_u64().unwrap_or_default()` rank semantics as the full evidence
/// report.
fn failure_diagnostic_columns(metadata: &serde_json::Value) -> (i64, String) {
    (
        i64::from(metadata["failure_diagnostic"] == serde_json::Value::Bool(true)),
        metadata["failure_diagnostic_rank"]
            .as_u64()
            .unwrap_or_default()
            .to_string(),
    )
}

fn bounded_artifact_record(
    handle: String,
    kind: String,
    artifact_type: String,
    path: String,
    created_at: String,
) -> ArtifactRecord {
    ArtifactRecord {
        // The opaque handle intentionally replaces the durable identity in
        // bounded output. Exact identity is resolved only by handle lookup.
        id: handle,
        run_id: String::new(),
        kind,
        artifact_type,
        path,
        url: None,
        public_url: None,
        viewer_url: None,
        viewer_links: Vec::new(),
        sha256: None,
        size_bytes: None,
        mime: None,
        metadata_json: serde_json::Value::Null,
        created_at,
    }
}

/// A filesystem artifact staged by a caller for atomic publication with its run record.
/// The store computes controller-owned integrity metadata from `source_path`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactPublicationType {
    File,
    Directory,
}

#[derive(Debug, Clone)]
pub struct ArtifactPublication {
    pub id: String,
    pub kind: String,
    pub source_path: PathBuf,
    pub mime: Option<String>,
    pub metadata_json: serde_json::Value,
    /// Provenance advertised by the producer. Terminal projections require
    /// both fields; other store callers may omit them for local files.
    pub expected_size_bytes: Option<i64>,
    pub expected_sha256: Option<String>,
    pub artifact_type: ArtifactPublicationType,
}

/// Bounded artifact inventory for operator-facing projections. Counts come from
/// SQLite aggregates; only `artifacts` are materialized, so callers do not walk
/// or size an unbounded filesystem inventory.
#[derive(Debug, Clone)]
pub struct BoundedArtifactProjection {
    pub count: usize,
    pub file_count: usize,
    pub directory_count: usize,
    pub url_count: usize,
    pub total_size_bytes: u64,
    pub diagnostic: Option<ArtifactRecord>,
    pub diagnostic_handle: Option<String>,
    pub artifacts: Vec<ArtifactRecord>,
}

impl ObservationStore {
    /// Publish a run and all of its filesystem artifacts as one reader-visible unit.
    ///
    /// Files are copied and verified before the SQLite transaction begins. The
    /// rows become visible together at commit; files created for a failed
    /// publication are removed so a retry starts from the same durable state.
    pub fn publish_run_artifacts_atomically(
        &self,
        run: &RunRecord,
        publications: &[ArtifactPublication],
    ) -> Result<Vec<ArtifactRecord>> {
        self.publish_run_artifacts_with_owner(run, publications, |_| Ok(false))
    }

    /// Attach verified evidence while allowing its caller to retain an existing
    /// lifecycle owner. Resolve ownership inside the publication transaction,
    /// after downloads, so concurrent controller progress is never overwritten.
    pub fn publish_run_artifacts_with_owner(
        &self,
        run: &RunRecord,
        publications: &[ArtifactPublication],
        retain_owner: impl Fn(&RunRecord) -> Result<bool>,
    ) -> Result<Vec<ArtifactRecord>> {
        validate_required("run.id", &run.id)?;
        let mut seen = HashSet::new();
        let publication_id = Uuid::new_v4().to_string();
        let owner_token = Uuid::new_v4().to_string();
        let lease_expires_at_ms = chrono::Utc::now().timestamp_millis() + PUBLICATION_LEASE_MS;
        let mut prepared = Vec::with_capacity(publications.len());
        let mut staged_paths = Vec::new();
        let mut intent_count = 0usize;

        let result = (|| -> Result<()> {
            for publication in publications {
                validate_required("artifact.id", &publication.id)?;
                validate_required("artifact.kind", &publication.kind)?;
                if !seen.insert(&publication.id) {
                    return Err(Error::validation_invalid_argument(
                        "artifact.id",
                        "an atomic publication contains duplicate artifact ids",
                        Some(publication.id.clone()),
                        None,
                    ));
                }
                let source = &publication.source_path;
                let metadata = fs::symlink_metadata(source).map_err(|error| {
                    Error::internal_io(
                        error.to_string(),
                        Some(format!("inspect staged artifact {}", source.display())),
                    )
                })?;
                let is_expected_type = match publication.artifact_type {
                    ArtifactPublicationType::File => metadata.is_file(),
                    ArtifactPublicationType::Directory => metadata.is_dir(),
                };
                if !is_expected_type {
                    return Err(Error::validation_invalid_argument(
                        "artifact.path",
                        "atomic artifact publication source has the wrong filesystem type",
                        Some(source.display().to_string()),
                        None,
                    ));
                }
                // A concurrent publisher may be preparing the same logical
                // artifact before either SQLite transaction commits. Its final
                // bytes must therefore be owned by this publication token.
                let stored_path = publication_artifact_path(
                    &self.artifact_root()?,
                    &run.id,
                    &publication.id,
                    source,
                    &publication_id,
                )?;
                let size_bytes = (publication.artifact_type == ArtifactPublicationType::File)
                    .then(|| i64::try_from(metadata.len()).ok())
                    .flatten();
                let sha256 = match publication.artifact_type {
                    ArtifactPublicationType::File => crate::artifact_metadata::sha256_file(source)?,
                    ArtifactPublicationType::Directory => directory_tree_sha256(source)?,
                };
                if publication.artifact_type == ArtifactPublicationType::File
                    && publication.expected_size_bytes.is_some()
                    && publication.expected_size_bytes != size_bytes
                {
                    return Err(Error::validation_invalid_argument(
                        "artifact.size_bytes",
                        "artifact bytes do not match the advertised provenance",
                        size_bytes.map(|value| value.to_string()),
                        None,
                    ));
                }
                if let Some(expected_sha256) = &publication.expected_sha256 {
                    if expected_sha256 != &sha256 {
                        return Err(Error::validation_invalid_argument(
                            "artifact.sha256",
                            "artifact bytes do not match the advertised provenance",
                            Some(sha256),
                            None,
                        ));
                    }
                }
                if let Some(existing) = self.get_artifact(&publication.id)? {
                    let matches = existing.run_id == run.id
                        && existing.kind == publication.kind
                        && existing.artifact_type
                            == match publication.artifact_type {
                                ArtifactPublicationType::File => "file",
                                ArtifactPublicationType::Directory => "directory",
                            }
                        && existing.size_bytes == size_bytes
                        && existing.sha256.as_deref() == Some(sha256.as_str())
                        && match publication.artifact_type {
                            ArtifactPublicationType::File => Path::new(&existing.path).is_file(),
                            ArtifactPublicationType::Directory => {
                                Path::new(&existing.path).is_dir()
                            }
                        };
                    if !matches {
                        return Err(Error::validation_invalid_argument(
                            "artifact.id",
                            "an existing artifact has different controller ownership or bytes",
                            Some(publication.id.clone()),
                            None,
                        ));
                    }
                    prepared.push((existing, None, None));
                    continue;
                }
                preflight_artifact_capacity(&stored_path)?;
                let staged_path = staged_artifact_path(&stored_path, Uuid::new_v4());
                staged_paths.push(staged_path.clone());
                match publication.artifact_type {
                    ArtifactPublicationType::File => copy_artifact_file(source, &staged_path)?,
                    ArtifactPublicationType::Directory => {
                        copy_artifact_directory(source, &staged_path)?
                    }
                }
                let staged_sha256 = match publication.artifact_type {
                    ArtifactPublicationType::File => {
                        crate::artifact_metadata::sha256_file(&staged_path)?
                    }
                    ArtifactPublicationType::Directory => directory_tree_sha256(&staged_path)?,
                };
                if staged_sha256 != sha256 {
                    return Err(Error::internal_unexpected(
                        "staged artifact checksum changed before publication",
                    ));
                }
                let mut artifact = ArtifactRecord {
                    id: publication.id.clone(),
                    run_id: run.id.clone(),
                    kind: publication.kind.clone(),
                    artifact_type: match publication.artifact_type {
                        ArtifactPublicationType::File => "file".to_string(),
                        ArtifactPublicationType::Directory => "directory".to_string(),
                    },
                    path: stored_path.display().to_string(),
                    url: None,
                    public_url: None,
                    viewer_url: None,
                    viewer_links: Vec::new(),
                    sha256: Some(sha256),
                    size_bytes,
                    mime: (publication.artifact_type == ArtifactPublicationType::File)
                        .then(|| {
                            publication.mime.clone().or_else(|| {
                                crate::artifact_metadata::content_type_from_path(source)
                            })
                        })
                        .flatten(),
                    metadata_json: publication.metadata_json.clone(),
                    created_at: chrono::Utc::now().to_rfc3339(),
                };
                if publication.artifact_type == ArtifactPublicationType::File {
                    crate::artifact_links::annotate_public_artifact_url_validation(&mut artifact);
                }
                prepared.push((artifact, Some(staged_path), Some(stored_path)));
            }
            // Copying can be slow. Journal only after all staging completes so
            // recovery never reaps an active copy that has not yet entered its
            // finalization window.
            // Readers only consult `runs` and `artifacts`, neither of which is
            // written until the complete finalization transaction below.
            let tx = self
                .connection
                .unchecked_transaction()
                .map_err(sqlite_error("begin atomic observation publication"))?;
            for (artifact, staged_path, final_path) in &prepared {
                let (Some(staged_path), Some(final_path)) = (staged_path, final_path) else {
                    continue;
                };
                tx.execute(
                    "INSERT INTO artifact_publication_intents(publication_id, artifact_id, staging_path, final_path, owner_token, lease_expires_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![publication_id, artifact.id, staged_path.display().to_string(), final_path.display().to_string(), owner_token, lease_expires_at_ms],
                ).map_err(sqlite_error("journal artifact publication"))?;
                intent_count += 1;
            }
            tx.commit()
                .map_err(sqlite_error("commit artifact publication intent"))?;

            for (_, staged_path, final_path) in &prepared {
                let (Some(staged_path), Some(final_path)) = (staged_path, final_path) else {
                    continue;
                };
                self.renew_artifact_publication_lease(&publication_id, &owner_token, intent_count)?;
                fs::rename(staged_path, final_path).map_err(|error| {
                    Error::internal_io(
                        error.to_string(),
                        Some("finalize staged artifact".to_string()),
                    )
                })?;
            }

            self.renew_artifact_publication_lease(&publication_id, &owner_token, intent_count)?;
            let tx = self
                .connection
                .unchecked_transaction()
                .map_err(sqlite_error("begin artifact publication finalization"))?;
            // Revoking the exact leased intents is the final ownership check.
            // It happens before durable rows are inserted, so a reclaimer that
            // won after the last renewal leaves no visible run or artifact rows.
            let released = tx.execute(
                "DELETE FROM artifact_publication_intents WHERE publication_id = ?1 AND owner_token = ?2 AND lease_expires_at_ms >= ?3",
                params![publication_id, owner_token, chrono::Utc::now().timestamp_millis()],
            ).map_err(sqlite_error("claim artifact publication finalization"))?;
            if released != intent_count {
                return Err(Error::internal_unexpected(
                    "artifact publication lost its durable finalization lease",
                ));
            }
            let retained = self
                .get_run(&run.id)?
                .as_ref()
                .map(&retain_owner)
                .transpose()?
                .unwrap_or(false);
            if !retained {
                let metadata_json = serialize_metadata(&run.metadata_json)?;
                tx.execute(
                r#"INSERT INTO runs(id, kind, component_id, started_at, finished_at, status, command, cwd, homeboy_version, git_sha, rig_id, metadata_json)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                   ON CONFLICT(id) DO UPDATE SET kind=excluded.kind, component_id=excluded.component_id, started_at=excluded.started_at, finished_at=excluded.finished_at, status=excluded.status, command=excluded.command, cwd=excluded.cwd, homeboy_version=excluded.homeboy_version, git_sha=excluded.git_sha, rig_id=excluded.rig_id, metadata_json=excluded.metadata_json"#,
                params![run.id, run.kind, run.component_id, run.started_at, run.finished_at, run.status, run.command, run.cwd, run.homeboy_version, run.git_sha, run.rig_id, metadata_json],
                ).map_err(sqlite_error("publish observation run"))?;
            }
            for (artifact, staged_path, _) in &prepared {
                if staged_path.is_none() {
                    continue;
                }
                let index = ArtifactIndexColumns::of(
                    &artifact.run_id,
                    &artifact.id,
                    &artifact.metadata_json,
                );
                tx.execute(
                    "INSERT INTO artifacts(id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at, artifact_handle, failure_diagnostic, failure_diagnostic_rank) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                    params![artifact.id, artifact.run_id, artifact.kind, artifact.artifact_type, artifact.path, artifact.url, artifact.public_url, artifact.viewer_url, serialize_metadata(&serde_json::json!(artifact.viewer_links))?, artifact.sha256, artifact.size_bytes, artifact.mime, serialize_metadata(&artifact.metadata_json)?, artifact.created_at, index.handle, index.diagnostic, index.rank],
                ).map_err(sqlite_error("publish observation artifact"))?;
            }
            tx.commit()
                .map_err(sqlite_error("commit artifact publication finalization"))?;
            Ok(())
        })();
        if let Err(error) = result {
            for path in staged_paths {
                remove_publication_path(&path);
            }
            self.reconcile_artifact_publication(&publication_id, &owner_token)
                .ok();
            return Err(error);
        }
        prepared
            .into_iter()
            .map(|(artifact, _, _)| {
                self.get_artifact(&artifact.id)?.ok_or_else(|| {
                    Error::internal_unexpected("committed artifact record is unreadable")
                })
            })
            .collect()
    }

    pub(super) fn reconcile_unfinished_artifact_publications_with_retry(
        &self,
        mut on_retry: impl FnMut(),
    ) -> Result<()> {
        let connection = schema::open_maintenance_connection(&self.path)?;
        execute_with_retry_inner(
            "reconcile unfinished artifact publications".to_string(),
            SQLITE_WRITE_MAX_ATTEMPTS,
            SQLITE_WRITE_BASE_BACKOFF_MS,
            |_, backoff_ms| {
                on_retry();
                std::thread::sleep(Duration::from_millis(backoff_ms));
            },
            &mut || Self::reconcile_unfinished_artifact_publications_on(&connection),
        )
    }

    /// Remove only expired publication-token paths. Final paths are immutable
    /// and token-scoped, so reclaiming an expired owner can never remove bytes
    /// selected by a competing publisher for the same logical artifact.
    fn reconcile_unfinished_artifact_publications_on(
        connection: &rusqlite::Connection,
    ) -> rusqlite::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut statement = connection.prepare(
            "SELECT publication_id, artifact_id, staging_path, final_path, owner_token, lease_expires_at_ms FROM artifact_publication_intents WHERE lease_expires_at_ms IS NULL OR lease_expires_at_ms < ?1",
        )?;
        let paths = statement
            .query_map([now], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        for (
            publication_id,
            artifact_id,
            staging_path,
            final_path,
            owner_token,
            lease_expires_at,
        ) in paths
        {
            // Revocation is the ownership boundary: delete the exact snapshot
            // first. A renewal that wins changes its lease and this CAS deletes
            // nothing, so this recovery pass must not touch either path.
            let claimed = connection.execute(
                "DELETE FROM artifact_publication_intents WHERE publication_id = ?1 AND artifact_id = ?2 AND ((owner_token IS NULL AND ?3 IS NULL) OR owner_token = ?3) AND ((lease_expires_at_ms IS NULL AND ?4 IS NULL) OR lease_expires_at_ms = ?4) AND (lease_expires_at_ms IS NULL OR lease_expires_at_ms < ?5)",
                params![publication_id, artifact_id, owner_token, lease_expires_at, now],
            )?;
            if claimed == 1 {
                remove_publication_path(Path::new(&staging_path));
                remove_publication_path(Path::new(&final_path));
            }
        }
        Ok(())
    }

    fn reconcile_artifact_publication(
        &self,
        publication_id: &str,
        owner_token: &str,
    ) -> Result<()> {
        let mut statement = self.connection.prepare(
            "SELECT staging_path, final_path FROM artifact_publication_intents WHERE publication_id = ?1 AND owner_token = ?2",
        ).map_err(sqlite_error("read owned artifact publication"))?;
        let paths = statement
            .query_map(params![publication_id, owner_token], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(sqlite_error("query owned artifact publication"))?;
        for (staging_path, final_path) in collect_rows(paths, "collect owned artifact publication")?
        {
            remove_publication_path(Path::new(&staging_path));
            remove_publication_path(Path::new(&final_path));
        }
        self.connection.execute(
            "DELETE FROM artifact_publication_intents WHERE publication_id = ?1 AND owner_token = ?2",
            params![publication_id, owner_token],
        ).map_err(sqlite_error("clear owned artifact publication"))?;
        Ok(())
    }

    fn renew_artifact_publication_lease(
        &self,
        publication_id: &str,
        owner_token: &str,
        expected_intents: usize,
    ) -> Result<()> {
        let expires_at = chrono::Utc::now().timestamp_millis() + PUBLICATION_LEASE_MS;
        let updated = self.connection.execute(
            "UPDATE artifact_publication_intents SET lease_expires_at_ms = ?1 WHERE publication_id = ?2 AND owner_token = ?3",
            params![expires_at, publication_id, owner_token],
        ).map_err(sqlite_error("renew artifact publication lease"))?;
        if updated != expected_intents {
            return Err(Error::internal_unexpected(
                "artifact publication lost its durable finalization lease",
            ));
        }
        Ok(())
    }

    /// Roll back a synthetic controller run when its terminal artifact
    /// publication cannot complete. Callers must never use this for a run
    /// identity owned by another lifecycle.
    pub fn discard_synthetic_run(&self, run_id: &str, publication_token: &str) -> Result<()> {
        let tx = self
            .connection
            .unchecked_transaction()
            .map_err(sqlite_error("begin synthetic run rollback"))?;
        let owned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id = ?1 AND json_extract(metadata_json, '$.lab.synthetic_publication_token') = ?2)",
            params![run_id, publication_token],
            |row| row.get(0),
        ).map_err(sqlite_error("read synthetic run ownership"))?;
        if !owned {
            return Ok(());
        }
        // Every run-owned table, not just artifacts: with foreign keys
        // enforced (#11129) any remaining child row would fail the parent
        // delete outright.
        for table in RUN_OWNED_CHILD_TABLES {
            tx.execute(&format!("DELETE FROM {table} WHERE run_id = ?1"), [run_id])
                .map_err(sqlite_error(format!("delete synthetic run {table}")))?;
        }
        tx.execute("DELETE FROM runs WHERE id = ?1", [run_id])
            .map_err(sqlite_error("delete synthetic run"))?;
        tx.commit()
            .map_err(sqlite_error("commit synthetic run rollback"))
    }
    pub fn import_artifact(&self, artifact: &ArtifactRecord) -> Result<()> {
        let artifact = artifact_with_link_metadata(artifact);
        validate_required("artifact.id", &artifact.id)?;
        if self.get_run(&artifact.run_id)?.is_none() {
            return Err(Error::validation_invalid_argument(
                "artifact.run_id",
                format!("referenced run record not found: {}", artifact.run_id),
                Some(artifact.run_id.clone()),
                None,
            ));
        }
        if let Some(existing) = self.get_artifact(&artifact.id)? {
            if artifact.artifact_type == "remote_file"
                && remote_projection_identity_matches(&existing, &artifact)
            {
                // A controller can crash after inserting this row and before it
                // records the projection marker. Preserve the original lifecycle
                // timestamp while accepting the identical retry.
                return Ok(());
            }
            return ensure_identical("artifact", &artifact.id, &existing, &artifact);
        }
        let metadata_json = serialize_metadata(&artifact.metadata_json)?;
        let viewer_links_json = serialize_metadata(&serde_json::json!(artifact.viewer_links))?;
        let index =
            ArtifactIndexColumns::of(&artifact.run_id, &artifact.id, &artifact.metadata_json);
        execute_with_retry(&self.connection, "import artifact record", || {
            self.connection.execute(
                r#"
                INSERT INTO artifacts(id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at, artifact_handle, failure_diagnostic, failure_diagnostic_rank)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                "#,
                params![
                    artifact.id,
                    artifact.run_id,
                    artifact.kind,
                    artifact.artifact_type,
                    artifact.path,
                    artifact.url,
                    artifact.public_url,
                    artifact.viewer_url,
                    viewer_links_json,
                    artifact.sha256,
                    artifact.size_bytes,
                    artifact.mime,
                    metadata_json,
                    artifact.created_at,
                    index.handle,
                    index.diagnostic,
                    index.rank,
                ],
            )
        })?;
        Ok(())
    }

    pub fn record_artifact(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
    ) -> Result<ArtifactRecord> {
        self.record_artifact_with_metadata(run_id, kind, path, serde_json::json!({}))
    }

    pub fn record_artifact_with_metadata(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        self.record_artifact_with_id_and_metadata(run_id, kind, path, None, metadata_json)
    }

    /// Persist bytes from an already-open regular file without reopening its
    /// source pathname. The handle is copied to a controller-owned temporary
    /// file first, then the normal immutable artifact publication path owns it.
    pub fn record_artifact_from_open_file_with_metadata(
        &self,
        run_id: &str,
        kind: &str,
        source: &mut fs::File,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        let metadata = source.metadata().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("inspect opened artifact file".to_string()),
            )
        })?;
        if !metadata.is_file() {
            return Err(Error::validation_invalid_argument(
                "artifact",
                "opened artifact source is not a regular file",
                None,
                None,
            ));
        }
        let mut snapshot = tempfile::NamedTempFile::new().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("create artifact snapshot".to_string()),
            )
        })?;
        std::io::copy(source, snapshot.as_file_mut()).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("copy opened artifact snapshot".to_string()),
            )
        })?;
        snapshot.as_file_mut().flush().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("flush artifact snapshot".to_string()),
            )
        })?;
        snapshot.as_file().sync_all().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("sync artifact snapshot".to_string()),
            )
        })?;
        self.record_artifact_with_metadata(run_id, kind, snapshot.path(), metadata_json)
    }

    /// Persist an opened file under a stable lifecycle identity after verifying
    /// the exact descriptor-copied bytes against the supplied digest.
    // This established storage API carries the verified identity and digest separately.
    #[allow(clippy::too_many_arguments)]
    pub fn record_verified_artifact_from_open_file_with_id(
        &self,
        run_id: &str,
        kind: &str,
        source: &mut fs::File,
        artifact_id: &str,
        expected_size_bytes: i64,
        expected_sha256: &str,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        let metadata = source.metadata().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("inspect opened verified artifact file".to_string()),
            )
        })?;
        if !metadata.is_file() {
            return Err(Error::validation_invalid_argument(
                "artifact",
                "opened verified artifact source is not a regular file",
                None,
                None,
            ));
        }
        let mut snapshot = tempfile::NamedTempFile::new().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("create verified artifact snapshot".to_string()),
            )
        })?;
        std::io::copy(source, snapshot.as_file_mut()).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("copy opened verified artifact snapshot".to_string()),
            )
        })?;
        snapshot.as_file_mut().flush().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("flush verified artifact snapshot".to_string()),
            )
        })?;
        let actual_size_bytes = i64::try_from(
            snapshot
                .as_file()
                .metadata()
                .map_err(|error| Error::internal_io(error.to_string(), None))?
                .len(),
        )
        .ok();
        let actual_sha256 = crate::artifact_metadata::sha256_file(snapshot.path())?;
        if actual_size_bytes != Some(expected_size_bytes) || actual_sha256 != expected_sha256 {
            return Err(Error::validation_invalid_argument(
                "artifact.sha256",
                "opened artifact bytes do not match the published durable metadata",
                Some(actual_sha256),
                None,
            ));
        }
        self.record_artifact_with_id(run_id, kind, snapshot.path(), artifact_id, metadata_json)
    }

    /// Record verified file bytes under a caller-provided stable logical id.
    /// This is used when an owning lifecycle already defines artifact identity.
    pub fn record_artifact_with_id(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
        artifact_id: &str,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        self.record_artifact_with_id_and_metadata(
            run_id,
            kind,
            path,
            Some(artifact_id),
            metadata_json,
        )
    }

    /// Import bytes whose stable identity and integrity metadata were published
    /// by another durable store. Validate before publishing so a mirror never
    /// turns an advertised artifact into controller-owned corrupt evidence.
    // This established storage API carries the verified identity and digest separately.
    #[allow(clippy::too_many_arguments)]
    pub fn record_verified_artifact_with_id(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
        artifact_id: &str,
        expected_size_bytes: Option<i64>,
        expected_sha256: Option<&str>,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        let path = path.as_ref();
        let metadata = fs::metadata(path).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("read artifact metadata {}", path.display())),
            )
        })?;
        let actual_size_bytes = i64::try_from(metadata.len()).ok();
        if expected_size_bytes.is_some() && expected_size_bytes != actual_size_bytes {
            return Err(Error::validation_invalid_argument(
                "artifact.size_bytes",
                format!(
                    "artifact `{artifact_id}` size does not match the published durable metadata"
                ),
                actual_size_bytes.map(|value| value.to_string()),
                None,
            ));
        }
        if let Some(expected_sha256) = expected_sha256 {
            let actual_sha256 = crate::artifact_metadata::sha256_file(path)?;
            if actual_sha256 != expected_sha256 {
                return Err(Error::validation_invalid_argument(
                    "artifact.sha256",
                    format!(
                        "artifact `{artifact_id}` SHA-256 does not match the published durable metadata"
                    ),
                    Some(actual_sha256),
                    None,
                ));
            }
        }
        self.record_artifact_with_id(run_id, kind, path, artifact_id, metadata_json)
    }

    fn record_artifact_with_id_and_metadata(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
        artifact_id: Option<&str>,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        validate_required("run_id", run_id)?;
        validate_required("kind", kind)?;
        if self.get_run(run_id)?.is_none() {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!("run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            ));
        }

        let path = path.as_ref();
        let metadata = fs::symlink_metadata(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                return Error::validation_invalid_argument(
                    "path",
                    format!("artifact file not found: {}", path.display()),
                    Some(path.to_string_lossy().to_string()),
                    None,
                );
            }
            Error::internal_io(
                e.to_string(),
                Some(format!("read artifact metadata {}", path.display())),
            )
        })?;
        if !metadata.is_file() {
            return Err(Error::validation_invalid_argument(
                "path",
                format!("artifact path is not a file: {}", path.display()),
                Some(path.to_string_lossy().to_string()),
                None,
            ));
        }

        let id = artifact_id
            .filter(|id| !id.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let stored_path = persisted_artifact_path_at(&self.artifact_root()?, run_id, &id, path)?;
        preflight_artifact_capacity(&stored_path)?;
        let staged_path = staged_artifact_path(&stored_path, Uuid::new_v4());
        copy_artifact_file(path, &staged_path)?;
        let staged_metadata = fs::metadata(&staged_path).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("inspect staged artifact bytes".to_string()),
            )
        })?;
        let size_bytes = i64::try_from(staged_metadata.len()).ok();
        let sha256 = Some(crate::artifact_metadata::sha256_file(&staged_path)?);
        if let Some(existing) = self.get_artifact(&id)? {
            let existing_path = Path::new(&existing.path);
            let existing_matches = existing.run_id == run_id
                && existing.kind == kind
                && existing.size_bytes == size_bytes
                && existing.sha256 == sha256
                && fs::metadata(existing_path)
                    .map(|value| value.is_file())
                    .unwrap_or(false)
                && crate::artifact_metadata::sha256_file(existing_path).ok() == sha256;
            fs::remove_file(&staged_path).ok();
            if existing_matches {
                return Ok(existing);
            }
            return Err(Error::validation_invalid_argument(
                "artifact_id",
                format!("stable artifact id '{id}' already records different content or ownership"),
                Some(id),
                None,
            ));
        }
        let published_new_file = match fs::hard_link(&staged_path, &stored_path) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing_matches = fs::metadata(&stored_path)
                    .map(|value| value.is_file() && i64::try_from(value.len()).ok() == size_bytes)
                    .unwrap_or(false)
                    && crate::artifact_metadata::sha256_file(&stored_path).ok() == sha256;
                fs::remove_file(&staged_path).ok();
                if !existing_matches {
                    return Err(Error::validation_invalid_argument(
                        "artifact_id",
                        format!("stable artifact id '{id}' already publishes different bytes"),
                        Some(id),
                        None,
                    ));
                }
                false
            }
            Err(error) => {
                fs::remove_file(&staged_path).ok();
                return Err(Error::internal_io(
                    error.to_string(),
                    Some("publish persisted artifact".to_string()),
                ));
            }
        };
        if published_new_file {
            fs::remove_file(&staged_path).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some("remove persisted artifact staging file".to_string()),
                )
            })?;
        }
        let created_at = chrono::Utc::now().to_rfc3339();
        let mime = crate::artifact_metadata::content_type_from_path(path);
        let path_string = stored_path.to_string_lossy().to_string();
        let mut artifact = ArtifactRecord {
            id: id.clone(),
            run_id: run_id.to_string(),
            kind: kind.to_string(),
            artifact_type: "file".to_string(),
            path: path_string.clone(),
            url: None,
            public_url: None,
            viewer_url: None,
            viewer_links: Vec::new(),
            sha256: sha256.clone(),
            size_bytes,
            mime: mime.clone(),
            metadata_json,
            created_at: created_at.clone(),
        };
        crate::artifact_links::annotate_public_artifact_url_validation(&mut artifact);

        let metadata_json_str = serialize_metadata(&artifact.metadata_json)?;
        let viewer_links_json = serialize_metadata(&serde_json::json!(artifact.viewer_links))?;
        let index = ArtifactIndexColumns::of(run_id, &id, &artifact.metadata_json);
        if let Err(error) = execute_with_retry(&self.connection, "insert artifact record", || {
            self.connection.execute(
                r#"
                INSERT INTO artifacts(id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at, artifact_handle, failure_diagnostic, failure_diagnostic_rank)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                "#,
                params![
                    id,
                    run_id,
                    kind,
                    "file",
                    path_string,
                    Option::<String>::None,
                    artifact.public_url,
                    artifact.viewer_url,
                    viewer_links_json,
                    sha256,
                    size_bytes,
                    mime,
                    metadata_json_str,
                    created_at,
                    index.handle,
                    index.diagnostic,
                    index.rank,
                ],
            )
        }) {
            if published_new_file {
                fs::remove_file(&stored_path).ok();
            }
            return Err(error);
        }

        let artifact = self.get_artifact(&id)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "Inserted artifact record {id} but could not read it back"
            ))
        })?;
        // Nested publication artifacts referenced by a manifest are authored
        // relative to the *original* manifest path, not the UUID-addressed
        // stored copy. Pass both so the materializer can locate a nested
        // artifact-store ref next to the manifest as recorded.
        crate::publication_artifacts::index_published_artifact_refs(
            self,
            &artifact,
            &[stored_path.as_path(), path],
        )?;
        Ok(artifact)
    }

    pub fn record_directory_artifact(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
    ) -> Result<ArtifactRecord> {
        self.record_directory_artifact_with_metadata(run_id, kind, path, serde_json::json!({}))
    }

    pub fn record_directory_artifact_with_metadata(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        self.record_directory_artifact_with_id_and_metadata(run_id, kind, path, None, metadata_json)
    }

    /// Record a directory under a caller-owned stable id. Replays return the
    /// existing record only when its immutable tree digest and owner agree.
    pub fn record_directory_artifact_with_id(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
        artifact_id: &str,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        self.record_directory_artifact_with_id_and_metadata(
            run_id,
            kind,
            path,
            Some(artifact_id),
            metadata_json,
        )
    }

    fn record_directory_artifact_with_id_and_metadata(
        &self,
        run_id: &str,
        kind: &str,
        path: impl AsRef<Path>,
        artifact_id: Option<&str>,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        validate_required("run_id", run_id)?;
        validate_required("kind", kind)?;
        if self.get_run(run_id)?.is_none() {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!("run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            ));
        }

        let path = path.as_ref();
        let metadata = fs::symlink_metadata(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                return Error::validation_invalid_argument(
                    "path",
                    format!("artifact directory not found: {}", path.display()),
                    Some(path.to_string_lossy().to_string()),
                    None,
                );
            }
            Error::internal_io(
                e.to_string(),
                Some(format!(
                    "read artifact directory metadata {}",
                    path.display()
                )),
            )
        })?;
        if !metadata.is_dir() {
            return Err(Error::validation_invalid_argument(
                "path",
                format!("artifact path is not a directory: {}", path.display()),
                Some(path.to_string_lossy().to_string()),
                None,
            ));
        }

        let id = artifact_id
            .filter(|id| !id.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let tree_sha256 = directory_tree_sha256(path)?;
        if let Some(existing) = self.get_artifact(&id)? {
            let existing_matches = existing.run_id == run_id
                && existing.kind == kind
                && existing.artifact_type == "directory"
                && existing.sha256.as_deref() == Some(tree_sha256.as_str())
                && Path::new(&existing.path).is_dir()
                && directory_tree_sha256(Path::new(&existing.path))
                    .ok()
                    .as_deref()
                    == Some(tree_sha256.as_str());
            if existing_matches {
                return Ok(existing);
            }
            return Err(Error::validation_invalid_argument(
                "artifact_id",
                format!("stable artifact id '{id}' already records different content or ownership"),
                Some(id),
                None,
            ));
        }
        let created_at = chrono::Utc::now().to_rfc3339();
        let stored_path = persisted_artifact_path_at(&self.artifact_root()?, run_id, &id, path)?;
        preflight_artifact_capacity(&stored_path)?;
        copy_artifact_directory(path, &stored_path)?;
        let path_string = stored_path.to_string_lossy().to_string();

        let metadata_json_str = serialize_metadata(&metadata_json)?;
        let viewer_links_json = serialize_metadata(&serde_json::json!([]))?;
        let index = ArtifactIndexColumns::of(run_id, &id, &metadata_json);
        if let Err(error) = execute_with_retry(
            &self.connection,
            "insert directory artifact record",
            || {
                self.connection.execute(
                r#"
                INSERT INTO artifacts(id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at, artifact_handle, failure_diagnostic, failure_diagnostic_rank)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                "#,
                params![
                    id,
                    run_id,
                    kind,
                    "directory",
                    path_string,
                    Option::<String>::None,
                    Option::<String>::None,
                    Option::<String>::None,
                    viewer_links_json,
                    Some(tree_sha256.clone()),
                    Option::<i64>::None,
                    Option::<String>::None,
                    metadata_json_str,
                    created_at,
                    index.handle,
                    index.diagnostic,
                    index.rank,
                ],
            )
            },
        ) {
            fs::remove_dir_all(&stored_path).ok();
            return Err(error);
        }

        self.get_artifact(&id)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "Inserted directory artifact record {id} but could not read it back"
            ))
        })
    }

    pub fn record_url_artifact(
        &self,
        run_id: &str,
        kind: &str,
        url: &str,
    ) -> Result<ArtifactRecord> {
        self.record_url_artifact_with_metadata(run_id, kind, url, serde_json::json!({}))
    }

    pub fn record_url_artifact_with_metadata(
        &self,
        run_id: &str,
        kind: &str,
        url: &str,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        validate_required("run_id", run_id)?;
        validate_required("kind", kind)?;
        validate_required("url", url)?;
        if self.get_run(run_id)?.is_none() {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!("run record not found: {run_id}"),
                Some(run_id.to_string()),
                None,
            ));
        }

        let id = Uuid::new_v4().to_string();
        let created_at = chrono::Utc::now().to_rfc3339();

        let metadata_json_str = serialize_metadata(&metadata_json)?;
        let viewer_links_json = serialize_metadata(&serde_json::json!([]))?;
        let index = ArtifactIndexColumns::of(run_id, &id, &metadata_json);
        execute_with_retry(&self.connection, "insert URL artifact record", || {
            self.connection.execute(
                r#"
                INSERT INTO artifacts(id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at, artifact_handle, failure_diagnostic, failure_diagnostic_rank)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                "#,
                params![
                    id,
                    run_id,
                    kind,
                    "url",
                    url,
                    url,
                    Option::<String>::None,
                    Option::<String>::None,
                    viewer_links_json,
                    Option::<String>::None,
                    Option::<i64>::None,
                    Option::<String>::None,
                    metadata_json_str,
                    created_at,
                    index.handle,
                    index.diagnostic,
                    index.rank,
                ],
            )
        })?;

        self.get_artifact(&id)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "Inserted artifact record {id} but could not read it back"
            ))
        })
    }

    pub fn list_artifacts(&self, run_id: &str) -> Result<Vec<ArtifactRecord>> {
        self.list_artifacts_page(run_id, &ArtifactListFilter::default())
            .map(|page| page.artifacts)
    }

    /// Query a bounded page from the persisted inventory without materializing
    /// the rest of a run's artifacts.
    pub fn list_artifacts_page(
        &self,
        run_id: &str,
        filter: &ArtifactListFilter,
    ) -> Result<ArtifactListPage> {
        validate_required("run_id", run_id)?;
        let limit = if filter.limit == 0 {
            i64::MAX
        } else {
            filter.limit.clamp(1, 1_000)
        };
        let columns = self.artifact_columns_for_read()?;
        let artifact_type = if columns.contains("artifact_type") {
            "artifact_type"
        } else {
            "'file'"
        };
        let url = if columns.contains("url") {
            "url"
        } else {
            "NULL"
        };
        let public_url = if columns.contains("public_url") {
            "public_url"
        } else {
            "NULL"
        };
        let viewer_url = if columns.contains("viewer_url") {
            "viewer_url"
        } else {
            "NULL"
        };
        let viewer_links = if columns.contains("viewer_links_json") {
            "viewer_links_json"
        } else {
            "'[]'"
        };
        let metadata = if columns.contains("metadata_json") {
            "metadata_json"
        } else {
            "'{}'"
        };
        let mut predicates = vec!["run_id = ?".to_string()];
        let mut values = vec![run_id.to_string()];
        add_artifact_filter(&mut predicates, &mut values, "id", filter.token.as_deref());
        add_artifact_filter(&mut predicates, &mut values, "kind", filter.kind.as_deref());
        add_artifact_filter(&mut predicates, &mut values, "mime", filter.mime.as_deref());
        add_artifact_filter(
            &mut predicates,
            &mut values,
            "path",
            filter.original_path.as_deref(),
        );
        add_artifact_filter(
            &mut predicates,
            &mut values,
            "json_extract(metadata_json, '$.fixture_id')",
            filter.fixture.as_deref(),
        );
        add_artifact_filter(
            &mut predicates,
            &mut values,
            "json_extract(metadata_json, '$.surface_id')",
            filter.surface.as_deref(),
        );
        add_artifact_filter(
            &mut predicates,
            &mut values,
            "json_extract(metadata_json, '$.scenario_id')",
            filter.scenario.as_deref(),
        );
        if let Some(suffix) = &filter.path_suffix {
            predicates.push("path LIKE ?".to_string());
            values.push(format!("%{suffix}"));
        }
        if let Some(glob) = &filter.name_glob {
            predicates.push("kind GLOB ?".to_string());
            values.push(glob.clone());
        }
        let predicate_sql = predicates.join(" AND ");
        let total: i64 = self
            .connection
            .query_row(
                &format!("SELECT COUNT(*) FROM artifacts WHERE {predicate_sql}"),
                rusqlite::params_from_iter(values.iter()),
                |row| row.get(0),
            )
            .map_err(|error| self.read_error("count filtered artifact records", error))?;
        let mut statement = self
            .connection
            .prepare(&format!(
                r#"
                SELECT id, run_id, kind, {}, path, {}, {}, {}, {}, sha256, size_bytes, mime, {}, created_at
                FROM artifacts
                WHERE {predicate_sql}
                ORDER BY created_at ASC, id ASC
                LIMIT ? OFFSET ?
                "#,
                artifact_type,
                url,
                public_url,
                viewer_url,
                viewer_links,
                metadata,
            ))
            .map_err(|error| self.read_error("prepare list artifact records", error))?;
        values.push(limit.to_string());
        values.push(filter.offset.max(0).to_string());
        let rows = statement
            .query_map(
                rusqlite::params_from_iter(values.iter()),
                row_to_artifact_record,
            )
            .map_err(|error| self.read_error("list artifact records", error))?;

        let mut artifacts = Vec::new();
        for row in rows {
            artifacts
                .push(row.map_err(|error| self.read_error("collect artifact records", error))?);
        }
        Ok(ArtifactListPage {
            artifacts,
            total: total as usize,
            limit: limit as usize,
            offset: filter.offset.max(0) as usize,
        })
    }

    /// Return aggregate artifact counts plus at most `limit` records, with the
    /// highest-ranked declared failure diagnostic first when one exists.
    pub fn bounded_artifact_projection_for_runs(
        &self,
        run_ids: &[String],
        limit: usize,
    ) -> Result<BoundedArtifactProjection> {
        for run_id in run_ids {
            validate_required("run_id", run_id)?;
        }
        if run_ids.is_empty() {
            return Ok(BoundedArtifactProjection {
                count: 0,
                file_count: 0,
                directory_count: 0,
                url_count: 0,
                total_size_bytes: 0,
                diagnostic: None,
                diagnostic_handle: None,
                artifacts: Vec::new(),
            });
        }
        let placeholders = std::iter::repeat_n("?", run_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let params = rusqlite::params_from_iter(run_ids.iter());
        let (count, file_count, directory_count, url_count, total_size_bytes) = self
            .connection
            .query_row(
                &format!("SELECT COUNT(*), \
                 COALESCE(SUM(CASE WHEN artifact_type = 'file' THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(CASE WHEN artifact_type = 'directory' THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(CASE WHEN artifact_type = 'url' THEN 1 ELSE 0 END), 0), \
                 COALESCE(SUM(COALESCE(size_bytes, 0)), 0) FROM artifacts WHERE run_id IN ({placeholders})"),
                params,
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .map_err(|error| self.read_error("count bounded artifact projection", error))?;
        // Read metadata scalars, not paths or artifact metadata documents. Rust
        // applies the exact `as_u64().unwrap_or_default()` rank semantics used
        // by the full report; SQLite never coerces ranks for selection.
        let mut diagnostic = None;
        let mut best_rank = 0_u64;
        let mut artifacts = Vec::new();
        for run_id in run_ids {
            let mut statement = self.connection.prepare(
                "SELECT artifact_handle, substr(kind, 1, 128), substr(artifact_type, 1, 32), substr(path, 1, 256), created_at, failure_diagnostic, failure_diagnostic_rank FROM artifacts WHERE run_id = ?1 ORDER BY created_at ASC, id ASC",
            ).map_err(|error| self.read_error("prepare bounded artifact metadata", error))?;
            let rows = statement
                .query_map([run_id], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                })
                .map_err(|error| self.read_error("query bounded artifact metadata", error))?;
            for row in rows {
                let (handle, kind, artifact_type, path, created_at, marked, rank) = row
                    .map_err(|error| self.read_error("collect bounded artifact metadata", error))?;
                let handle = handle.ok_or_else(|| {
                    Error::internal_unexpected("artifact row has no opaque handle")
                })?;
                let artifact =
                    bounded_artifact_record(handle.clone(), kind, artifact_type, path, created_at);
                if marked == Some(1) {
                    let rank = rank
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or_default();
                    // `max_by_key` keeps the last equal item; use >= to share it.
                    if diagnostic.is_none() || rank >= best_rank {
                        best_rank = rank;
                        diagnostic = Some(artifact.clone());
                    }
                }
                if artifacts.len() < limit {
                    artifacts.push(artifact);
                }
            }
        }
        if let Some(diagnostic) = diagnostic.clone() {
            artifacts.retain(|artifact| artifact.id != diagnostic.id);
            artifacts.insert(0, diagnostic);
            artifacts.truncate(limit);
        }
        let diagnostic_handle = diagnostic.as_ref().map(|artifact| artifact.id.clone());
        Ok(BoundedArtifactProjection {
            count: count.max(0) as usize,
            file_count: file_count.max(0) as usize,
            directory_count: directory_count.max(0) as usize,
            url_count: url_count.max(0) as usize,
            total_size_bytes: total_size_bytes.max(0) as u64,
            diagnostic,
            diagnostic_handle,
            artifacts,
        })
    }

    /// Resolve an opaque `ah_...` handle, or the canonical
    /// `homeboy://run/<run>/artifact/<id>` URI failure messages print. Both are
    /// exact: the URI's artifact must belong to the run it names.
    pub fn get_artifact_for_handle(&self, handle: &str) -> Result<Option<ArtifactRecord>> {
        validate_required("artifact_handle", handle)?;
        if let Some((run_id, artifact_id)) = crate::artifact_ref::parse_artifact_uri(handle) {
            return Ok(self
                .get_artifact(&artifact_id)?
                .filter(|artifact| artifact.run_id == run_id));
        }
        if handle.len() != 67
            || !handle.starts_with("ah_")
            || !handle[3..].bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Ok(None);
        }
        self.connection.query_row(
            "SELECT id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at FROM artifacts WHERE artifact_handle = ?1",
            [handle], row_to_artifact_record,
        ).optional().map_err(sqlite_error("read artifact record for opaque handle"))
    }

    fn artifact_columns_for_read(&self) -> Result<HashSet<String>> {
        let mut statement = self
            .connection
            .prepare("PRAGMA table_info(artifacts)")
            .map_err(|error| self.read_error("prepare artifact schema inspection", error))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|error| self.read_error("inspect artifact schema", error))?;
        let mut columns = HashSet::new();
        for row in rows {
            columns.insert(row.map_err(|error| self.read_error("collect artifact schema", error))?);
        }
        Ok(columns)
    }

    pub fn update_artifact_metadata(
        &self,
        artifact_id: &str,
        metadata_json: serde_json::Value,
    ) -> Result<ArtifactRecord> {
        validate_required("artifact_id", artifact_id)?;
        let serialized = serialize_metadata(&metadata_json)?;
        // The diagnostic columns are projections of this document, so they
        // change in the same statement. The handle derives from immutable
        // identity and is left untouched.
        let (diagnostic, rank) = failure_diagnostic_columns(&metadata_json);
        let rows = execute_with_retry(&self.connection, "update artifact metadata", || {
            self.connection.execute(
                r#"
                UPDATE artifacts
                SET metadata_json = ?1, failure_diagnostic = ?2, failure_diagnostic_rank = ?3
                WHERE id = ?4
                "#,
                params![serialized, diagnostic, rank, artifact_id],
            )
        })?;
        if rows == 0 {
            return Err(Error::validation_invalid_argument(
                "artifact_id",
                format!("artifact record not found: {artifact_id}"),
                Some(artifact_id.to_string()),
                None,
            ));
        }
        self.get_artifact(artifact_id)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "Updated artifact record {artifact_id} but could not read it back"
            ))
        })
    }

    pub fn list_artifacts_for_runs(
        &self,
        run_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<ArtifactRecord>>> {
        let mut artifacts_by_run = run_ids
            .iter()
            .map(|run_id| {
                validate_required("run_id", run_id)?;
                Ok((run_id.clone(), Vec::new()))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        if run_ids.is_empty() {
            return Ok(artifacts_by_run);
        }

        for chunk in run_ids.chunks(900) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                r#"
                SELECT id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at
                FROM artifacts
                WHERE run_id IN ({placeholders})
                ORDER BY run_id ASC, created_at ASC
                "#
            );
            let mut statement = self
                .connection
                .prepare(&sql)
                .map_err(sqlite_error("prepare batch list artifact records"))?;
            let rows = statement
                .query_map(
                    rusqlite::params_from_iter(chunk.iter().map(String::as_str)),
                    row_to_artifact_record,
                )
                .map_err(sqlite_error("batch list artifact records"))?;

            for row in rows {
                let artifact = row.map_err(sqlite_error("collect batch artifact records"))?;
                artifacts_by_run
                    .entry(artifact.run_id.clone())
                    .or_default()
                    .push(artifact);
            }
        }

        Ok(artifacts_by_run)
    }

    pub fn list_run_artifacts(
        &self,
        filter: RunListFilter,
        started_since: Option<&str>,
    ) -> Result<Vec<RunArtifactRecord>> {
        if let Some(started_since) = started_since {
            validate_required("started_since", started_since)?;
            let mut statement = self
                .connection
                .prepare(
                    r#"
                    SELECT r.id, r.kind, r.component_id, r.started_at, r.finished_at,
                           r.status, r.command, r.cwd, r.homeboy_version, r.git_sha,
                           r.rig_id, r.metadata_json,
                            a.id, a.run_id, a.kind, a.artifact_type, a.path, a.url,
                            a.public_url, a.viewer_url, a.viewer_links_json, a.sha256,
                            a.size_bytes, a.mime, a.metadata_json, a.created_at
                    FROM runs r
                    INNER JOIN artifacts a ON a.run_id = r.id
                    WHERE r.started_at >= ?1
                      AND (?2 IS NULL OR r.kind = ?2)
                      AND (?3 IS NULL OR r.component_id = ?3)
                      AND (?4 IS NULL OR r.status = ?4)
                      AND (?5 IS NULL OR r.rig_id = ?5)
                    ORDER BY r.started_at DESC, a.created_at ASC
                    "#,
                )
                .map_err(sqlite_error("prepare joined run artifact records"))?;
            return query_run_artifact_records(
                &mut statement,
                params![
                    started_since,
                    filter.kind.as_deref(),
                    filter.component_id.as_deref(),
                    filter.status.as_deref(),
                    filter.rig_id.as_deref(),
                ],
            );
        }

        let limit = filter.limit.unwrap_or(100).clamp(1, 1000);
        let mut statement = self
            .connection
            .prepare(
                r#"
                WITH selected_runs AS (
                    SELECT rowid AS run_rowid, id, kind, component_id, started_at, finished_at,
                           status, command, cwd, homeboy_version, git_sha, rig_id, metadata_json
                    FROM runs
                    WHERE (?1 IS NULL OR kind = ?1)
                      AND (?2 IS NULL OR component_id = ?2)
                      AND (?3 IS NULL OR status = ?3)
                      AND (?4 IS NULL OR rig_id = ?4)
                    ORDER BY started_at DESC, rowid DESC
                    LIMIT ?5
                )
                SELECT r.id, r.kind, r.component_id, r.started_at, r.finished_at,
                       r.status, r.command, r.cwd, r.homeboy_version, r.git_sha,
                       r.rig_id, r.metadata_json,
                        a.id, a.run_id, a.kind, a.artifact_type, a.path, a.url,
                        a.public_url, a.viewer_url, a.viewer_links_json, a.sha256,
                        a.size_bytes, a.mime, a.metadata_json, a.created_at
                FROM selected_runs r
                INNER JOIN artifacts a ON a.run_id = r.id
                ORDER BY r.started_at DESC, r.run_rowid DESC, a.created_at ASC
                "#,
            )
            .map_err(sqlite_error("prepare joined run artifact records"))?;
        query_run_artifact_records(
            &mut statement,
            params![
                filter.kind.as_deref(),
                filter.component_id.as_deref(),
                filter.status.as_deref(),
                filter.rig_id.as_deref(),
                limit,
            ],
        )
    }

    pub fn get_artifact(&self, artifact_id: &str) -> Result<Option<ArtifactRecord>> {
        validate_required("artifact_id", artifact_id)?;
        self.connection
            .query_row(
                r#"
                SELECT id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at
                FROM artifacts
                WHERE id = ?1
                "#,
                [artifact_id],
                row_to_artifact_record,
            )
            .optional()
            .map_err(sqlite_error("read artifact record"))
    }

    pub fn get_artifact_for_run_token(
        &self,
        run_id: &str,
        artifact_token: &str,
    ) -> Result<Option<ArtifactRecord>> {
        validate_required("run_id", run_id)?;
        validate_required("artifact_token", artifact_token)?;
        self.connection
            .query_row(
                r#"
                SELECT id, run_id, kind, artifact_type, path, url, public_url, viewer_url, viewer_links_json, sha256, size_bytes, mime, metadata_json, created_at
                FROM artifacts
                WHERE run_id = ?1
                  AND (
                    id = ?2
                    OR kind = ?2
                    OR json_extract(metadata_json, '$.name') = ?2
                    OR json_extract(metadata_json, '$.original_manifest_id') = ?2
                  )
                ORDER BY created_at ASC
                LIMIT 1
                "#,
                params![run_id, artifact_token],
                row_to_artifact_record,
            )
            .optional()
            .map_err(sqlite_error("read artifact record for run token"))
    }

    pub fn list_artifact_cleanup_candidates(
        &self,
        filter: ArtifactCleanupFilter,
    ) -> Result<Vec<ArtifactCleanupCandidateRecord>> {
        let limit = filter.limit.unwrap_or(1000).clamp(1, 10_000);
        let mut values = vec![
            filter.run_id.as_deref(),
            filter.kind.as_deref(),
            filter.artifact_type.as_deref(),
            filter.run_kind.as_deref(),
            filter.component_id.as_deref(),
        ];
        // Keep reporting active rows as skips at the configured age; a
        // terminal row must have a finish time to release its artifacts.
        let age = filter.run_cutoffs.as_ref().map_or_else(
            || "1".to_string(),
            |cutoffs| {
                cutoffs.sql_predicate(
                    "r",
                    "(CASE WHEN r.status = 'running' THEN a.created_at ELSE r.finished_at END)",
                    &mut values,
                )
            },
        );
        let mut statement = self
            .connection
            .prepare(&format!(
                r#"
                SELECT a.id, a.run_id, a.kind, a.artifact_type, a.path, a.url,
                       a.public_url, a.viewer_url, a.viewer_links_json, a.sha256,
                       a.size_bytes, a.mime, a.metadata_json, a.created_at,
                       r.kind, r.component_id, r.started_at, r.status
                FROM artifacts a
                INNER JOIN runs r ON r.id = a.run_id
                WHERE (?1 IS NULL OR a.run_id = ?1)
                  AND (?2 IS NULL OR a.kind = ?2)
                  AND (?3 IS NULL OR a.artifact_type = ?3)
                  AND (?4 IS NULL OR r.kind = ?4)
                  AND (?5 IS NULL OR r.component_id = ?5)
                  AND {age}
                ORDER BY a.created_at ASC, a.id ASC
                LIMIT {limit}
                "#,
            ))
            .map_err(sqlite_error("prepare artifact cleanup candidates"))?;
        let rows = statement
            .query_map(params_from_iter(values), row_to_artifact_cleanup_candidate)
            .map_err(sqlite_error("list artifact cleanup candidates"))?;

        collect_rows(rows, "collect artifact cleanup candidates")
    }

    /// Fetch dependent artifacts with one indexed lookup over the selected run page.
    pub(crate) fn terminal_retention_artifacts(
        &self,
        run_ids: &[String],
        limit: usize,
    ) -> Result<Vec<ArtifactCleanupCandidateRecord>> {
        let ids = serde_json::to_string(run_ids)
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        let mut statement = self
            .connection
            .prepare(
                "SELECT a.id, a.run_id, a.kind, a.artifact_type, a.path, a.url,
                    a.public_url, a.viewer_url, a.viewer_links_json, a.sha256,
                    a.size_bytes, a.mime, a.metadata_json, a.created_at,
                    r.kind, r.component_id, r.started_at, r.status
             FROM json_each(?1) ids
             CROSS JOIN runs r ON r.id = ids.value
             CROSS JOIN artifacts a ON a.run_id = r.id
             ORDER BY ids.key
             LIMIT ?2",
            )
            .map_err(sqlite_error("prepare terminal run artifacts"))?;
        let rows = statement
            .query_map(params![ids, limit], row_to_artifact_cleanup_candidate)
            .map_err(sqlite_error("read terminal run artifacts"))?;
        collect_rows(rows, "collect terminal run artifacts")
    }

    pub fn delete_artifact_record(&self, artifact_id: &str) -> Result<bool> {
        validate_required("artifact_id", artifact_id)?;
        let rows = execute_with_retry(&self.connection, "delete artifact record", || {
            self.connection
                .execute("DELETE FROM artifacts WHERE id = ?1", [artifact_id])
        })?;
        Ok(rows > 0)
    }

    pub fn record_trace_run(&self, record: NewTraceRunRecord) -> Result<TraceRunRecord> {
        let run_id = record.run_id.clone();
        validate_required("run_id", &record.run_id)?;
        validate_required("component_id", &record.component_id)?;
        validate_required("scenario_id", &record.scenario_id)?;
        validate_required("status", &record.status)?;
        if self.get_run(&record.run_id)?.is_none() {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!("run record not found: {}", record.run_id),
                Some(record.run_id),
                None,
            ));
        }
        let metadata_json = serialize_metadata(&record.metadata_json)?;

        execute_with_retry(&self.connection, "insert trace run record", || {
            self.connection.execute(
                r#"
                INSERT INTO trace_runs(
                    run_id,
                    component_id,
                    rig_id,
                    scenario_id,
                    status,
                    baseline_status,
                    metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(run_id) DO UPDATE SET
                    component_id = excluded.component_id,
                    rig_id = excluded.rig_id,
                    scenario_id = excluded.scenario_id,
                    status = excluded.status,
                    baseline_status = excluded.baseline_status,
                    metadata_json = excluded.metadata_json
                "#,
                params![
                    record.run_id,
                    record.component_id,
                    record.rig_id,
                    record.scenario_id,
                    record.status,
                    record.baseline_status,
                    metadata_json,
                ],
            )
        })?;

        self.get_trace_run(&run_id)?.ok_or_else(|| {
            Error::internal_unexpected(format!(
                "Inserted trace run record {} but could not read it back",
                run_id
            ))
        })
    }

    pub fn get_trace_run(&self, run_id: &str) -> Result<Option<TraceRunRecord>> {
        validate_required("run_id", run_id)?;
        self.connection
            .query_row(
                r#"
                SELECT run_id, component_id, rig_id, scenario_id, status, baseline_status,
                       metadata_json
                FROM trace_runs
                WHERE run_id = ?1
                "#,
                [run_id],
                row_to_trace_run_record,
            )
            .optional()
            .map_err(sqlite_error("read trace run record"))
    }

    pub fn record_trace_span(&self, record: NewTraceSpanRecord) -> Result<TraceSpanRecord> {
        let run_id = record.run_id.clone();
        validate_required("run_id", &record.run_id)?;
        validate_required("span_id", &record.span_id)?;
        validate_required("status", &record.status)?;
        if self.get_run(&record.run_id)?.is_none() {
            return Err(Error::validation_invalid_argument(
                "run_id",
                format!("run record not found: {}", record.run_id),
                Some(record.run_id),
                None,
            ));
        }
        let id = Uuid::new_v4().to_string();
        let metadata_json = serialize_metadata(&record.metadata_json)?;

        execute_with_retry(&self.connection, "insert trace span record", || {
            self.connection.execute(
                r#"
                INSERT INTO trace_spans(
                    id,
                    run_id,
                    span_id,
                    status,
                    duration_ms,
                    from_event,
                    to_event,
                    metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                "#,
                params![
                    id,
                    record.run_id,
                    record.span_id,
                    record.status,
                    record.duration_ms,
                    record.from_event,
                    record.to_event,
                    metadata_json,
                ],
            )
        })?;

        self.list_trace_spans(&run_id)?
            .into_iter()
            .find(|span| span.id == id)
            .ok_or_else(|| {
                Error::internal_unexpected(format!(
                    "Inserted trace span record {id} but could not read it back"
                ))
            })
    }

    pub fn list_trace_spans(&self, run_id: &str) -> Result<Vec<TraceSpanRecord>> {
        validate_required("run_id", run_id)?;
        let mut statement = self
            .connection
            .prepare(
                r#"
                SELECT id, run_id, span_id, status, duration_ms, from_event, to_event,
                       metadata_json
                FROM trace_spans
                WHERE run_id = ?1
                ORDER BY rowid ASC
                "#,
            )
            .map_err(sqlite_error("prepare list trace span records"))?;
        let rows = statement
            .query_map([run_id], row_to_trace_span_record)
            .map_err(sqlite_error("list trace span records"))?;

        collect_rows(rows, "collect trace span records")
    }

    fn get_trace_span(&self, trace_span_id: &str) -> Result<Option<TraceSpanRecord>> {
        validate_required("trace_span_id", trace_span_id)?;
        self.connection
            .query_row(
                r#"
                SELECT id, run_id, span_id, status, duration_ms, from_event, to_event,
                       metadata_json
                FROM trace_spans
                WHERE id = ?1
                "#,
                [trace_span_id],
                row_to_trace_span_record,
            )
            .optional()
            .map_err(sqlite_error("read trace span record"))
    }

    pub fn import_trace_span(&self, span: &TraceSpanRecord) -> Result<()> {
        validate_required("trace_span.id", &span.id)?;
        if self.get_run(&span.run_id)?.is_none() {
            return Err(Error::validation_invalid_argument(
                "trace_span.run_id",
                format!("referenced run record not found: {}", span.run_id),
                Some(span.run_id.clone()),
                None,
            ));
        }
        if let Some(existing) = self.get_trace_span(&span.id)? {
            return ensure_identical("trace_span", &span.id, &existing, span);
        }
        let metadata_json = serialize_metadata(&span.metadata_json)?;
        execute_with_retry(&self.connection, "import trace span record", || {
            self.connection.execute(
                r#"
                INSERT INTO trace_spans(
                    id,
                    run_id,
                    span_id,
                    status,
                    duration_ms,
                    from_event,
                    to_event,
                    metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                "#,
                params![
                    span.id,
                    span.run_id,
                    span.span_id,
                    span.status,
                    span.duration_ms,
                    span.from_event,
                    span.to_event,
                    metadata_json,
                ],
            )
        })?;
        Ok(())
    }
}

fn publication_artifact_path(
    artifact_root: &Path,
    run_id: &str,
    artifact_id: &str,
    source: &Path,
    publication_id: &str,
) -> Result<PathBuf> {
    let canonical = persisted_artifact_path_at(artifact_root, run_id, artifact_id, source)?;
    let file_name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::internal_unexpected("persisted artifact path has no filename"))?;
    let published_name = format!("{publication_id}-{file_name}");
    if published_name.len() <= PUBLICATION_ARTIFACT_FILENAME_LIMIT {
        return Ok(canonical.with_file_name(published_name));
    }

    Ok(canonical.with_file_name(format!(
        "{publication_id}-sha256-{:x}",
        Sha256::digest(file_name.as_bytes())
    )))
}

/// Hash a directory tree independent of traversal order. Paths and entry types
/// are included so a rename or file/directory swap cannot reuse prior evidence.
pub fn directory_tree_sha256(path: &Path) -> Result<String> {
    let mut entries = Vec::new();
    collect_directory_tree_entries(path, Path::new(""), &mut entries)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut digest = homeboy_engine_primitives::content_hash::Sha256::default();
    for (relative, kind, content) in entries {
        digest.update(relative.as_os_str().as_encoded_bytes());
        digest.update([0]);
        digest.update(kind.as_bytes());
        digest.update([0]);
        digest.update(content.as_bytes());
        digest.update([0]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn collect_directory_tree_entries(
    root: &Path,
    relative: &Path,
    entries: &mut Vec<(PathBuf, &'static str, String)>,
) -> Result<()> {
    let directory = root.join(relative);
    let mut children = fs::read_dir(&directory)
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("read {}", directory.display())),
            )
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("read {}", directory.display())),
            )
        })?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let child_relative = relative.join(child.file_name());
        let metadata = child.file_type().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("stat {}", child.path().display())),
            )
        })?;
        if metadata.is_dir() {
            entries.push((child_relative.clone(), "directory", String::new()));
            collect_directory_tree_entries(root, &child_relative, entries)?;
        } else if metadata.is_file() {
            entries.push((
                child_relative,
                "file",
                crate::artifact_metadata::sha256_file(&child.path())?,
            ));
        } else {
            return Err(Error::validation_invalid_argument(
                "path",
                format!(
                    "artifact directory contains unsupported entry: {}",
                    child.path().display()
                ),
                Some(child.path().display().to_string()),
                None,
            ));
        }
    }
    Ok(())
}

fn remote_projection_identity_matches(
    existing: &ArtifactRecord,
    incoming: &ArtifactRecord,
) -> bool {
    existing.id == incoming.id
        && existing.run_id == incoming.run_id
        && existing.kind == incoming.kind
        && existing.artifact_type == "remote_file"
        && existing.path == incoming.path
        && existing.url == incoming.url
        && existing.public_url == incoming.public_url
        && existing.viewer_url == incoming.viewer_url
        && existing.viewer_links == incoming.viewer_links
        && existing.sha256 == incoming.sha256
        && existing.size_bytes == incoming.size_bytes
        && existing.mime == incoming.mime
        && existing.metadata_json == incoming.metadata_json
}

/// Refuse to stage artifact bytes onto a filesystem that has definitively run
/// out, and warn once when it is below the configured reserve.
///
/// Publication is the right place for this gate. It is the last moment before
/// homeboy writes potentially very large bytes, and a copy that dies partway
/// through `ENOSPC` leaves a `.artifact-<uuid>.staging` sibling behind — the
/// crash residue `cleanup_orphaned_artifact_bytes` exists to reap. Refusing
/// before the copy converts a leak plus an undifferentiated IO failure into one
/// named `storage.exhausted` error the operator can act on (#11127, #10603).
///
/// Only a measured zero blocks; a breached reserve warns. See
/// [`crate::capacity`] for why the ladder is lopsided.
fn preflight_artifact_capacity(stored_path: &Path) -> Result<()> {
    // Probe the nearest existing ancestor: the run directory is often created
    // moments later, and a `statvfs` of a path that does not exist yet reports
    // nothing at all.
    let probe = stored_path
        .ancestors()
        .find(|candidate| candidate.exists())
        .unwrap_or(stored_path);
    let preflight = crate::capacity::preflight_capacity(
        probe,
        "artifact publication",
        crate::capacity::CapacityReserve::configured(),
    );
    match preflight.into_result()? {
        Some(warning) => {
            warn_artifact_capacity_once(&warning);
            Ok(())
        }
        None => Ok(()),
    }
}

/// A reserve breach is a standing condition, not a per-artifact event. Warning
/// once per process keeps it visible without burying the run's real output
/// under one line per published file.
fn warn_artifact_capacity_once(warning: &str) {
    static WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    WARNED.get_or_init(|| {
        eprintln!("Warning: {warning}. Reclaim capacity with `homeboy cleanup --apply`.");
    });
}

fn staged_artifact_path(stored_path: &Path, staging_id: Uuid) -> std::path::PathBuf {
    // Keep sibling staging names well below common NAME_MAX limits regardless of
    // the content-addressed final artifact name.
    stored_path.with_file_name(format!(".artifact-{staging_id}.staging"))
}

fn remove_publication_path(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            fs::remove_dir_all(path).ok();
        }
        Ok(_) => {
            fs::remove_file(path).ok();
        }
        Err(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::ArtifactViewerLink;
    use crate::test_support::with_isolated_home;
    use std::collections::BTreeSet;
    use std::sync::mpsc;

    /// The preflight gates every publication path, so a healthy filesystem must
    /// admit a write even when the target directory does not exist yet — the
    /// run directory is frequently created moments after the path is computed,
    /// and probing a non-existent path measures nothing at all.
    #[test]
    fn the_capacity_preflight_probes_the_nearest_existing_ancestor() {
        with_isolated_home(|home| {
            let unborn = home
                .path()
                .join("not")
                .join("created")
                .join("yet")
                .join("artifact.bin");

            preflight_artifact_capacity(&unborn)
                .expect("an unborn target must not read as an unmeasurable filesystem");
        });
    }

    #[test]
    fn stable_artifact_id_publishes_copied_bytes_and_rejects_conflicts() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let source = home.path().join("source.patch");
            fs::write(&source, b"first bytes").expect("write source");

            let first = store
                .record_artifact_with_id(
                    &run.id,
                    "patch",
                    &source,
                    "stable-patch",
                    serde_json::json!({}),
                )
                .expect("first publication");
            assert_eq!(first.size_bytes, Some(11));
            assert_eq!(
                first.sha256,
                Some(crate::artifact_metadata::sha256_file(&source).expect("source hash"))
            );
            assert_eq!(
                fs::read(&first.path).expect("persisted bytes"),
                b"first bytes"
            );

            let replay = store
                .record_artifact_with_id(
                    &run.id,
                    "patch",
                    &source,
                    "stable-patch",
                    serde_json::json!({}),
                )
                .expect("identical replay");
            assert_eq!(replay.id, first.id);

            fs::write(&source, b"different bytes").expect("rewrite source");
            assert!(store
                .record_artifact_with_id(
                    &run.id,
                    "patch",
                    &source,
                    "stable-patch",
                    serde_json::json!({}),
                )
                .is_err());
            assert_eq!(
                fs::read(&first.path).expect("original persisted bytes"),
                b"first bytes"
            );
            let stored_directory = Path::new(&first.path).parent().expect("stored directory");
            assert!(fs::read_dir(stored_directory)
                .expect("stored directory entries")
                .all(|entry| !entry
                    .expect("stored directory entry")
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".artifact-")));
        });
    }

    #[test]
    fn opened_artifact_snapshot_uses_bytes_from_the_open_descriptor() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let source = home.path().join("test-results.json");
            let replacement = home.path().join("replacement.json");
            fs::write(&source, b"original bytes").expect("write original source");
            let mut opened = fs::File::open(&source).expect("open original source");
            fs::write(&replacement, b"replacement bytes").expect("write replacement source");
            fs::rename(&replacement, &source).expect("replace source pathname");

            let artifact = store
                .record_artifact_from_open_file_with_metadata(
                    &run.id,
                    "test_artifact",
                    &mut opened,
                    serde_json::json!({ "locator": "artifact://files/test-results.json" }),
                )
                .expect("persist opened source");

            assert_eq!(
                fs::read(&source).expect("replacement bytes"),
                b"replacement bytes"
            );
            assert_eq!(
                fs::read(&artifact.path).expect("persisted bytes"),
                b"original bytes"
            );
        });
    }

    #[test]
    fn verified_opened_artifact_rejects_digest_mismatch_without_publishing() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let source = home.path().join("source.patch");
            fs::write(&source, b"trusted bytes").expect("write source");
            let mut opened = fs::File::open(&source).expect("open source");

            let error = store
                .record_verified_artifact_from_open_file_with_id(
                    &run.id,
                    "patch",
                    &mut opened,
                    "verified-patch",
                    13,
                    "0000000000000000000000000000000000000000000000000000000000000000",
                    serde_json::json!({}),
                )
                .expect_err("wrong digest rejects the descriptor bytes");
            assert!(error.message.contains("do not match"));
            assert!(store
                .get_artifact("verified-patch")
                .expect("lookup")
                .is_none());
        });
    }

    #[test]
    fn verified_opened_artifact_uses_pre_replacement_descriptor_bytes() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let source = home.path().join("source.patch");
            let replacement = home.path().join("replacement.patch");
            let trusted = b"trusted bytes";
            fs::write(&source, trusted).expect("write trusted source");
            let expected_sha256 = crate::artifact_metadata::sha256_file(&source).expect("hash");
            let mut opened = fs::File::open(&source).expect("open trusted source");
            fs::write(&replacement, b"poison bytes").expect("write replacement");
            fs::rename(&replacement, &source).expect("replace source pathname");

            let artifact = store
                .record_verified_artifact_from_open_file_with_id(
                    &run.id,
                    "patch",
                    &mut opened,
                    "verified-patch",
                    i64::try_from(trusted.len()).expect("trusted size"),
                    &expected_sha256,
                    serde_json::json!({}),
                )
                .expect("publish trusted descriptor bytes");
            assert_eq!(
                fs::read(&source).expect("replacement bytes"),
                b"poison bytes"
            );
            assert_eq!(fs::read(artifact.path).expect("stored bytes"), trusted);
        });
    }

    #[test]
    fn atomic_publication_rolls_back_earlier_artifacts_and_retries_cleanly() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let first = home.path().join("first.json");
            let second = home.path().join("second.json");
            fs::write(&first, b"first").expect("first bytes");
            fs::write(&second, b"second").expect("second bytes");
            let publication = |id: &str, source_path: PathBuf| ArtifactPublication {
                id: id.to_string(),
                kind: "test".to_string(),
                source_path,
                mime: None,
                metadata_json: serde_json::json!({}),
                expected_size_bytes: None,
                expected_sha256: None,
                artifact_type: ArtifactPublicationType::File,
            };

            let error = store
                .publish_run_artifacts_atomically(
                    &run,
                    &[
                        publication("first", first.clone()),
                        publication("second", home.path().join("missing.json")),
                    ],
                )
                .expect_err("later source failure rolls back earlier publication");
            assert_eq!(error.code.as_str(), "internal.io_error");
            assert!(store.get_artifact("first").expect("first lookup").is_none());

            let published = store
                .publish_run_artifacts_atomically(
                    &run,
                    &[publication("first", first), publication("second", second)],
                )
                .expect("retry publishes complete set");
            assert_eq!(published.len(), 2);
            assert!(published
                .iter()
                .all(|artifact| Path::new(&artifact.path).is_file()));
        });
    }

    #[test]
    fn atomic_publication_keeps_mixed_artifacts_invisible_until_complete() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let seed = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("seed run");
            let mut run = seed.clone();
            run.id = "mixed-atomic-run".to_string();
            let file = home.path().join("evidence.json");
            let directory = home.path().join("visuals");
            fs::write(&file, b"evidence").expect("file");
            fs::create_dir_all(&directory).expect("directory");
            fs::write(directory.join("diff.png"), b"diff").expect("directory file");
            let file_hash = crate::artifact_metadata::sha256_file(&file).expect("file hash");
            let tree_hash = directory_tree_sha256(&directory).expect("tree hash");
            let publication = |id: &str, source_path: PathBuf, artifact_type| ArtifactPublication {
                id: id.to_string(),
                kind: "evidence".to_string(),
                source_path,
                mime: None,
                metadata_json: serde_json::json!({}),
                expected_size_bytes: None,
                expected_sha256: None,
                artifact_type,
            };

            store
                .publish_run_artifacts_atomically(
                    &run,
                    &[
                        publication("file", file.clone(), ArtifactPublicationType::File),
                        publication(
                            "missing-directory",
                            home.path().join("missing-directory"),
                            ArtifactPublicationType::Directory,
                        ),
                    ],
                )
                .expect_err("mixed staging failure");
            assert!(store.get_run(&run.id).expect("run lookup").is_none());
            assert!(store.get_artifact("file").expect("file lookup").is_none());

            let directory_only = RunRecord {
                id: "directory-only-run".to_string(),
                ..run.clone()
            };
            let directory_records = store
                .publish_run_artifacts_atomically(
                    &directory_only,
                    &[ArtifactPublication {
                        expected_sha256: Some(tree_hash.clone()),
                        ..publication(
                            "directory",
                            directory.clone(),
                            ArtifactPublicationType::Directory,
                        )
                    }],
                )
                .expect("directory-only publication");
            assert_eq!(directory_records[0].artifact_type, "directory");
            assert_eq!(
                directory_records[0].sha256.as_deref(),
                Some(tree_hash.as_str())
            );

            let mixed = RunRecord {
                id: "mixed-success-run".to_string(),
                ..run
            };
            let records = store
                .publish_run_artifacts_atomically(
                    &mixed,
                    &[
                        ArtifactPublication {
                            expected_sha256: Some(file_hash),
                            ..publication("mixed-file", file, ArtifactPublicationType::File)
                        },
                        ArtifactPublication {
                            expected_sha256: Some(tree_hash.clone()),
                            ..publication(
                                "mixed-directory",
                                directory,
                                ArtifactPublicationType::Directory,
                            )
                        },
                    ],
                )
                .expect("mixed publication");
            assert_eq!(records.len(), 2);
            assert!(records
                .iter()
                .any(|artifact| artifact.artifact_type == "file"));
            assert!(records
                .iter()
                .any(|artifact| artifact.sha256.as_deref() == Some(tree_hash.as_str())));
        });
    }

    #[test]
    fn atomic_publication_bounds_oversized_final_filename() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let source = home.path().join(format!(
                "private-sha256-{}-agent-task-plan.json",
                "a".repeat(64)
            ));
            fs::write(&source, b"private plan").expect("write private plan");
            let artifact_id = format!("agent-task-{}", "b".repeat(140));

            let published = store
                .publish_run_artifacts_atomically(
                    &run,
                    &[ArtifactPublication {
                        id: artifact_id,
                        kind: "executor-input".to_string(),
                        source_path: source,
                        mime: None,
                        metadata_json: serde_json::json!({}),
                        expected_size_bytes: None,
                        expected_sha256: None,
                        artifact_type: ArtifactPublicationType::File,
                    }],
                )
                .expect("publish oversized private artifact");

            let path = Path::new(&published[0].path);
            assert!(path.is_file());
            assert_eq!(fs::read(path).expect("published bytes"), b"private plan");
            assert!(
                path.file_name()
                    .expect("published filename")
                    .as_encoded_bytes()
                    .len()
                    <= PUBLICATION_ARTIFACT_FILENAME_LIMIT
            );
        });
    }

    #[test]
    fn bounded_reconciliation_recovers_unfinished_journaled_finalization() {
        with_isolated_home(|home| {
            let database = home.path().join("observation.sqlite");
            let store = ObservationStore::open_initialized_at(&database).expect("store");
            let staging = home.path().join("orphan.staging");
            let final_path = home.path().join("orphan.final");
            fs::write(&staging, b"staged").expect("staging bytes");
            fs::write(&final_path, b"finalized before crash").expect("final bytes");
            store.connection.execute(
                "INSERT INTO artifact_publication_intents(publication_id, artifact_id, staging_path, final_path, owner_token, lease_expires_at_ms) VALUES ('crash', 'artifact', ?1, ?2, 'dead-owner', 0)",
                params![staging.display().to_string(), final_path.display().to_string()],
            ).expect("journal intent");
            drop(store);

            let recovered = ObservationStore::open_initialized_at(&database).expect("reopen store");
            recovered
                .reconcile_unfinished_artifact_publications_with_retry(|| {})
                .expect("reconcile expired publication");
            assert!(!staging.exists());
            assert!(!final_path.exists());
            let intents: i64 = recovered
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM artifact_publication_intents",
                    [],
                    |row| row.get(0),
                )
                .expect("count intents");
            assert_eq!(intents, 0);
        });
    }

    #[test]
    fn reconciliation_eventually_recovers_after_a_rollback_writer_lock() {
        with_isolated_home(|home| {
            let database = home.path().join("observation.sqlite");
            let connection = schema::open_connection(&database).expect("open schema");
            schema::ensure_schema(&connection, &database).expect("apply schema");
            connection
                .execute_batch("PRAGMA journal_mode=DELETE;")
                .expect("use rollback journal mode");
            let store = ObservationStore {
                connection,
                path: database.clone(),
                readonly: false,
                roots: None,
            };
            let staging = home.path().join("retry.staging");
            let final_path = home.path().join("retry.final");
            fs::write(&staging, b"staged").expect("staging bytes");
            fs::write(&final_path, b"finalized before crash").expect("final bytes");
            store.connection.execute(
                "INSERT INTO artifact_publication_intents(publication_id, artifact_id, staging_path, final_path, owner_token, lease_expires_at_ms) VALUES ('retry', 'artifact', ?1, ?2, 'dead-owner', 0)",
                params![staging.display().to_string(), final_path.display().to_string()],
            ).expect("journal intent");
            let writer = rusqlite::Connection::open(&database).expect("open locking connection");
            writer
                .execute_batch("BEGIN IMMEDIATE;")
                .expect("hold rollback writer lock");

            let (retry_started_tx, retry_started_rx) = mpsc::sync_channel(0);
            let (release_retry_tx, release_retry_rx) = mpsc::sync_channel(0);
            let worker = std::thread::spawn(move || {
                store.reconcile_unfinished_artifact_publications_with_retry(|| {
                    retry_started_tx.send(()).expect("report retry");
                    release_retry_rx.recv().expect("release retry");
                })
            });
            retry_started_rx
                .recv()
                .expect("reconciliation attempted while locked");
            writer
                .execute_batch("COMMIT;")
                .expect("release writer lock");
            release_retry_tx.send(()).expect("resume reconciliation");
            worker
                .join()
                .expect("reconciliation worker joined")
                .expect("reconciliation recovers after lock release");

            assert!(!staging.exists());
            assert!(!final_path.exists());
            let check = rusqlite::Connection::open(database).expect("open check connection");
            let intents: i64 = check
                .query_row(
                    "SELECT COUNT(*) FROM artifact_publication_intents WHERE publication_id = 'retry'",
                    [],
                    |row| row.get(0),
                )
                .expect("count recovered intents");
            assert_eq!(intents, 0);
        });
    }

    #[test]
    fn bounded_reconciliation_reclaims_v10_null_lease_intent_as_stale() {
        with_isolated_home(|home| {
            let database = home.path().join("observation.sqlite");
            let store = ObservationStore::open_initialized_at(&database).expect("store");
            let staging = home.path().join("legacy.staging");
            let final_path = home.path().join("legacy.final");
            fs::write(&staging, b"staged").expect("staging bytes");
            fs::write(&final_path, b"final").expect("final bytes");
            store.connection.execute(
                "INSERT INTO artifact_publication_intents(publication_id, artifact_id, staging_path, final_path, owner_token, lease_expires_at_ms) VALUES ('legacy', 'artifact', ?1, ?2, NULL, NULL)",
                params![staging.display().to_string(), final_path.display().to_string()],
            ).expect("legacy intent");
            drop(store);

            let reopened =
                ObservationStore::open_initialized_at(&database).expect("reopen migrated store");
            reopened
                .reconcile_unfinished_artifact_publications_with_retry(|| {})
                .expect("reconcile legacy publication");
            assert!(!staging.exists());
            assert!(!final_path.exists());
        });
    }

    #[test]
    fn bounded_reconciliation_preserves_a_live_publication_lease() {
        with_isolated_home(|home| {
            let database = home.path().join("observation.sqlite");
            let store = ObservationStore::open_initialized_at(&database).expect("store");
            let staging = home.path().join("live.staging");
            let final_path = home.path().join("live.final");
            fs::write(&staging, b"staged").expect("staging bytes");
            store.connection.execute(
                "INSERT INTO artifact_publication_intents(publication_id, artifact_id, staging_path, final_path, owner_token, lease_expires_at_ms) VALUES ('live', 'artifact', ?1, ?2, 'owner', ?3)",
                params![staging.display().to_string(), final_path.display().to_string(), chrono::Utc::now().timestamp_millis() + PUBLICATION_LEASE_MS],
            ).expect("journal live intent");

            let second = ObservationStore::open_initialized_at(&database).expect("second store");
            second
                .reconcile_unfinished_artifact_publications_with_retry(|| {})
                .expect("reconcile live publication");
            assert!(staging.exists());
            let intents: i64 = second.connection.query_row(
                "SELECT COUNT(*) FROM artifact_publication_intents WHERE publication_id = 'live'", [], |row| row.get(0),
            ).expect("count live intent");
            assert_eq!(intents, 1);
        });
    }

    #[test]
    fn finalization_after_lease_expiry_and_reclaim_never_advertises_files() {
        with_isolated_home(|home| {
            let database = home.path().join("observation.sqlite");
            let store = ObservationStore::open_initialized_at(&database).expect("store");
            let staging = home.path().join("paused.staging");
            let final_path = home.path().join("paused.final");
            fs::write(&staging, b"staged").expect("staging bytes");
            fs::write(&final_path, b"renamed before pause").expect("final bytes");
            store.connection.execute(
                "INSERT INTO artifact_publication_intents(publication_id, artifact_id, staging_path, final_path, owner_token, lease_expires_at_ms) VALUES ('paused', 'artifact', ?1, ?2, 'owner', 0)",
                params![staging.display().to_string(), final_path.display().to_string()],
            ).expect("journal intent");

            // Simulate a publisher paused past its lease while a second store
            // reclaims its exact intent and the already-renamed bytes.
            let reclaimer = ObservationStore::open_initialized_at(&database).expect("reclaimer");
            reclaimer
                .reconcile_unfinished_artifact_publications_with_retry(|| {})
                .expect("reconcile expired publication");
            assert!(!staging.exists());
            assert!(!final_path.exists());
            let tx = reclaimer
                .connection
                .unchecked_transaction()
                .expect("begin delayed finalization");
            let released = tx.execute(
                "DELETE FROM artifact_publication_intents WHERE publication_id = ?1 AND owner_token = ?2 AND lease_expires_at_ms >= ?3",
                params!["paused", "owner", chrono::Utc::now().timestamp_millis()],
            ).expect("verify delayed ownership");
            assert_eq!(released, 0, "reclaimed intent cannot finalize rows");
            tx.rollback().expect("rollback delayed finalization");
            assert!(reclaimer
                .get_run("paused-run")
                .expect("run lookup")
                .is_none());
            assert!(reclaimer
                .get_artifact("artifact")
                .expect("artifact lookup")
                .is_none());
        });
    }

    #[test]
    fn synthetic_cleanup_is_scoped_to_its_publication_token() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            for (id, token) in [("synthetic-a", "token-a"), ("synthetic-b", "token-b")] {
                store
                    .import_run(&RunRecord {
                        id: id.to_string(),
                        kind: "runner-exec".to_string(),
                        started_at: "2026-01-01T00:00:00Z".to_string(),
                        status: "running".to_string(),
                        cwd: Some(home.path().display().to_string()),
                        metadata_json: serde_json::json!({"lab": {"synthetic_publication_token": token}}),
                        ..Default::default()
                    })
                    .expect("synthetic run");
            }

            store
                .discard_synthetic_run("synthetic-a", "token-a")
                .expect("discard owned run");
            assert!(store.get_run("synthetic-a").expect("first run").is_none());
            assert!(store.get_run("synthetic-b").expect("second run").is_some());
            store
                .discard_synthetic_run("synthetic-b", "unrelated-token")
                .expect("ignore unowned run");
            assert!(store.get_run("synthetic-b").expect("second run").is_some());
        });
    }

    #[test]
    fn synthetic_run_claim_loser_cannot_discard_the_concurrent_winner() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let synthetic = |token: &str| RunRecord {
                id: "synthetic-concurrent".to_string(),
                kind: "runner-exec".to_string(),
                started_at: "2026-01-01T00:00:00Z".to_string(),
                status: "running".to_string(),
                cwd: Some(home.path().display().to_string()),
                metadata_json: serde_json::json!({"lab": {"synthetic_publication_token": token}}),
                ..Default::default()
            };
            let winner = synthetic("winner-token");
            let loser = synthetic("loser-token");

            assert!(store
                .import_synthetic_run(&winner, "winner-token")
                .expect("winner claims synthetic run"));
            assert!(!store
                .import_synthetic_run(&loser, "loser-token")
                .expect("loser observes winner"));
            store
                .discard_synthetic_run(&loser.id, "loser-token")
                .expect("loser rollback is idempotent");
            assert!(store.get_run(&winner.id).expect("winner run").is_some());
            store
                .discard_synthetic_run(&winner.id, "winner-token")
                .expect("winner rollback");
            assert!(store.get_run(&winner.id).expect("winner removed").is_none());
        });
    }

    #[test]
    fn directory_artifact_insert_failure_removes_only_the_tree_it_copied() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let source = home.path().join("directory-source");
            fs::create_dir_all(&source).expect("create source");
            fs::write(source.join("copied.txt"), b"copied bytes").expect("write source");

            for (artifact_id, preexisting) in [
                ("injected-directory-insert-failure", false),
                ("preexisting-directory-insert-failure", true),
            ] {
                let stored_path =
                    persisted_artifact_path(&run.id, artifact_id, &source).expect("persisted path");
                if preexisting {
                    fs::create_dir_all(&stored_path).expect("create stable tree");
                    fs::write(stored_path.join("stable.txt"), b"stable bytes")
                        .expect("write stable bytes");
                }
                store
                    .connection
                    .execute_batch(&format!(
                        "DROP TRIGGER IF EXISTS fail_directory_artifact_insert; CREATE TRIGGER fail_directory_artifact_insert BEFORE INSERT ON artifacts WHEN NEW.id = '{artifact_id}' BEGIN SELECT RAISE(ABORT, 'injected directory artifact insert failure'); END;"
                    ))
                    .expect("install insertion fault");

                let result = store.record_directory_artifact_with_id(
                    &run.id,
                    "evidence",
                    &source,
                    artifact_id,
                    serde_json::json!({}),
                );

                if preexisting {
                    assert!(result.is_err());
                    assert_eq!(
                        fs::read(stored_path.join("stable.txt")).expect("read stable bytes"),
                        b"stable bytes"
                    );
                    assert!(
                        !stored_path.join("copied.txt").exists(),
                        "an existing target must not be merged before a failed insert"
                    );
                } else {
                    let error = result.expect_err("injected insert failure");
                    assert!(error
                        .to_string()
                        .contains("injected directory artifact insert failure"));
                    assert!(
                        !stored_path.exists(),
                        "failed insert must not orphan copied bytes"
                    );
                }
                assert!(store
                    .get_artifact(artifact_id)
                    .expect("lookup artifact")
                    .is_none());
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_failure_removes_only_its_reserved_tree() {
        use std::os::unix::fs::symlink;

        with_isolated_home(|home| {
            let source = home.path().join("directory-source");
            fs::create_dir_all(&source).expect("create source");
            fs::write(source.join("copied.txt"), b"copied bytes").expect("write source");
            symlink("copied.txt", source.join("unsafe-link")).expect("create symlink");
            let target = home.path().join("directory-target");

            let error = copy_artifact_directory(&source, &target).expect_err("reject symlink");

            assert!(error.to_string().contains("unsupported entry"));
            assert!(!target.exists(), "partial copy must be rolled back");
        });
    }

    #[cfg(unix)]
    #[test]
    fn directory_copy_rejects_a_symlinked_target_parent() {
        use std::os::unix::fs::symlink;

        with_isolated_home(|home| {
            let source = home.path().join("directory-source");
            fs::create_dir_all(&source).expect("create source");
            fs::write(source.join("copied.txt"), b"copied bytes").expect("write source");
            let outside = home.path().join("outside");
            fs::create_dir(&outside).expect("create outside directory");
            let linked_parent = home.path().join("linked-parent");
            symlink(&outside, &linked_parent).expect("create parent symlink");

            let error = copy_artifact_directory(&source, &linked_parent.join("target"))
                .expect_err("reject symlinked target parent");

            assert!(error.to_string().contains("parent is a symlink"));
            assert!(!outside.join("target").exists());
        });
    }

    #[test]
    fn persisted_artifact_path_rejects_unsafe_identity_components() {
        let source = Path::new("evidence");
        assert!(persisted_artifact_path("../run", "artifact", source).is_err());
        assert!(persisted_artifact_path("run", "../artifact", source).is_err());
    }

    #[test]
    fn staging_paths_are_bounded_and_unique_for_long_final_names() {
        let root = Path::new("/artifacts/run");
        for final_name in ["a".repeat(240), "é".repeat(120)] {
            let stored_path = root.join(final_name);
            let staging_paths = [Uuid::from_u128(1), Uuid::from_u128(2)]
                .into_iter()
                .map(|staging_id| staged_artifact_path(&stored_path, staging_id))
                .collect::<Vec<_>>();
            let staging_names = staging_paths
                .iter()
                .map(|path| path.file_name().expect("staging file name").to_owned())
                .collect::<BTreeSet<_>>();

            assert_eq!(staging_names.len(), 2);
            for staging_path in staging_paths {
                assert_eq!(staging_path.parent(), Some(root));
                assert!(staging_path
                    .file_name()
                    .expect("staging file name")
                    .to_string_lossy()
                    .starts_with(".artifact-"));
                assert!(
                    staging_path
                        .file_name()
                        .expect("staging file name")
                        .to_string_lossy()
                        .len()
                        < 64
                );
            }
        }
    }

    #[test]
    fn long_artifact_names_persist_without_expanding_staging_names() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");

            for (index, name) in ["a".repeat(200), "é".repeat(100)].into_iter().enumerate() {
                let source = home.path().join(name);
                fs::write(&source, b"long filename artifact").expect("write source");
                let artifact = store
                    .record_artifact_with_id(
                        &run.id,
                        "evidence",
                        &source,
                        &format!("long-name-{index}"),
                        serde_json::json!({}),
                    )
                    .expect("persist long-name artifact");

                assert!(Path::new(&artifact.path).is_file());
                assert_eq!(
                    fs::read(&artifact.path).expect("persisted bytes"),
                    b"long filename artifact"
                );
            }
        });
    }

    #[test]
    fn verified_stable_fuzz_artifact_rejects_published_integrity_mismatch_before_copying() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("fuzz")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let source = home.path().join("fuzz-results.json");
            fs::write(&source, b"durable fuzz bytes").expect("write source");
            let size = i64::try_from(fs::metadata(&source).expect("metadata").len())
                .expect("test size fits i64");
            let sha256 = crate::artifact_metadata::sha256_file(&source).expect("source hash");

            let artifact = store
                .record_verified_artifact_with_id(
                    &run.id,
                    "fuzz_results",
                    &source,
                    "remote-fuzz-results",
                    Some(size),
                    Some(&sha256),
                    serde_json::json!({ "owner": "controller" }),
                )
                .expect("verified publication");
            assert_eq!(
                fs::read(&artifact.path).expect("controller bytes"),
                b"durable fuzz bytes"
            );

            let error = store
                .record_verified_artifact_with_id(
                    &run.id,
                    "fuzz_results",
                    &source,
                    "remote-fuzz-results-mismatch",
                    Some(size + 1),
                    Some(&sha256),
                    serde_json::json!({}),
                )
                .expect_err("published size mismatch must fail closed");
            assert_eq!(error.code, crate::ErrorCode::ValidationInvalidArgument);
            assert!(store
                .get_artifact("remote-fuzz-results-mismatch")
                .expect("lookup")
                .is_none());
        });
    }

    #[test]
    fn controller_owned_verified_fuzz_artifacts_survive_source_cleanup_and_remain_retrievable() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("fuzz")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let run_dir = crate::engine::run_dir::RunDir::create().expect("transient run dir");
            let fixtures = [
                ("fuzz-results", "fuzz_results", b"results".as_slice()),
                (
                    "execution-request",
                    "fuzz_execution_request",
                    b"request".as_slice(),
                ),
                (
                    "result-envelope",
                    "fuzz_result_envelope",
                    b"envelope".as_slice(),
                ),
                ("coverage", "fuzz_coverage", b"coverage".as_slice()),
            ];
            let mut expected = Vec::new();
            for (id, kind, bytes) in fixtures {
                let source = run_dir.step_file(id);
                fs::write(&source, bytes).expect("write runner artifact");
                let size = i64::try_from(bytes.len()).expect("test size fits i64");
                let sha256 = crate::artifact_metadata::sha256_file(&source).expect("source hash");
                store
                    .record_verified_artifact_with_id(
                        &run.id,
                        kind,
                        &source,
                        id,
                        Some(size),
                        Some(&sha256),
                        serde_json::json!({ "owner": "controller" }),
                    )
                    .expect("controller mirror records bytes");
                expected.push((id, size, sha256, bytes.to_vec()));
            }

            run_dir.cleanup();
            for (id, size, sha256, bytes) in expected {
                let artifact =
                    crate::observation::runs_service::resolve_artifact_for_run(&store, &run.id, id)
                        .expect("controller mirror resolves artifact after runner cleanup");
                let output = home.path().join("retrieved").join(id);
                let retrieved = crate::observation::runs_service::copy_local_file_artifact(
                    artifact,
                    Some(output.clone()),
                )
                .expect("controller mirror retrieves artifact while runner is unavailable");
                assert_eq!(retrieved.size_bytes, Some(size));
                assert_eq!(retrieved.sha256.as_deref(), Some(sha256.as_str()));
                assert_eq!(fs::read(output).expect("retrieved bytes"), bytes);
            }
        });
    }

    #[test]
    fn import_artifact_round_trips_public_link_metadata() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("fuzz")
                        .command("homeboy workload run --kind fuzz component-a")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");

            store
                .import_artifact(&ArtifactRecord {
                    id: "artifact-1".to_string(),
                    run_id: run.id.clone(),
                    kind: "fuzz_result_envelope".to_string(),
                    artifact_type: "remote_file".to_string(),
                    path: "/runner/private/fuzz-result-envelope.json".to_string(),
                    url: Some("https://example.com/raw/fuzz-result-envelope.json".to_string()),
                    public_url: Some("https://example.com/fuzz-result-envelope.json".to_string()),
                    viewer_url: Some("https://viewer.example.com/fuzz-result-envelope".to_string()),
                    viewer_links: vec![ArtifactViewerLink {
                        kind: "json".to_string(),
                        url: "https://viewer.example.com/fuzz-result-envelope".to_string(),
                        replay: None,
                    }],
                    sha256: None,
                    size_bytes: None,
                    mime: Some("application/json".to_string()),
                    metadata_json: serde_json::json!({ "schema": "test" }),
                    created_at: chrono::Utc::now().to_rfc3339(),
                })
                .expect("import artifact");

            let artifact = store
                .get_artifact("artifact-1")
                .expect("get artifact")
                .expect("artifact exists");

            assert_eq!(
                artifact.url.as_deref(),
                Some("https://example.com/raw/fuzz-result-envelope.json")
            );
            assert_eq!(
                artifact.public_url.as_deref(),
                Some("https://example.com/fuzz-result-envelope.json")
            );
            assert_eq!(
                artifact.viewer_url.as_deref(),
                Some("https://viewer.example.com/fuzz-result-envelope")
            );
            assert_eq!(artifact.viewer_links.len(), 1);
            assert_eq!(artifact.viewer_links[0].kind, "json");
        });
    }

    /// Every writer stores the opaque handle and the failure-diagnostic columns
    /// with the row itself. No reopen or maintenance pass stands between a
    /// write and a bounded projection or handle lookup that sees it, and a
    /// metadata update moves the diagnostic columns in the same statement.
    #[test]
    fn every_artifact_writer_stores_handle_and_diagnostic_columns_with_the_row() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let log = home.path().join("diagnostic.log");
            fs::write(&log, b"failure").expect("write log");
            let tree = home.path().join("tree");
            fs::create_dir_all(&tree).expect("create tree");
            fs::write(tree.join("a.txt"), b"a").expect("write tree file");
            let published = home.path().join("published.txt");
            fs::write(&published, b"published").expect("write published");

            let diagnostic_id = store
                .record_artifact_with_metadata(
                    &run.id,
                    "log",
                    &log,
                    serde_json::json!({ "failure_diagnostic": true, "failure_diagnostic_rank": 3 }),
                )
                .expect("file writer")
                .id;
            let directory_id = store
                .record_directory_artifact(&run.id, "tree", &tree)
                .expect("directory writer")
                .id;
            let url_id = store
                .record_url_artifact(&run.id, "link", "https://example.com/report")
                .expect("url writer")
                .id;
            store
                .import_artifact(&ArtifactRecord {
                    id: "imported".to_string(),
                    run_id: run.id.clone(),
                    kind: "imported".to_string(),
                    artifact_type: "file".to_string(),
                    path: published.display().to_string(),
                    url: None,
                    public_url: None,
                    viewer_url: None,
                    viewer_links: Vec::new(),
                    sha256: None,
                    size_bytes: None,
                    mime: None,
                    metadata_json: serde_json::json!({}),
                    created_at: chrono::Utc::now().to_rfc3339(),
                })
                .expect("import writer");
            store
                .publish_run_artifacts_atomically(
                    &run,
                    &[ArtifactPublication {
                        id: "published".to_string(),
                        kind: "report".to_string(),
                        source_path: published.clone(),
                        mime: None,
                        metadata_json: serde_json::json!({}),
                        expected_size_bytes: None,
                        expected_sha256: None,
                        artifact_type: ArtifactPublicationType::File,
                    }],
                )
                .expect("atomic publication writer");

            let missing: i64 = store
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM artifacts WHERE artifact_handle IS NULL OR failure_diagnostic IS NULL OR failure_diagnostic_rank IS NULL",
                    [],
                    |row| row.get(0),
                )
                .expect("count rows without index columns");
            assert_eq!(missing, 0, "every writer stores its index columns");

            let ids = [
                diagnostic_id.as_str(),
                directory_id.as_str(),
                url_id.as_str(),
                "imported",
                "published",
            ];
            for id in ids {
                let resolved = store
                    .get_artifact_for_handle(&artifact_handle(&run.id, id))
                    .expect("handle lookup")
                    .expect("handle resolves without a reopen");
                assert_eq!(resolved.id, id);
            }
            let projection = store
                .bounded_artifact_projection_for_runs(std::slice::from_ref(&run.id), 10)
                .expect("bounded projection");
            assert_eq!(projection.count, ids.len());
            assert_eq!(
                projection.diagnostic_handle,
                Some(artifact_handle(&run.id, &diagnostic_id))
            );

            store
                .update_artifact_metadata(
                    &directory_id,
                    serde_json::json!({ "failure_diagnostic": true, "failure_diagnostic_rank": 9 }),
                )
                .expect("promote directory diagnostic");
            store
                .update_artifact_metadata(&diagnostic_id, serde_json::json!({}))
                .expect("clear log diagnostic");
            let projection = store
                .bounded_artifact_projection_for_runs(std::slice::from_ref(&run.id), 10)
                .expect("bounded projection after update");
            assert_eq!(
                projection.diagnostic_handle,
                Some(artifact_handle(&run.id, &directory_id))
            );
        });
    }

    #[test]
    fn remote_projection_retry_preserves_inserted_row_lifecycle_time() {
        with_isolated_home(|home| {
            let store = ObservationStore::open_initialized().expect("store");
            let run = store
                .start_run(
                    crate::observation::NewRunRecordBuilder::new("test")
                        .cwd_path(home.path())
                        .build(),
                )
                .expect("run");
            let mut artifact = ArtifactRecord {
                id: "remote-projection".to_string(),
                run_id: run.id,
                kind: "patch".to_string(),
                artifact_type: "remote_file".to_string(),
                path: "runner-artifact://runner%2Fa/run%20b/patch".to_string(),
                url: None,
                public_url: None,
                viewer_url: None,
                viewer_links: Vec::new(),
                sha256: Some("abc".to_string()),
                size_bytes: Some(3),
                mime: Some("text/x-patch".to_string()),
                metadata_json: serde_json::json!({ "name": "patch" }),
                created_at: "2026-01-01T00:00:00Z".to_string(),
            };
            store.import_artifact(&artifact).expect("first projection");
            artifact.created_at = "2026-01-02T00:00:00Z".to_string();
            store
                .import_artifact(&artifact)
                .expect("retry after row insertion");
            assert_eq!(
                store
                    .get_artifact("remote-projection")
                    .expect("read projection")
                    .expect("projection")
                    .created_at,
                "2026-01-01T00:00:00Z"
            );
            artifact.path = "runner-artifact://runner%2Fa/run%20b/other".to_string();
            assert!(store.import_artifact(&artifact).is_err());
        });
    }
}

fn artifact_with_link_metadata(artifact: &ArtifactRecord) -> ArtifactRecord {
    let mut artifact = artifact.clone();
    if artifact.metadata_json.is_null() {
        artifact.metadata_json = serde_json::json!({});
    }
    if let Some(metadata) = artifact.metadata_json.as_object_mut() {
        if let Some(url) = artifact.url.as_ref() {
            metadata
                .entry("url".to_string())
                .or_insert_with(|| serde_json::Value::String(url.clone()));
        }
        if let Some(public_url) = artifact.public_url.as_ref() {
            metadata
                .entry("public_url".to_string())
                .or_insert_with(|| serde_json::Value::String(public_url.clone()));
        }
        if let Some(viewer_url) = artifact.viewer_url.as_ref() {
            metadata
                .entry("viewer_url".to_string())
                .or_insert_with(|| serde_json::Value::String(viewer_url.clone()));
        }
    }
    artifact
}
