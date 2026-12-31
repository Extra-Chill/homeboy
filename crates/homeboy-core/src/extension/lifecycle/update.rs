//! Extension update lifecycle.
//!
//! Cohesive group extracted from the lifecycle root: pulling latest changes for
//! cloned and linked extensions, reconciling source metadata, and reporting
//! available updates. Kept in a sibling module so the lifecycle root stays under
//! the structural line/item thresholds (#5241).

use std::path::{Path, PathBuf};

use homeboy_core::error::{Error, Result};
use homeboy_core::git;
use homeboy_core::paths;

use super::install_sources::{install_linked_shared_assets, rename_dir, resolve_cloned_extension};
use super::source::{
    dirty_path_from_status_line, is_generated_extension_metadata_path, managed_snapshot_path,
    managed_snapshot_source,
};
use super::{source_metadata, UpdateResult};
use crate::extension::catalog::{is_extension_linked, load_extension};
use homeboy_extension_contract::update_output::ExtensionSourceUpdate;

pub const OPERATOR_PIN_PREFIX: &str = "Kept operator-pinned extension";

pub const LINKED_SOURCE_DIVERGENCE_PREFIX: &str =
    "Linked extension source repository differs from declared source";

/// Report a linked checkout whose origin no longer matches its manifest.
/// Missing identity on either side is not evidence of divergence.
pub fn linked_extension_source_divergence(extension_id: &str) -> Option<Error> {
    if !is_extension_linked(extension_id) {
        return None;
    }
    let extension_dir = paths::extension(extension_id).ok()?;
    let source_dir = linked_source_dir(&extension_dir).ok()?;
    let git_root = linked_extension_git_root(extension_id, &source_dir).ok()?;
    let manifest = load_extension(extension_id).ok()?;
    let declared = manifest.source_url.as_deref()?.trim();
    let origin = git::remote_origin_url(&git_root)?;
    let origin = origin.trim();
    if declared.is_empty()
        || origin.is_empty()
        || super::install_sources::same_extension_source(origin, declared)
    {
        return None;
    }
    Some(Error::validation_invalid_argument(
        "extension_id",
        format!("{LINKED_SOURCE_DIVERGENCE_PREFIX} for {extension_id}: link {} -> {}; checkout origin: {origin}; declared source_url: {declared}", extension_dir.display(), source_dir.display()),
        Some(extension_id.to_string()),
        None,
    )
    .with_hint(format!("homeboy extension install {declared} --id {extension_id} --replace"))
    .with_hint(format!("homeboy extension relink {extension_id} <path to a checkout of the declared source>")))
}

/// Resolve each extracted source URL/ref once for a sweep. Failed lookups are
/// retained too, so every member falls through to refresh without retrying.
pub fn resolve_update_revisions(
    extension_ids: &[String],
) -> std::collections::HashMap<String, Option<String>> {
    let mut groups = std::collections::HashMap::<_, Vec<String>>::new();
    for id in extension_ids {
        let Ok(dir) = paths::extension(id) else {
            continue;
        };
        let requested_ref = read_source_requested_ref(&dir);
        // Release lines must select their checkout revision by version, not by
        // the exact pin. Snapshots need source recovery instead of a lookup.
        if is_extension_linked(id)
            || dir.join(".git").exists()
            || managed_snapshot_path(&dir).is_some()
            || release_line_version(id, requested_ref.as_deref()).is_some()
        {
            continue;
        }
        if let Ok(source) = source_metadata::resolve_source_url_read_only(id) {
            groups
                .entry((source, requested_ref))
                .or_default()
                .push(id.clone());
        }
    }
    let groups: Vec<_> = groups.into_iter().collect();
    let mut revisions = std::collections::HashMap::new();
    for batch in groups.chunks(4) {
        std::thread::scope(|scope| {
            // remote_revision only configures its child git process; it does not
            // mutate the parent's environment or working directory.
            let handles: Vec<_> = batch
                .iter()
                .map(|((url, requested_ref), ids)| {
                    scope.spawn(move || (ids, git::remote_revision(url, requested_ref.as_deref())))
                })
                .collect();
            for handle in handles {
                let (ids, revision) = handle.join().expect("revision lookup worker panicked");
                revisions.extend(ids.iter().map(|id| (id.clone(), revision.clone())));
            }
        });
    }
    revisions
}

/// Update an installed extension by pulling latest changes. `remote_revision`
/// supplies a sweep's lookup result (including failure); `None` resolves here.
pub fn update(
    extension_id: &str,
    force: bool,
    remote_revision: Option<Option<&str>>,
) -> Result<UpdateResult> {
    update_at_release(extension_id, force, remote_revision, None)
}

