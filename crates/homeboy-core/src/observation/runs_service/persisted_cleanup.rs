use std::collections::HashMap;

use super::terminal_file_state::{cook_retains_run, CookRetentionWalk};
use super::*;

/// Plan (and optionally apply) persisted-artifact cleanup against a freshly
/// opened store.
pub fn cleanup_persisted_artifacts(
    options: PersistedArtifactCleanupOptions,
) -> Result<PersistedArtifactCleanupOutcome> {
    let artifact_root = crate::artifacts::root()?;
    let store = ObservationStore::open_initialized()?;
    cleanup_persisted_artifacts_with_store(&store, &artifact_root, options)
}

/// Plan (and optionally apply) persisted-artifact cleanup against a store and
/// artifact root the caller already resolved.
pub fn cleanup_persisted_artifacts_with_store(
    store: &ObservationStore,
    artifact_root: &Path,
    options: PersistedArtifactCleanupOptions,
) -> Result<PersistedArtifactCleanupOutcome> {
    let now = Utc::now();
    let days = options.age_policy.default_days;
    if days < 0
        || Duration::try_days(days)
            .and_then(|age| now.checked_sub_signed(age))
            .is_none()
    {
        return Err(Error::validation_invalid_argument(
            "older_than_days",
            "retention age is outside the supported range",
            Some(days.to_string()),
            None,
        ));
    }
    let candidates = store.list_artifact_cleanup_candidates(ArtifactCleanupFilter {
        run_cutoffs: Some(options.age_policy.cutoffs(now)),
        run_id: options.run_id.clone(),
        kind: options.kind.clone(),
        artifact_type: options.artifact_type.clone(),
        run_kind: options.run_kind.clone(),
        component_id: options.component_id.clone(),
        limit: Some(options.limit),
    })?;

    let mut rows = Vec::new();
    let mut planned_record_count = 0;
    let mut planned_file_count = 0;
    let mut planned_directory_count = 0;
    let mut planned_size_bytes = 0;
    let mut removed_record_count = 0;
    let mut removed_file_count = 0;
    let mut removed_directory_count = 0;
    let mut removed_size_bytes = 0;
    let mut skipped_count = 0;

    let worktree_owners = match store.data_root() {
        Some(root) => crate::worktree::run_ids_owning_active_worktrees_in_root(root)?,
        None => Default::default(),
    };
    let mut walk = CookRetentionWalk::new(None);
    let mut cook_owners = HashMap::new();
    for candidate in &candidates {
        let run_id = &candidate.artifact.run_id;
        let skip_reason = if worktree_owners.contains(run_id) {
            Some("owning run still owns an active worktree")
        } else if let Some(root) = store
            .data_root()
            .filter(|_| candidate.run_kind == "agent-task")
        {
            let retained = match cook_owners.get(run_id) {
                Some(retained) => *retained,
                None => {
                    let retained = cook_retains_run(store, root, run_id, &mut walk)?;
                    cook_owners.insert(run_id, retained);
                    retained
                }
            };
            retained.then_some("owning run is still referenced by Cook, recovery, or publication")
        } else {
            None
        };
        let mut row = classify_persisted_artifact(candidate, artifact_root, skip_reason)?;
        if row.action == "remove" {
            planned_record_count += 1;
            planned_size_bytes += row.size_bytes;
            match row.artifact_type.as_str() {
                "directory" => planned_directory_count += 1,
                _ => planned_file_count += usize::from(row.exists),
            }
            if options.apply {
                apply_persisted_artifact_cleanup(store, &candidate.artifact, artifact_root)?;
                removed_record_count += 1;
                removed_size_bytes += row.size_bytes;
                match row.artifact_type.as_str() {
                    "directory" => removed_directory_count += 1,
                    _ => removed_file_count += usize::from(row.exists),
                }
                row.action = "removed".to_string();
            }
        } else {
            skipped_count += 1;
        }
        rows.push(row);
    }

    if options.run_id.is_none()
        && options.kind.is_none()
        && options.artifact_type.is_none()
        && options.run_kind.is_none()
        && options.component_id.is_none()
    {
        let (files, bytes) = store.sweep_metadata_payloads(options.apply)?;
        planned_file_count += files;
        planned_size_bytes += bytes;
        if options.apply {
            removed_file_count += files;
            removed_size_bytes += bytes;
        }
    }

    Ok(PersistedArtifactCleanupOutcome {
        dry_run: !options.apply,
        artifact_root: artifact_root.to_path_buf(),
        older_than_days: days,
        totals: CleanupSizeTotals {
            inspected_count: candidates.len(),
            planned_size_bytes,
            removed_size_bytes,
        },
        planned_record_count,
        planned_file_count,
        planned_directory_count,
        removed_record_count,
        removed_file_count,
        removed_directory_count,
        skipped_count,
        rows,
    })
}