pub(super) fn update_at_release(
    extension_id: &str,
    force: bool,
    remote_revision: Option<Option<&str>>,
    release: Option<&str>,
) -> Result<UpdateResult> {
    let extension_dir = paths::extension(extension_id)?;
    if !extension_dir.exists() {
        return Err(Error::extension_not_found(extension_id.to_string(), vec![]));
    }

    let snapshot = managed_snapshot_path(&extension_dir);
    // Linked development installs update their checkout in place. Managed
    // snapshots instead use the same dirtiness gate as extracted installs.
    if snapshot.is_none() && is_extension_linked(extension_id) {
        if release.is_some()
            && source_metadata::resolve_source_url_read_only(extension_id)
                .is_ok_and(|url| super::is_product_extension_source(&url))
        {
            return Err(Error::new(
                homeboy_core::error::ErrorCode::ValidationInvalidArgument,
                format!("{OPERATOR_PIN_PREFIX} at linked development checkout"),
                serde_json::json!({}),
            ));
        }
        return update_linked_extension(extension_id, &extension_dir, force);
    }

    let initially_clean = is_extension_update_workdir_clean(&extension_dir, &extension_dir).is_ok();
    if !force {
        if !initially_clean {
            let dirty_paths =
                extension_update_dirty_paths(&extension_dir, &extension_dir).unwrap_or_default();
            return Err(Error::validation_invalid_argument(
                "extension_id",
                format!(
                    "Extension has uncommitted changes ({}); update may overwrite them. Use --force to proceed, which applies the update over the listed changes.",
                    dirty_path_detail(&dirty_paths),
                ),
                Some(extension_id.to_string()),
                None,
            ));
        }
    }

    if let Some(target) = release {
        if let Ok(url) = source_metadata::resolve_source_url_read_only(extension_id) {
            if super::is_product_extension_source(&url) {
                let requested = read_source_requested_ref(&extension_dir);
                if !super::release_revision::follows_product_release(&url, requested.as_deref())? {
                    return Err(Error::new(
                        homeboy_core::error::ErrorCode::ValidationInvalidArgument,
                        format!(
                            "{OPERATOR_PIN_PREFIX} at {}",
                            requested.as_deref().unwrap_or_default()
                        ),
                        serde_json::json!({}),
                    ));
                }
                let old = super::read_source_revision_at(&extension_dir);
                if old.as_deref() != Some(target) {
                    update_extracted_extension(
                        extension_id,
                        &extension_dir,
                        &url,
                        None,
                        Some(target),
                    )?;
                }
                return Ok(UpdateResult {
                    extension_id: extension_id.to_owned(),
                    url,
                    path: extension_dir,
                    linked: false,
                    source_path: None,
                    git_root: None,
                    source_update: ExtensionSourceUpdate {
                        old_source_revision: old,
                        new_source_revision: Some(target.to_owned()),
                        ..Default::default()
                    },
                    repaired_source_metadata: None,
                });
            }
        }
    }

    if let Some(snapshot) = snapshot {
        return update_managed_snapshot(extension_id, &extension_dir, &snapshot);
    }

    let source = source_metadata::resolve_source_url(extension_id)?;
    let source_url = source.url;
    let mut source_repair = source.repair;

    if extension_dir.join(".git").exists() {
        let old_branch = git::current_branch(&extension_dir);
        let old_revision = git::head_sha(&extension_dir);
        let metadata = read_in_place_metadata(&extension_dir);
        if let Err(error) = git::pull_repo(&extension_dir) {
            return Err(compensate_or_preserve_dirty(
                error,
                initially_clean,
                &extension_dir,
                old_branch.as_deref(),
                old_revision.as_deref(),
                &metadata,
            ));
        }
        let new_revision = git::head_sha(&extension_dir);
        write_source_metadata(&extension_dir, &source_url, new_revision.clone());
        let refreshed = run_setup_if_configured(extension_id);
        if let Err(error) = refreshed {
            return Err(compensate_or_preserve_dirty(
                error,
                initially_clean,
                &extension_dir,
                old_branch.as_deref(),
                old_revision.as_deref(),
                &metadata,
            ));
        }

        return Ok(UpdateResult {
            extension_id: extension_id.to_string(),
            url: source_url,
            path: extension_dir.clone(),
            linked: false,
            source_path: None,
            git_root: None,
            source_update: ExtensionSourceUpdate {
                old_source_revision: old_revision,
                new_source_revision: new_revision,
                old_branch,
                new_branch: git::current_branch(&extension_dir),
                ..Default::default()
            },
            repaired_source_metadata: source_repair.take(),
        });
    }

    let old_revision = super::read_source_metadata_value(&extension_dir, "revision");
    let requested_ref = read_source_requested_ref(&extension_dir);
    let release = resolve_extension_release(extension_id, &source_url, requested_ref.as_deref())?;
    let resolved;
    let remote_revision = if force {
        None
    } else if let Some(release) = &release {
        Some(release.commit.as_str())
    } else if let Some(revision) = remote_revision {
        revision
    } else {
        resolved = git::remote_revision(&source_url, requested_ref.as_deref());
        resolved.as_deref()
    };
    let unchanged = old_revision
        .as_deref()
        .zip(remote_revision)
        .is_some_and(|(old, remote)| !old.is_empty() && remote.starts_with(old));
    if !unchanged {
        update_extracted_extension(
            extension_id,
            &extension_dir,
            &source_url,
            requested_ref.as_deref(),
            release.as_ref().map(|release| release.commit.as_str()),
        )?;
    }
    let new_revision = super::read_source_metadata_value(&extension_dir, "revision");

    Ok(UpdateResult {
        extension_id: extension_id.to_string(),
        url: source_url,
        path: extension_dir,
        linked: false,
        source_path: None,
        git_root: None,
        source_update: ExtensionSourceUpdate {
            old_source_revision: old_revision,
            new_source_revision: new_revision,
            update_note: unchanged.then(|| "Extension source is up to date.".to_string()),
            ..Default::default()
        },
        repaired_source_metadata: source_repair,
    })
}

/// A stable `<id>-vX.Y.Z` pin selects that extension's release line on
/// update. All other refs remain exact, including explicitly qualified branches.
fn release_line_version(id: &str, requested_ref: Option<&str>) -> Option<semver::Version> {
    let requested_ref = requested_ref?;
    let tag = requested_ref
        .strip_prefix("refs/tags/")
        .unwrap_or(requested_ref);
    let version = semver::Version::parse(tag.strip_prefix(&format!("{id}-v"))?).ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

fn resolve_extension_release(
    id: &str,
    url: &str,
    requested_ref: Option<&str>,
) -> Result<Option<git::RemoteReleaseCoordinate>> {
    let Some(pinned) = release_line_version(id, requested_ref) else {
        return Ok(None);
    };
    if let Some(branch) = requested_ref.filter(|name| !name.starts_with("refs/tags/")) {
        // Clone prefers a branch over a tag with the same short name.
        if git::remote_revision(url, Some(&format!("refs/heads/{branch}"))).is_some() {
            return Ok(None);
        }
    }
    let latest =
        git::latest_remote_extension_release(url, id, super::EXTENSION_SOURCE_PREPARE_TIMEOUT)?;
    Ok(latest.filter(|release| {
        semver::Version::parse(&release.version).is_ok_and(|version| version >= pinned)
    }))
}

fn update_managed_snapshot(
    id: &str,
    extension_dir: &Path,
    snapshot: &Path,
) -> Result<UpdateResult> {
    let manifest = load_extension(id)?;
    let recorded_url = super::read_source_url(extension_dir);
    let requested_ref = read_source_requested_ref(extension_dir);
    let is_origin =
        |url: &str| super::is_git_url(url) && managed_snapshot_source(Path::new(url)).is_none();
    let origin = recorded_url
        .as_deref()
        .into_iter()
        .chain(manifest.source_url.as_deref())
        .map(str::trim)
        .find(|url| is_origin(url))
        .map(str::to_owned)
        .or_else(|| {
            let root = PathBuf::from(git::get_git_root(&snapshot.to_string_lossy()).ok()?);
            // Do not mistake an ancestor of the Homeboy config for the source.
            managed_snapshot_source(&root)?;
            git::remote_origin_url(&root).filter(|url| is_origin(url))
        });
    let Some(url) = origin else {
        let ref_arg = requested_ref.as_deref().map_or(String::new(), |reference| {
            format!(
                " --ref {}",
                homeboy_engine_primitives::shell::shell_arg(reference)
            )
        });
        return Err(Error::validation_invalid_argument(
            "extension_id",
            format!("Extension '{id}' cannot update: {} is a managed local snapshot with no recoverable Git origin.", snapshot.display()),
            Some(id.to_owned()),
            None,
        )
        .with_hint(format!("Reinstall from the original Git URL: homeboy extension install <git-url> --id {id} --replace{ref_arg}")));
    };

    // Older snapshots sometimes lost the requested ref. Use the installed
    // version to recover its release line when that line exists on the origin.
    let inferred_ref = format!("{id}-v{}", manifest.version);
    let release =
        resolve_extension_release(id, &url, requested_ref.as_deref().or(Some(&inferred_ref)))?;
    let requested_ref = requested_ref
        .as_deref()
        .or(release.as_ref().map(|_| inferred_ref.as_str()));
    let old_revision = super::read_source_revision(id);
    update_extracted_extension(
        id,
        extension_dir,
        &url,
        requested_ref,
        release.as_ref().map(|release| release.commit.as_str()),
    )?;
    Ok(UpdateResult {
        extension_id: id.to_owned(),
        path: extension_dir.to_owned(),
        url: url.clone(),
        linked: false,
        source_path: None,
        git_root: None,
        source_update: ExtensionSourceUpdate {
            old_source_revision: old_revision,
            new_source_revision: super::read_source_revision(id),
            ..Default::default()
        },
        repaired_source_metadata: Some(
            homeboy_extension_contract::source_metadata_repair::SourceMetadataRepair {
                repair_command: format!(
                    "homeboy extension install {} --id {id} --replace",
                    homeboy_engine_primitives::shell::shell_arg(&url)
                ),
                source_url: url,
                reason: "replaced managed local snapshot with a Git-backed install".to_owned(),
            },
        ),
    })
}

/// Refresh every linked extension sharing one Git root as one transaction.
pub fn update_linked_group(extension_ids: &[String], force: bool) -> Result<Vec<UpdateResult>> {
    // One resolution for the whole group. This function's contract is that the
    // group refreshes as ONE transaction; resolving per member meant a repoint
    // mid-loop could span two installations and still report success (#7505).
    let config_root = paths::homeboy()?;
    let mut entries = Vec::new();
    for id in extension_ids {
        let extension_dir = paths::extension_in_root(&config_root, id);
        let source_dir = linked_source_dir(&extension_dir)?;
        let git_root = linked_extension_git_root(id, &source_dir)?;
        if !force {
            if let Some(error) = linked_extension_source_divergence(id) {
                return Err(error);
            }
        }
        entries.push((id.as_str(), extension_dir, source_dir, git_root));
    }
    let Some((_, _, _, git_root)) = entries.first() else {
        return Ok(Vec::new());
    };
    let git_root = git_root.clone();
    if entries.iter().any(|(_, _, _, root)| root != &git_root) {
        return Err(Error::internal_unexpected(
            "linked extension group spans multiple Git roots",
        ));
    }
    let initially_clean = entries
        .iter()
        .all(|(_, _, source, _)| is_extension_update_workdir_clean(&git_root, source).is_ok());
    if !force {
        for (id, _, source, _) in &entries {
            if let Err(paths) = is_extension_update_workdir_clean(&git_root, source) {
                return Err(dirty_linked_error(id, &paths));
            }
        }
    }
    let old_branch = git::current_branch(&git_root);
    let old_revision = git::short_head_revision(&git_root);
    if let Err(error) = git::update_to_remote_default_branch(&git_root) {
        return Err(compensate_or_preserve_dirty_linked(
            error,
            initially_clean,
            &git_root,
            old_branch.as_deref(),
            old_revision.as_deref(),
        ));
    }
    let new_revision = git::short_head_revision(&git_root);
    let unchanged = !force && new_revision.is_some() && new_revision == old_revision;
    for (id, extension_dir, source_dir, _) in entries.iter().filter(|_| !unchanged) {
        if let Err(error) = refresh_linked_extension_install(id, source_dir, extension_dir) {
            if initially_clean {
                restore_linked_checkout(&git_root, old_branch.as_deref(), old_revision.as_deref());
                for (_, extension_dir, source_dir, _) in &entries {
                    let _ = install_linked_shared_assets(source_dir, extension_dir);
                }
            }
            return Err(preserve_dirty_error(error, initially_clean, &git_root));
        }
    }
    Ok(entries
        .into_iter()
        .map(|(id, _, source_dir, _)| UpdateResult {
            extension_id: id.to_string(),
            url: format!("linked:{}", source_dir.display()),
            path: source_dir.clone(),
            linked: true,
            source_path: Some(source_dir),
            git_root: Some(git_root.clone()),
            source_update: ExtensionSourceUpdate {
                old_source_revision: old_revision.clone(),
                new_source_revision: new_revision.clone(),
                old_branch: old_branch.clone(),
                new_branch: git::current_branch(&git_root),
                update_note: Some("Linked source group updated transactionally.".to_string()),
            },
            repaired_source_metadata: None,
        })
        .collect())
}

fn linked_source_dir(extension_dir: &Path) -> Result<PathBuf> {
    let source_dir = std::fs::read_link(extension_dir).map_err(|e| {
        Error::internal_io(e.to_string(), Some("read linked extension".to_string()))
    })?;
    let source_dir = if source_dir.is_absolute() {
        source_dir
    } else {
        extension_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(source_dir)
    };
    Ok(source_dir.canonicalize().unwrap_or(source_dir))
}

fn dirty_linked_error(extension_id: &str, paths: &[String]) -> Error {
    Error::validation_invalid_argument("extension_id", format!("Linked extension source repo has uncommitted changes for {}: {}. Use --force to proceed, which applies the update over the listed changes.", extension_id, dirty_path_detail(paths)), Some(extension_id.to_string()), None)
}

fn update_extracted_extension(
    extension_id: &str,
    extension_dir: &Path,
    source_url: &str,
    requested_ref: Option<&str>,
    release_revision: Option<&str>,
) -> Result<()> {
    let extensions_dir = paths::extensions()?;
    let clone_dir = extensions_dir.join(format!(".update-clone-tmp-{}", extension_id));
    let staged_dir = extensions_dir.join(format!(".update-stage-tmp-{}", extension_id));
    let backup_dir = extensions_dir.join(format!(".update-backup-tmp-{}", extension_id));

    for stale in [&clone_dir, &staged_dir, &backup_dir] {
        let removed = if stale.is_symlink() {
            std::fs::remove_file(stale)
        } else if stale.exists() {
            std::fs::remove_dir_all(stale)
        } else {
            continue;
        };
        removed.map_err(|e| {
            Error::internal_io(
                e.to_string(),
                Some("clean stale extension update dir".to_string()),
            )
        })?;
    }

    if let Err(err) = super::sparse_clone::clone_extension(
        source_url,
        &clone_dir,
        release_revision.or(requested_ref),
        extension_id,
    ) {
        if clone_dir.exists() {
            let _ = std::fs::remove_dir_all(&clone_dir);
        }
        return Err(err);
    }
    let source_revision = git::head_sha(&clone_dir);
    if let Err(error) = super::release_revision::guard_replacement(
        extension_dir,
        source_url,
        source_revision.as_deref(),
    ) {
        let _ = std::fs::remove_dir_all(&clone_dir);
        return Err(error);
    }

    let result = resolve_cloned_extension(&clone_dir, extension_id, &staged_dir, source_url);
    if clone_dir.exists() {
        let _ = std::fs::remove_dir_all(&clone_dir);
    }
    result?;

    write_source_metadata(&staged_dir, source_url, source_revision.clone());
    write_requested_source_ref(&staged_dir, requested_ref);

    rename_dir(extension_dir, &backup_dir)?;
    if let Err(err) = rename_dir(&staged_dir, extension_dir) {
        let _ = rename_dir(&backup_dir, extension_dir);
        return Err(err);
    }

    let refreshed = run_setup_if_configured(extension_id);
    if let Err(err) = refreshed {
        let _ = std::fs::remove_dir_all(extension_dir);
        let _ = rename_dir(&backup_dir, extension_dir);
        return Err(err);
    }

    if backup_dir.is_symlink() {
        let _ = std::fs::remove_file(&backup_dir);
    } else if backup_dir.exists() {
        let _ = std::fs::remove_dir_all(&backup_dir);
    }
    super::source::clear_linked_source_metadata(extension_dir);

    Ok(())
}

pub(crate) fn write_source_metadata(
    extension_dir: &Path,
    source_url: &str,
    source_revision: Option<String>,
) {
    let metadata_dir = super::source_metadata_dir(extension_dir);
    let revision_path = metadata_dir.join(source_metadata_file(extension_dir, "revision"));
    if let Some(rev) = source_revision {
        let _ = std::fs::write(revision_path, rev);
    } else {
        let _ = std::fs::remove_file(revision_path);
    }
    let _ = std::fs::write(
        metadata_dir.join(source_metadata_file(extension_dir, "url")),
        source_url,
    );
}

/// Persist the user-requested source ref separately from the resolved revision.
/// Extracted monorepo installs discard `.git`, so this is the only durable
/// input that lets a later update preserve a branch, tag, or commit pin.
pub(crate) fn write_requested_source_ref(extension_dir: &Path, requested_ref: Option<&str>) {
    let path = super::source_metadata_dir(extension_dir)
        .join(source_metadata_file(extension_dir, "requested-ref"));
    match requested_ref.filter(|value| !value.trim().is_empty()) {
        Some(value) => {
            let _ = std::fs::write(path, value);
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn read_source_requested_ref(extension_dir: &Path) -> Option<String> {
    super::read_source_metadata_value(extension_dir, "requested-ref")
}

/// The extension update gate. `Ok(())` when the worktree holds nothing an
/// update would overwrite; `Err(dirty_paths)` names the repo-relative paths
/// that block it. An unreadable git status also refuses (with no names) so an
/// update never proceeds over unknown state. Only generated metadata Homeboy
/// itself writes (see `is_generated_extension_metadata_path`) is tolerated.
pub(crate) fn is_extension_update_workdir_clean(
    git_root: &Path,
    extension_dir: &Path,
) -> std::result::Result<(), Vec<String>> {
    match extension_update_dirty_paths(git_root, extension_dir) {
        Some(paths) if paths.is_empty() => Ok(()),
        Some(paths) => Err(paths),
        None => Err(Vec::new()),
    }
}

/// Repo-relative paths with changes an extension update would overwrite,
/// ignoring the generated metadata paths Homeboy itself writes
/// (see `is_generated_extension_metadata_path`). `Some` when the worktree state is
/// known (empty means clean enough to refresh); `None` when it cannot be
/// determined. Public so the upgrade path can reuse the exact gate tolerance
/// when deciding whether a symlinked clone can be refreshed with a plain
/// `pull --ff-only` (#12181).
pub fn extension_update_dirty_paths(git_root: &Path, extension_dir: &Path) -> Option<Vec<String>> {
    if !git::is_git_repo(&git_root.to_string_lossy()) {
        return Some(Vec::new());
    }

    let Ok(output) =
        crate::git::run_git_output(git_root.as_ref(), &["status", "--porcelain=v1"], "git")
    else {
        return None;
    };
    if !output.status.success() {
        return None;
    }

    let extension_rel = extension_dir
        .strip_prefix(git_root)
        .ok()
        .map(|path| path.to_string_lossy().replace('\\', "/"));
    let status = String::from_utf8_lossy(&output.stdout);

    let dirty = status
        .lines()
        .filter_map(dirty_path_from_status_line)
        .filter(|path| !is_generated_extension_metadata_path(path, extension_rel.as_deref()))
        .collect();
    Some(dirty)
}

/// Human detail for the dirty paths blocking an update. Falls back to an
/// explicit "cannot be verified" when the gate refused without names (e.g. git
/// status unavailable), so the message never names an empty list.
fn dirty_path_detail(dirty_paths: &[String]) -> String {
    if dirty_paths.is_empty() {
        "state could not be verified".to_string()
    } else {
        dirty_paths.join(", ")
    }
}

pub(crate) fn run_setup_if_configured(extension_id: &str) -> Result<()> {
    let extension = load_extension(extension_id)?;
    if extension
        .runtime()
        .is_some_and(|r| r.setup_command.is_some())
    {
        super::super::invoke::run_setup(extension_id)?;
    }
    Ok(())
}

fn update_linked_extension(
    extension_id: &str,
    extension_dir: &Path,
    force: bool,
) -> Result<UpdateResult> {
    let source_dir = std::fs::read_link(extension_dir).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!("read symlink for {}", extension_id)),
        )
    })?;
    let source_dir = if source_dir.is_absolute() {
        source_dir
    } else {
        extension_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(source_dir)
    };
    let source_dir = source_dir.canonicalize().unwrap_or(source_dir);
    let git_root = linked_extension_git_root(extension_id, &source_dir)?;
    if !force {
        if let Some(error) = linked_extension_source_divergence(extension_id) {
            return Err(error);
        }
    }
    let old_branch = git::current_branch(&git_root);
    let old_source_revision = git::short_head_revision(&git_root);

    // Capture this before any branch switch or pull. Forced dirty updates may
    // proceed, but their user state is never eligible for destructive rollback.
    let initially_clean = is_extension_update_workdir_clean(&git_root, &source_dir).is_ok();
    if !force {
        if !initially_clean {
            let dirty_paths =
                extension_update_dirty_paths(&git_root, &source_dir).unwrap_or_default();
            return Err(Error::validation_invalid_argument(
                "extension_id",
                format!(
                    "Linked extension source repo has uncommitted changes for {}: {}. Use --force to proceed, which applies the update over the listed changes.",
                    extension_id,
                    dirty_path_detail(&dirty_paths),
                ),
                Some(extension_id.to_string()),
                None,
            ));
        }
    }

    // Observe the remote on every convergence. A process-lifetime cache would
    // hide a newer revision from a subsequent explicit convergence command.
    if let Err(error) = git::update_to_remote_default_branch(&git_root) {
        return Err(compensate_or_preserve_dirty_linked(
            error,
            initially_clean,
            &git_root,
            old_branch.as_deref(),
            old_source_revision.as_deref(),
        ));
    }
    let new_source_revision = git::short_head_revision(&git_root);
    // An unchanged source was installed and set up by the refresh that
    // produced this revision, exactly as for extracted installs (#16624).
    let unchanged =
        !force && new_source_revision.is_some() && new_source_revision == old_source_revision;
    let refreshed = if unchanged {
        Ok(())
    } else {
        refresh_linked_extension_install(extension_id, &source_dir, extension_dir)
    };
    if let Err(error) = refreshed {
        // The clean-worktree gate above proves this transaction owns every
        // changed path. Restore the prior checkout before returning so a failed
        // setup or incompatible refreshed manifest never strands a user on a
        // partially refreshed linked source.
        if initially_clean {
            restore_linked_checkout(
                &git_root,
                old_branch.as_deref(),
                old_source_revision.as_deref(),
            );
            let _ = install_linked_shared_assets(&source_dir, extension_dir);
        }
        return Err(preserve_dirty_error(error, initially_clean, &git_root));
    }
    let url = format!("linked:{}", source_dir.display());
    let new_branch = git::current_branch(&git_root);
    Ok(UpdateResult {
        extension_id: extension_id.to_string(),
        url,
        path: source_dir.clone(),
        linked: true,
        source_path: Some(source_dir.clone()),
        git_root: Some(git_root),
        source_update: ExtensionSourceUpdate {
            old_source_revision,
            new_source_revision,
            old_branch,
            new_branch,
            update_note: Some(
                "Linked extension source updated in place; clean linked repos switch to the remote default branch before pulling.".to_string(),
            ),
        },
        repaired_source_metadata: None,
    })
}