pub(super) fn classify_persisted_artifact(
    candidate: &ArtifactCleanupCandidateRecord,
    artifact_root: &Path,
    skip_reason: Option<&str>,
) -> Result<PersistedArtifactCleanupRow> {
    let artifact = &candidate.artifact;
    let path = persisted_artifact_path_from_record(artifact_root, &artifact.path);
    let mut exists = false;
    let mut size_bytes = 0;
    let (action, reason) = if let Some(reason) = skip_reason {
        ("skip", reason)
    } else if !RunStatus::from_label(&candidate.run_status).is_some_and(RunStatus::is_terminal) {
        (
            "skip",
            "owning run is active or has an unknown lifecycle state",
        )
    } else if artifact.artifact_type == "url"
        || crate::execution_contract::is_remote_runner_artifact_path(&artifact.path)
        || EXECUTION_CONTRACT
            .artifacts
            .is_metadata_only_ref(&artifact.path)
    {
        ("skip", "artifact is not local persisted bytes")
    } else if let Some(metadata) = symlink_metadata_if_exists(&path)? {
        exists = true;
        if !path_is_within_root(&path, artifact_root) {
            ("skip", "existing artifact path is outside artifact root")
        } else if metadata.file_type().is_symlink() {
            ("skip", "artifact path is a symlink")
        } else {
            size_bytes = path_size_bytes(&path, &metadata)?;
            ("remove", "artifact bytes and DB row are eligible")
        }
    } else {
        ("remove", "artifact bytes are missing; DB row is stale")
    };

    Ok(PersistedArtifactCleanupRow {
        artifact_id: artifact.id.clone(),
        run_id: artifact.run_id.clone(),
        run_kind: candidate.run_kind.clone(),
        run_status: candidate.run_status.clone(),
        component_id: candidate.component_id.clone(),
        kind: artifact.kind.clone(),
        artifact_type: artifact.artifact_type.clone(),
        path: artifact.path.clone(),
        created_at: artifact.created_at.clone(),
        exists,
        action: action.to_string(),
        reason: reason.to_string(),
        size_bytes,
    })
}

fn apply_persisted_artifact_cleanup(
    store: &ObservationStore,
    artifact: &ArtifactRecord,
    artifact_root: &Path,
) -> Result<()> {
    let path = persisted_artifact_path_from_record(artifact_root, &artifact.path);
    remove_persisted_artifact_bytes(&path, artifact_root)?;
    store.delete_artifact_record(&artifact.id)?;
    Ok(())
}

/// Remove one local persisted artifact after the caller has selected it from a
/// validated cleanup plan. This deliberately leaves its database record for a
/// higher-level lifecycle transaction to remove with its owning run.
pub(super) fn remove_persisted_artifact_bytes(path: &Path, artifact_root: &Path) -> Result<bool> {
    if let Some(metadata) = symlink_metadata_if_exists(path)? {
        if metadata.file_type().is_symlink() || !path_is_within_root(path, artifact_root) {
            return Err(Error::validation_invalid_argument(
                "path",
                "artifact path failed cleanup safety revalidation",
                Some(path.display().to_string()),
                None,
            ));
        }
        if metadata.is_dir() {
            fs::remove_dir_all(path).map_err(|err| persisted_artifact_remove_error(path, err))?;
        } else {
            fs::remove_file(path).map_err(|err| persisted_artifact_remove_error(path, err))?;
        }
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn persisted_artifact_path_from_record(artifact_root: &Path, raw: &str) -> PathBuf {
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        path
    } else {
        artifact_root.join(path)
    }
}

pub(crate) fn symlink_metadata_if_exists(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::internal_io(
            err.to_string(),
            Some(format!("read persisted artifact {}", path.display())),
        )),
    }
}

pub(crate) fn path_is_within_root(path: &Path, artifact_root: &Path) -> bool {
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    match (fs::canonicalize(artifact_root), fs::canonicalize(path)) {
        (Ok(root), Ok(candidate)) => candidate != root && candidate.starts_with(root),
        _ => false,
    }
}

fn path_size_bytes(path: &Path, _metadata: &fs::Metadata) -> Result<u64> {
    use crate::cleanup::path_usage::{measure_path, PathUsageOptions};

    measure_path(
        path,
        PathUsageOptions {
            skip_symlinks: true,
            ..Default::default()
        },
    )
    .map(|result| result.usage.logical_bytes)
}

fn persisted_artifact_remove_error(path: &Path, err: io::Error) -> Error {
    Error::internal_io(
        err.to_string(),
        Some(format!("remove persisted artifact {}", path.display())),
    )
}