fn refresh_linked_extension_install(
    extension_id: &str,
    source_dir: &Path,
    extension_dir: &Path,
) -> Result<()> {
    install_linked_shared_assets(source_dir, extension_dir)?;
    run_setup_if_configured(extension_id)
}

/// Best-effort compensation after a linked refresh failed after its clean gate.
/// The gate prevents this from resetting a pre-existing dirty user worktree.
fn restore_linked_checkout(git_root: &Path, branch: Option<&str>, revision: Option<&str>) {
    if let Some(branch) = branch {
        let _ = crate::git::run_git_output(git_root.as_ref(), &["checkout", branch], "git");
    }
    if let Some(revision) = revision {
        let _ =
            crate::git::run_git_output(git_root.as_ref(), &["reset", "--hard", revision], "git");
    }
}

fn read_in_place_metadata(extension_dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    [".source-url", ".source-revision", ".source-requested-ref"]
        .into_iter()
        .map(|name| {
            let path = extension_dir.join(name);
            let contents = std::fs::read(&path).ok();
            (path, contents)
        })
        .collect()
}

fn restore_in_place_extension(
    extension_dir: &Path,
    branch: Option<&str>,
    revision: Option<&str>,
    metadata: &[(PathBuf, Option<Vec<u8>>)],
) {
    restore_linked_checkout(extension_dir, branch, revision);
    for (path, contents) in metadata {
        match contents {
            Some(contents) => {
                let _ = std::fs::write(path, contents);
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn compensate_or_preserve_dirty(
    error: Error,
    initially_clean: bool,
    extension_dir: &Path,
    branch: Option<&str>,
    revision: Option<&str>,
    metadata: &[(PathBuf, Option<Vec<u8>>)],
) -> Error {
    if initially_clean {
        restore_in_place_extension(extension_dir, branch, revision, metadata);
    }
    preserve_dirty_error(error, initially_clean, extension_dir)
}

fn compensate_or_preserve_dirty_linked(
    error: Error,
    initially_clean: bool,
    git_root: &Path,
    branch: Option<&str>,
    revision: Option<&str>,
) -> Error {
    if initially_clean {
        restore_linked_checkout(git_root, branch, revision);
    }
    preserve_dirty_error(error, initially_clean, git_root)
}

fn preserve_dirty_error(error: Error, initially_clean: bool, worktree: &Path) -> Error {
    if initially_clean {
        return error;
    }
    error
        .with_hint(format!(
            "Forced update began with user changes in {}; Homeboy did not reset, checkout, or restore this worktree after the failure.",
            worktree.display()
        ))
        .with_hint(format!(
            "Inspect the uncompensated worktree and reconcile it manually: git -C {} status --short && git -C {} diff",
            worktree.display(), worktree.display()
        ))
}

#[cfg(test)]
mod transaction_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn remote_revision_resolves_head_branches_and_peeled_tags() {
        let repo = committed_repo();
        let url = repo.path().to_str().unwrap();
        let revision = git::remote_revision(url, None).expect("remote HEAD");
        let branch = git::current_branch(repo.path()).unwrap();
        assert_eq!(
            git::remote_revision(url, Some(&branch)),
            Some(revision.clone())
        );
        assert!(git_succeeds(
            repo.path(),
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "tag",
                "-a",
                "release",
                "-m",
                "annotated release",
            ]
        ));
        assert_eq!(
            git::remote_revision(url, Some("release")),
            Some(revision.clone())
        );
        assert_eq!(
            git::remote_revision(url, Some("refs/tags/release")),
            Some(revision.clone())
        );
        assert_eq!(
            git::remote_revision(url, Some(&revision)),
            Some(revision.clone())
        );
        assert_eq!(git::remote_revision(url, Some("missing-ref")), None);
        assert_eq!(
            git::remote_revision("/nonexistent/homeboy-remote", None),
            None
        );
    }

    #[test]
    fn extracted_update_refuses_old_branch_but_explicit_refresh_can_restore_it() {
        crate::test_support::with_isolated_home(|_| {
            let repo = tempdir().unwrap();
            let git_run = |args: &[&str]| homeboy_test_support::git::run(repo.path(), args);
            git_run(&["init"]);
            git_run(&["config", "user.name", "Test"]);
            git_run(&["config", "user.email", "test@example.com"]);
            let extension = repo.path().join("fixture");
            std::fs::create_dir(&extension).unwrap();
            let manifest = extension.join("fixture.json");
            std::fs::write(&manifest, r#"{"name":"Fixture","version":"1.0.0"}"#).unwrap();
            homeboy_test_support::git::commit_all(repo.path(), "old");
            let older = git::head_sha(repo.path()).unwrap();
            git_run(&["branch", "moving"]);
            std::fs::write(&manifest, r#"{"name":"Fixture","version":"2.0.0"}"#).unwrap();
            homeboy_test_support::git::commit_all(repo.path(), "new");
            let newer = git::head_sha(repo.path()).unwrap();
            let url = format!("file://{}", repo.path().display());
            git_run(&["branch", "-f", "moving", &newer]);
            super::super::install_with_revision(&url, Some("fixture"), Some("moving")).unwrap();
            git_run(&["branch", "-f", "moving", &older]);

            let err =
                update("fixture", true, None).expect_err("automatic update must not downgrade");
            assert!(
                err.attributed_message().contains("older revision"),
                "{err:?}"
            );
            let installed = paths::extension("fixture").unwrap();
            assert_eq!(
                super::super::read_source_revision_at(&installed),
                Some(newer)
            );
            assert_eq!(
                read_source_requested_ref(&installed).as_deref(),
                Some("moving")
            );
            super::super::refresh("fixture", None, Some(&older)).unwrap();
            assert_eq!(
                super::super::read_source_revision_at(&installed),
                Some(older)
            );
        });
    }

    #[test]
    fn rollback_restores_the_prior_clean_revision() {
        let repo = committed_repo();
        let before = git::short_head_revision(repo.path()).expect("before revision");
        std::fs::write(repo.path().join("extension.json"), "after").expect("after");
        assert!(git_succeeds(repo.path(), &["add", "."]));
        assert!(commit(repo.path(), "after"));

        restore_linked_checkout(repo.path(), None, Some(&before));

        assert_eq!(
            git::short_head_revision(repo.path()).as_deref(),
            Some(before.as_str())
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("extension.json"))
                .expect("restored extension content"),
            "before"
        );
    }

    #[test]
    fn pull_failure_rollback_restores_the_prior_branch() {
        let repo = committed_repo();
        let branch = git::current_branch(repo.path()).expect("initial branch");
        assert!(git_succeeds(
            repo.path(),
            &["checkout", "-b", "other", "--quiet"]
        ));
        std::fs::write(repo.path().join("extension.json"), "other").expect("other content");
        assert!(git_succeeds(repo.path(), &["add", "."]));
        assert!(commit(repo.path(), "other"));
        let prior = git::short_head_revision(repo.path()).expect("prior revision");

        assert!(git_succeeds(repo.path(), &["checkout", &branch, "--quiet"]));
        // This models `switch` succeeding before a subsequent pull fails.
        restore_linked_checkout(repo.path(), Some("other"), Some(&prior));

        assert_eq!(git::current_branch(repo.path()).as_deref(), Some("other"));
        assert_eq!(
            git::short_head_revision(repo.path()).as_deref(),
            Some(prior.as_str())
        );
    }

    #[test]
    fn failed_clone_removes_update_clone_scratch_dir() {
        crate::test_support::with_isolated_home(|_| {
            let repo = committed_repo();
            let extension_dir = paths::extension("fixture").expect("extension path");
            std::fs::create_dir_all(&extension_dir).expect("extension dir");
            std::fs::write(
                extension_dir.join("fixture.json"),
                serde_json::json!({
                    "name": "Fixture",
                    "version": "1.0.0",
                    "source_url": repo.path().to_string_lossy(),
                })
                .to_string(),
            )
            .expect("manifest");
            // The full clone succeeds, then checkout of the missing ref fails,
            // leaving a partial clone directory behind unless cleaned up.
            write_requested_source_ref(&extension_dir, Some("missing-ref"));

            assert!(update("fixture", true, None).is_err());

            let clone_dir = paths::extensions()
                .expect("extensions path")
                .join(".update-clone-tmp-fixture");
            assert!(!clone_dir.exists());
            assert!(extension_dir.join("fixture.json").exists());
        });
    }

    #[test]
    fn in_place_incompatible_rollback_restores_checkout_and_metadata() {
        let repo = committed_repo();
        let prior = git::short_head_revision(repo.path()).expect("prior revision");
        let metadata = read_in_place_metadata(repo.path());
        std::fs::write(repo.path().join(".source-revision"), "new").expect("new metadata");
        std::fs::write(repo.path().join("extension.json"), "incompatible").expect("new manifest");
        assert!(git_succeeds(repo.path(), &["add", "extension.json"]));
        assert!(commit(repo.path(), "incompatible"));

        restore_in_place_extension(repo.path(), None, Some(&prior), &metadata);

        assert_eq!(
            git::short_head_revision(repo.path()).as_deref(),
            Some(prior.as_str())
        );
        assert!(!repo.path().join(".source-revision").exists());
        assert_eq!(
            std::fs::read_to_string(repo.path().join("extension.json")).expect("content"),
            "before"
        );
    }

    /// A forced update that began dirty must never reset the worktree on
    /// failure, for in-place and linked checkouts alike; the error tells the
    /// user to reconcile it by hand instead.
    #[test]
    fn forced_dirty_failure_preserves_user_changes_without_rollback() {
        for linked in [false, true] {
            let repo = committed_repo();
            let prior = git::short_head_revision(repo.path()).expect("prior revision");
            let metadata = read_in_place_metadata(repo.path());
            std::fs::write(repo.path().join("user-notes.txt"), "keep me").expect("dirty user file");
            std::fs::write(repo.path().join("extension.json"), "failed refreshed state")
                .expect("failed refresh mutation");

            let failure = Error::internal_unexpected("update failed");
            let error = if linked {
                compensate_or_preserve_dirty_linked(failure, false, repo.path(), None, Some(&prior))
            } else {
                compensate_or_preserve_dirty(
                    failure,
                    false,
                    repo.path(),
                    None,
                    Some(&prior),
                    &metadata,
                )
            };

            assert!(
                repo.path().join("user-notes.txt").exists(),
                "linked={linked}"
            );
            assert_eq!(
                std::fs::read_to_string(repo.path().join("extension.json"))
                    .expect("mutated content"),
                "failed refreshed state",
                "linked={linked}"
            );
            assert_eq!(
                git::short_head_revision(repo.path()).as_deref(),
                Some(prior.as_str())
            );
            for expected in ["did not reset", "git -C"] {
                assert!(
                    error
                        .hints
                        .iter()
                        .any(|hint| hint.message.contains(expected)),
                    "linked={linked}: missing {expected}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_group_resolves_relative_extension_target() {
        let home = tempfile::tempdir().expect("home");
        let extensions = home.path().join("extensions");
        let source = extensions.join("sources/fixture");
        std::fs::create_dir_all(&source).expect("source");
        assert!(git_succeeds(&source, &["init", "--quiet"]));
        std::fs::write(
            source.join("fixture.json"),
            r#"{"name":"Fixture","version":"1.0.0"}"#,
        )
        .expect("manifest");
        assert!(git_succeeds(&source, &["add", "."]));
        assert!(commit(&source, "initial"));
        std::fs::create_dir_all(&extensions).expect("extensions");
        std::os::unix::fs::symlink("sources/fixture", extensions.join("fixture"))
            .expect("relative link");

        assert_eq!(
            linked_source_dir(&extensions.join("fixture")).expect("relative target"),
            source.canonicalize().expect("canonical source")
        );
    }

    fn committed_repo() -> tempfile::TempDir {
        let repo = tempdir().expect("repo");
        assert!(git_succeeds(repo.path(), &["init", "--quiet"]));
        std::fs::write(repo.path().join("extension.json"), "before").expect("before");
        assert!(git_succeeds(repo.path(), &["add", "."]));
        assert!(commit(repo.path(), "before"));
        repo
    }

    fn commit(path: &Path, message: &str) -> bool {
        git_succeeds(
            path,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=test",
                "commit",
                "-m",
                message,
                "--quiet",
            ],
        )
    }

    fn git_succeeds(path: &Path, args: &[&str]) -> bool {
        homeboy_test_support::git::GitFixture::new(path.as_ref())
            .try_execute(args)
            .map(|output| output.status)
            .is_ok_and(|status| status.success())
    }
}

fn linked_extension_git_root(extension_id: &str, source_dir: &Path) -> Result<PathBuf> {
    let mut candidate = Some(source_dir);
    while let Some(path) = candidate {
        if let Ok(git_root_str) = git::get_git_root(&path.to_string_lossy()) {
            return Ok(PathBuf::from(&git_root_str)
                .canonicalize()
                .unwrap_or_else(|_| PathBuf::from(git_root_str)));
        }
        candidate = path.parent();
    }

    Err(Error::validation_invalid_argument(
        "extension_id",
        format!(
            "Linked extension '{}' points at {}, but that path is not inside a git checkout Homeboy can update.",
            extension_id,
            source_dir.display()
        ),
        Some(extension_id.to_string()),
        None,
    )
    .with_hint(format!(
        "Repair by reinstalling from the original source: homeboy extension install <source-path-or-url> --id {} --reinstall",
        extension_id
    )))
}

fn source_metadata_file(extension_dir: &std::path::Path, kind: &str) -> String {
    if extension_dir.is_symlink() {
        if let Some(name) = extension_dir.file_name().and_then(|name| name.to_str()) {
            return format!(".{name}.source-{kind}");
        }
    }

    format!(".source-{kind}")
}
