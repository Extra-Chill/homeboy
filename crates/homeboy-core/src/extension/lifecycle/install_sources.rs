//! Extension install-from-source resolution.
//!
//! Cohesive group extracted from the lifecycle root: cloning a extension from a
//! git URL, resolving single-extension vs monorepo clones, installing shared
//! assets, and linking a local source directory. Kept in a sibling module so
//! the lifecycle root stays under the structural line/item thresholds (#5241).

use std::path::{Path, PathBuf};

use homeboy_core::config;
use homeboy_core::error::{Error, Result};
use homeboy_core::extension::catalog::load_extension_at;
use homeboy_core::extension::root_manifest::{ExtensionRootManifest, SharedAssetDeclaration};
use homeboy_core::extension::shared_asset_integrity;
use homeboy_core::git;
use homeboy_core::paths;
use homeboy_engine_primitives::local_files;

use super::super::invoke::run_setup_with_retry;
use super::{
    derive_id_from_url, manifest_path_for_extension, slugify_id, write_source_metadata,
    InstallResult,
};

pub(super) const ROOT_MANIFEST: &str = "homeboy-extension-root.json";
pub(super) const INSTALLED_ROOT_MANIFEST: &str = ".homeboy-extension-root.json";

fn shared_assets_for_manifest(manifest_path: &Path) -> Vec<String> {
    std::fs::read_to_string(manifest_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<ExtensionRootManifest>(&raw).ok())
        .map(|manifest| {
            manifest
                .shared_assets
                .into_iter()
                .map(SharedAssetDeclaration::path)
                .map(|path| path.trim().to_string())
                .filter(|path| !path.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

pub fn shared_assets_for_root(source_root: &Path) -> Vec<String> {
    shared_assets_for_manifest(&source_root.join(ROOT_MANIFEST))
}

pub fn shared_assets_for_extension_source(source: &Path) -> Result<Vec<(String, PathBuf)>> {
    if let Some(source_root) = source.parent() {
        let declared = shared_assets_for_root(source_root);
        if !declared.is_empty() {
            return declared
                .into_iter()
                .map(|path| {
                    let source = source_root.join(&path);
                    Ok((path, source))
                })
                .collect();
        }
    }

    let declared = shared_assets_for_root(source);
    if !declared.is_empty() {
        return declared
            .into_iter()
            .map(|path| {
                let asset_source = source.join(&path);
                Ok((path, asset_source))
            })
            .collect();
    }

    shared_assets_for_manifest(&source.join(INSTALLED_ROOT_MANIFEST))
        .into_iter()
        .map(|path| {
            let asset_source = declared_shared_asset_path(source, &path)?;
            Ok((path, asset_source))
        })
        .collect()
}

/// Install a extension by cloning from a git repository URL.
///
/// Handles both single-extension repos (manifest at repo root) and monorepos
/// (manifest in a subdirectory matching the extension ID). For monorepos,
/// extracts just the target subdirectory.
pub(super) fn install_from_url(
    url: &str,
    id_override: Option<&str>,
    revision: Option<&str>,
    run_setup: bool,
) -> Result<InstallResult> {
    let extension_id = match id_override {
        Some(id) => slugify_id(id)?,
        None => derive_id_from_url(url)?,
    };

    // Check cross-entity name collision before checking extension-specific existence
    config::check_id_collision(&extension_id, "extension")?;

    let extension_dir = paths::extension(&extension_id)?;
    if extension_dir.exists() {
        return Err(Error::validation_invalid_argument(
            "extension_id",
            format!("Extension {} already exists", extension_id),
            Some(extension_id),
            None,
        ));
    }

    local_files::ensure_app_dirs()?;

    // Clone to a temp directory first so we can detect monorepos before
    // committing to the final extension location.
    let extensions_dir = paths::extensions()?;
    let temp_dir = extensions_dir.join(format!(".clone-tmp-{}", extension_id));
    if temp_dir.exists() {
        std::fs::remove_dir_all(&temp_dir).map_err(|e| {
            Error::internal_io(e.to_string(), Some("clean stale temp dir".to_string()))
        })?;
    }

    let result = clone_into_store(&temp_dir, &extension_dir, &extension_id, url, url, revision);
    let _ = std::fs::remove_dir_all(&temp_dir);
    let source_revision = result?;

    // A successful install is ready for use. Do not report a successful install
    // if the declared setup command failed.
    if run_setup {
        if let Err(err) = run_install_setup(&extension_id, url, revision, false, None) {
            let _ = std::fs::remove_dir_all(&extension_dir);
            return Err(err);
        }
    }

    let manifest_path = paths::extension_manifest(&extension_id)?;

    Ok(InstallResult {
        extension_id,
        url: url.to_string(),
        path: extension_dir,
        manifest_path,
        source_revision,
    })
}

/// Materialize a checkout input into a private extension store, without touching
/// the ambient installation or running setup there.
pub fn materialize_extension_input(
    extensions: &Path,
    id: &str,
    source: &str,
    revision: Option<&str>,
) -> Result<()> {
    let id = slugify_id(id)?;
    let destination = extensions.join(&id);
    let io_error = |error: std::io::Error| {
        Error::internal_io(error.to_string(), Some("materialize gate extension".into()))
    };
    std::fs::create_dir_all(extensions).map_err(io_error)?;
    if std::fs::symlink_metadata(&destination).is_ok() {
        return Err(Error::invalid_argument(
            "extension",
            "gate extension destination already exists",
        ));
    }
    let resolved = if super::is_git_url(source) || revision.is_some() {
        let scratch = tempfile::tempdir_in(extensions).map_err(io_error)?;
        let checkout = scratch.path().join("checkout");
        let checkout_source = checkout_source(source)?;
        clone_into_store(
            &checkout,
            &destination,
            &id,
            source,
            &checkout_source,
            revision,
        )?;
        return Ok(());
    } else {
        let local = local_source_directory(source)?;
        let local = resolve_local_extension(&local, &id)?;
        load_extension_at(&id, &local)?;
        if let Some(root) = extension_parent_root(local.parent().unwrap_or(&local), &id) {
            install_shared_assets_from_root(
                &root,
                &destination,
                SharedAssetMode::Copy,
                Some((&id, source)),
            )?;
            copy_dir_recursive(&local, &destination)?;
            persist_installed_root_manifest(&root, &destination)?;
        } else {
            copy_dir_recursive(&local, &destination)?;
        }
        git::head_sha(&local)
    };
    write_source_metadata(&destination, source, resolved);
    super::write_requested_source_ref(&destination, revision);
    Ok(())
}

fn checkout_source(source: &str) -> Result<String> {
    // A linked extension can record a subdirectory of a local monorepo.
    if super::is_git_url(source) {
        Ok(source.to_owned())
    } else {
        git::get_git_root(source)
    }
}

/// Check out only the requested extensions and their shared assets at a full pin.
pub fn checkout_pinned_extension_source(
    checkout: &Path,
    source: &str,
    commit: &str,
    ids: &[&str],
    check_cancelled: &dyn Fn() -> Result<()>,
) -> Result<()> {
    if !super::is_object_id(commit) {
        return Err(Error::invalid_argument(
            "revision",
            "expected a full commit ID",
        ));
    }
    let ids = ids
        .iter()
        .map(|id| slugify_id(id))
        .collect::<Result<Vec<_>>>()?;
    let ids = ids.iter().map(String::as_str).collect::<Vec<_>>();
    super::sparse_clone::checkout_pinned_extensions(
        &checkout_source(source)?,
        checkout,
        commit,
        &ids,
        check_cancelled,
    )
}

/// Extract one pin into its own store, including its sibling shared assets.
pub fn materialize_checked_out_extension(
    checkout: &Path,
    extensions: &Path,
    id: &str,
    source: &str,
    commit: &str,
) -> Result<()> {
    let id = slugify_id(id)?;
    let destination = extensions.join(&id);
    materialize_cloned_extension(checkout, &id, &destination, source, true)?;
    write_source_metadata(&destination, source, Some(commit.to_ascii_lowercase()));
    super::write_requested_source_ref(&destination, Some(commit));
    Ok(())
}

fn clone_into_store(
    checkout: &Path,
    destination: &Path,
    id: &str,
    source: &str,
    checkout_source: &str,
    revision: Option<&str>,
) -> Result<Option<String>> {
    super::sparse_clone::clone_extension(checkout_source, checkout, revision, id)?;
    // Extraction can discard Git history; preserve the resolved commit first.
    let resolved = git::head_sha(checkout);
    resolve_cloned_extension(checkout, id, destination, source)?;
    write_source_metadata(destination, source, resolved.clone());
    super::write_requested_source_ref(destination, revision);
    Ok(resolved)
}

/// After cloning a repo to a temp dir, figure out whether it's a single-extension
/// repo or a monorepo and move the right content to the final extension directory.
///
/// Returns the installed extension ID on success.
pub(crate) fn resolve_cloned_extension(
    temp_dir: &Path,
    extension_id: &str,
    extension_dir: &Path,
    url: &str,
) -> Result<String> {
    materialize_cloned_extension(temp_dir, extension_id, extension_dir, url, false)
}

pub(super) fn materialize_cloned_extension(
    temp_dir: &Path,
    extension_id: &str,
    extension_dir: &Path,
    url: &str,
    keep_checkout: bool,
) -> Result<String> {
    let manifest_at_root = temp_dir.join(format!("{}.json", extension_id));

    // Case 1: Single-extension repo — manifest at clone root.
    if manifest_at_root.exists() {
        load_extension_at(extension_id, temp_dir)?;
        if keep_checkout {
            copy_checkout_tree(temp_dir, extension_dir)?;
        } else {
            std::fs::rename(temp_dir, extension_dir).map_err(|e| {
                Error::internal_io(e.to_string(), Some("move cloned extension".to_string()))
            })?;
        }
        return Ok(extension_id.to_string());
    }

    if let Some(source_root) = extension_parent_root(temp_dir, extension_id) {
        let subdir = source_root.join(extension_id);
        load_extension_at(extension_id, &subdir)?;

        // Cloned installs copy: the clone temp dir is discarded after install,
        // so the shared trees must be materialized as standalone copies.
        install_shared_assets_from_root(
            &source_root,
            extension_dir,
            SharedAssetMode::Copy,
            Some((extension_id, url)),
        )?;

        // Move just the subdirectory to the final extension location.
        if keep_checkout {
            copy_checkout_tree(&subdir, extension_dir)?;
        } else {
            rename_dir(&subdir, extension_dir)?;
        }
        persist_installed_root_manifest(&source_root, extension_dir)?;
        return Ok(extension_id.to_string());
    }

    // Case 3: No matching extension found. Scan for available extensions to help the user.
    let available = scan_available_extensions(temp_dir);

    if available.is_empty() {
        return Err(Error::validation_invalid_argument(
            "source",
            format!(
                "No extension manifest '{}.json' found in cloned repository",
                extension_id
            ),
            None,
            None,
        ));
    }

    let list = available.join(", ");
    Err(Error::validation_invalid_argument(
        "id",
        format!(
            "Extension '{}' not found in repository. Available extensions: {}",
            extension_id, list
        ),
        Some(extension_id.to_string()),
        None,
    )
    .with_hint(format!(
        "Install a specific extension with: homeboy extension install <url> --id <extension>\nAvailable: {}",
        list
    )))
}

fn copy_checkout_tree(source: &Path, destination: &Path) -> Result<()> {
    homeboy_core::io::copy_tree(
        source,
        destination,
        "copy extension from shared checkout",
        homeboy_core::io::EntryPolicy::PreserveSymlinks,
    )
}

/// How a shared monorepo asset tree is materialized into `~/.config/homeboy/`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SharedAssetMode {
    /// Copy the tree into place. Used for cloned installs, where the clone temp
    /// directory is discarded after install and there is no live source to point
    /// back to.
    Copy,
    /// Symlink the install target to its live source tree. Used for linked/dev
    /// installs (local-path source): edits to declared shared monorepo assets
    /// in the source worktree are visible to the live install immediately, with
    /// no reinstall or release. See #6396 / #1954.
    Symlink,
}

/// Shared assets installed from a monorepo extension source root.
///
/// Each entry maps a source-relative directory to its install target. The
/// `scripts/lib` narrowing (#4907) is deliberate: after the extension helper
/// migration (homeboy-extensions#1466), installed extension layouts only source
/// the shared library subtree via `../../../scripts/lib/...` for direct
/// invocation. The rest of the monorepo `scripts/` tree is repo dev/CI tooling
/// that never participates in the installed layout, so lifecycle no longer
/// installs it under `~/.config/homeboy/extensions/scripts`.
///
/// `mode` selects copy vs symlink materialization. Cloned installs copy;
/// linked/dev installs symlink so local edits to the shared trees go live
/// without a reinstall.
fn install_shared_assets_from_root(
    source_root: &Path,
    extension_dir: &Path,
    mode: SharedAssetMode,
    owner: Option<(&str, &str)>,
) -> Result<()> {
    // Every extension from one monorepo installs the same shared trees, and
    // `update_all` refreshes independent extensions on parallel threads. The
    // staging path is keyed by process, and each install removes and swaps the
    // target, so concurrent installs in one process must run one at a time.
    static SHARED_ASSET_INSTALL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _serialized = SHARED_ASSET_INSTALL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let shared_assets = shared_assets_for_root(source_root);
    // Preflight all declarations before touching any existing shared tree.
    if let Some((extension_id, url)) = owner {
        for shared_dir in &shared_assets {
            if source_root.join(shared_dir).is_dir() {
                let target = installed_shared_asset_target(extension_dir, shared_dir)?;
                validate_shared_asset_owner(
                    extension_dir
                        .parent()
                        .expect("extension directory has a parent"),
                    &target,
                    shared_dir,
                    extension_id,
                    url,
                )?;
            }
        }
    }
    for shared_dir in shared_assets {
        let source = source_root.join(&shared_dir);
        if !source.is_dir() {
            continue;
        }

        let target = installed_shared_asset_target(extension_dir, &shared_dir)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                Error::internal_io(
                    e.to_string(),
                    Some(format!("prepare shared extension {shared_dir}")),
                )
            })?;
        }
        match mode {
            SharedAssetMode::Copy => {
                // Stage the complete tree (content, provenance, integrity
                // manifest) beside the target, then swap it in. Runners never
                // observe a half-copied tree, and the manifest lets resolution
                // detect later drift (#18426).
                let staging = staging_path_for(&target);
                if std::fs::symlink_metadata(&staging).is_ok() {
                    remove_existing_target(&staging, &shared_dir)?;
                }
                let staged = (|| {
                    // Keep the source link target as part of the installed asset's identity.
                    homeboy_core::io::copy_tree(
                        &source,
                        &staging,
                        "copy shared extension asset",
                        homeboy_core::io::EntryPolicy::PreserveSymlinks,
                    )?;
                    if let Some((_, url)) = owner {
                        // Reuse generated provenance metadata, excluded from source content.
                        std::fs::write(staging.join(shared_asset_integrity::SOURCE_URL_FILE), url)
                            .map_err(|error| {
                                Error::internal_io(
                                    error.to_string(),
                                    Some("record shared asset owner".into()),
                                )
                            })?;
                    }
                    shared_asset_integrity::write_manifest(&staging)
                })();
                if let Err(error) = staged {
                    let _ = remove_existing_target(&staging, &shared_dir);
                    return Err(error);
                }
                remove_existing_target(&target, &shared_dir)?;
                rename_dir(&staging, &target)?;
            }
            SharedAssetMode::Symlink => {
                remove_existing_target(&target, &shared_dir)?;
                symlink_shared_asset(&source, &target, &shared_dir)?
            }
        }
    }

    Ok(())
}

/// Whether two recorded source URLs name the same repository. Controllers
/// spell one GitHub repository differently (`…/repo`, `…/repo.git`, SSH), and
/// a spelling difference must not read as a competing owner.
pub(super) fn same_extension_source(left: &str, right: &str) -> bool {
    let (left, right) = (left.trim(), right.trim());
    if left == right {
        return true;
    }
    match (
        crate::git::release_download::parse_github_url(left),
        crate::git::release_download::parse_github_url(right),
    ) {
        (Some(left), Some(right)) => {
            left.host.eq_ignore_ascii_case(&right.host)
                && left.owner.eq_ignore_ascii_case(&right.owner)
                && left.repo.eq_ignore_ascii_case(&right.repo)
        }
        _ => {
            let bare = |value: &str| {
                value
                    .trim_end_matches('/')
                    .trim_end_matches(".git")
                    .to_string()
            };
            bare(left) == bare(right)
        }
    }
}

/// Refuse to displace a source still used by another installed consumer.
fn validate_shared_asset_owner(
    extensions_dir: &Path,
    target: &Path,
    shared_dir: &str,
    extension_id: &str,
    url: &str,
) -> Result<()> {
    let Ok(recorded) = std::fs::read_to_string(target.join(".source-url")) else {
        return Ok(());
    };
    if same_extension_source(&recorded, url) {
        return Ok(());
    }

    let mut conflicts = Vec::new();
    for entry in std::fs::read_dir(extensions_dir).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("check shared asset consumers".into()),
        )
    })? {
        let entry = entry.map_err(|error| {
            Error::internal_io(error.to_string(), Some("read shared asset consumer".into()))
        })?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if id == extension_id || id.starts_with('.') {
            continue;
        }
        if shared_assets_for_extension_source(&entry.path())?
            .iter()
            .any(|(asset, _)| asset == shared_dir)
            && super::source_metadata::resolve_source_url_at(&id, &entry.path())
                .is_ok_and(|source| same_extension_source(&source, &recorded))
        {
            conflicts.push(id);
        }
    }
    if conflicts.is_empty() {
        return Ok(());
    }
    conflicts.sort();
    Err(Error::validation_invalid_argument(
        "shared_assets",
        format!(
            "Shared asset '{shared_dir}' is owned by source '{recorded}' and still used by extension(s) {}; cannot replace it from source '{url}'",
            conflicts.join(", ")
        ),
        Some(shared_dir.to_string()),
        None,
    )
    .with_hint(format!(
        "Move conflicting extensions to the same source: {}",
        conflicts.iter().map(|id| format!("homeboy extension install {url} --id {id} --replace")).collect::<Vec<_>>().join("; ")
    )))
}

fn persist_installed_root_manifest(source_root: &Path, extension_dir: &Path) -> Result<()> {
    let source = source_root.join(ROOT_MANIFEST);
    if !source.is_file() {
        return Ok(());
    }

    std::fs::copy(source, extension_dir.join(INSTALLED_ROOT_MANIFEST)).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("persist installed extension root manifest".to_string()),
        )
    })?;
    Ok(())
}

/// Where an installed extension reads a shared asset. A gate's private store
/// links the host's shared directories, so a symlinked parent is valid here.
fn declared_shared_asset_path(extension_dir: &Path, shared_dir: &str) -> Result<PathBuf> {
    let extensions_dir = extension_dir.parent().ok_or_else(|| {
        Error::internal_io(
            "installed extension has no parent directory",
            Some("resolve installed shared extension asset".to_string()),
        )
    })?;
    if Path::new(shared_dir)
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(Error::invalid_argument(
            "shared_assets.path",
            "expected a relative path without traversal",
        ));
    }
    Ok(extensions_dir.join(shared_dir))
}

/// Where an install writes a shared asset. Writing through a symlinked parent
/// would change the store the link points to.
pub(super) fn installed_shared_asset_target(
    extension_dir: &Path,
    shared_dir: &str,
) -> Result<PathBuf> {
    let target = declared_shared_asset_path(extension_dir, shared_dir)?;
    let linked_parent = target
        .ancestors()
        .skip(1)
        .take(Path::new(shared_dir).components().count().saturating_sub(1))
        .any(Path::is_symlink);
    if linked_parent {
        return Err(Error::invalid_argument(
            "shared_assets.path",
            "shared asset parent cannot be a symlink",
        ));
    }
    Ok(target)
}

pub fn isolated_shared_asset_target(config_root: &Path, asset_path: &str) -> Result<PathBuf> {
    if asset_path.is_empty()
        || Path::new(asset_path)
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
        || asset_path.contains('\\')
    {
        return Err(Error::invalid_argument(
            "shared_assets.path",
            "shared asset paths must be non-empty relative paths without traversal",
        ));
    }
    Ok(shared_asset_target(
        &config_root.join("extensions"),
        asset_path,
    ))
}

/// Sibling staging directory used to materialize a copied shared tree before
/// it replaces `target`.
fn staging_path_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    target.with_file_name(format!(".{name}.staging-{}", std::process::id()))
}

fn shared_asset_target(extensions_root: &Path, asset_path: &str) -> PathBuf {
    extensions_root.join(asset_path)
}

/// Remove a shared-asset install target if present, handling both real
/// directories (previous copy installs) and symlinks (previous linked installs)
/// so re-installs are idempotent regardless of the prior materialization mode.
fn remove_existing_target(target: &Path, shared_dir: &str) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(target) else {
        return Ok(());
    };
    let remove = if meta.file_type().is_symlink() || meta.is_file() {
        std::fs::remove_file(target)
    } else {
        std::fs::remove_dir_all(target)
    };
    remove.map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!("replace shared extension {shared_dir}")),
        )
    })
}

/// Symlink a shared-asset install target to its live source tree.
///
/// The source is canonicalized to an absolute path so the link stays valid
/// regardless of the caller's working directory and resolves to the live source
/// worktree (making in-place edits visible to the install).
fn symlink_shared_asset(source: &Path, target: &Path, shared_dir: &str) -> Result<()> {
    let resolved = std::fs::canonicalize(source).map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!("resolve shared extension source {shared_dir}")),
        )
    })?;

    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&resolved, target);

    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_dir(&resolved, target);

    result.map_err(|e| {
        Error::internal_io(
            e.to_string(),
            Some(format!("symlink shared extension {shared_dir}")),
        )
    })
}

/// Materialize shared monorepo assets for a linked (local-path) install.
///
/// Linked installs symlink declared shared trees to their live source so edits
/// in the source worktree take effect immediately, enabling rapid local
/// iteration without a reinstall or release.
pub(crate) fn install_linked_shared_assets(source: &Path, extension_dir: &Path) -> Result<()> {
    if let Some(parent) = source.parent() {
        install_shared_assets_from_root(parent, extension_dir, SharedAssetMode::Symlink, None)?;
    }
    Ok(())
}

pub(super) fn extension_parent_root(source: &Path, id: &str) -> Option<PathBuf> {
    let matches = |root: &Path| manifest_path_for_extension(&root.join(id), id).is_file();
    if matches(source) {
        return Some(source.to_path_buf());
    }
    nested_extension_roots(source)
        .into_iter()
        .find(|root| matches(root))
}

pub(super) fn local_source_directory(source: &str) -> Result<PathBuf> {
    let path = homeboy_core::expand_tilde_path(source);
    path.canonicalize()
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "source",
                format!("Local source directory is unavailable: {}", path.display()),
                Some(source.to_owned()),
                None,
            )
        })
}

pub(super) fn local_extension_id(
    source: &str,
    directory: &Path,
    id_override: Option<&str>,
) -> Result<String> {
    match id_override {
        Some(id) => slugify_id(id),
        None => directory
            .file_name()
            .and_then(|name| name.to_str())
            .map(slugify_id)
            .unwrap_or_else(|| derive_id_from_url(source)),
    }
}

/// Resolve the manifest directory for local install, replacement, and refresh.
pub(super) fn resolve_local_extension(source: &Path, id: &str) -> Result<PathBuf> {
    if manifest_path_for_extension(source, id).is_file() {
        return Ok(source.to_path_buf());
    }
    if let Some(root) = extension_parent_root(source, id) {
        return Ok(root.join(id));
    }
    Err(Error::validation_invalid_argument(
        "source",
        format!(
            "No {id}.json found at {} or under an extension root",
            source.display()
        ),
        Some(source.to_string_lossy().into_owned()),
        None,
    ))
}

/// Scan a cloned repo for subdirectories that contain a matching manifest file.
/// Returns a sorted list of extension IDs found.
fn scan_available_extensions(repo_dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut roots = vec![repo_dir.to_path_buf()];
    roots.extend(nested_extension_roots(repo_dir));
    for root in roots {
        scan_extensions_in_root(&root, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

// Deterministic traversal, excluding hidden directories and directory symlinks:
// neither Git internals nor paths outside the checkout are extension roots.
fn nested_extension_roots(repo_dir: &Path) -> Vec<PathBuf> {
    fn visit(dir: &Path, roots: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || entry.file_name().to_string_lossy().starts_with('.')
            {
                continue;
            }
            let path = entry.path();
            if path.join(ROOT_MANIFEST).is_file() {
                roots.push(path.clone());
            }
            visit(&path, roots);
        }
    }
    let mut roots = Vec::new();
    visit(repo_dir, &mut roots);
    roots.sort();
    roots
}

fn scan_extensions_in_root(repo_dir: &Path, found: &mut Vec<String>) {
    if let Ok(entries) = std::fs::read_dir(repo_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) {
                    // Skip hidden dirs (.git, .github, etc.)
                    if dir_name.starts_with('.') {
                        continue;
                    }
                    let manifest = path.join(format!("{}.json", dir_name));
                    if manifest.exists() {
                        found.push(dir_name.to_string());
                    }
                }
            }
        }
    }
}

/// Move a directory, falling back to recursive copy + delete if rename fails
/// (e.g., across filesystem boundaries).
pub(crate) fn rename_dir(from: &Path, to: &Path) -> Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }

    // Fallback: recursive copy then remove source.
    copy_dir_recursive(from, to)?;
    std::fs::remove_dir_all(from)
        .map_err(|e| Error::internal_io(e.to_string(), Some("remove source after copy".into())))?;
    Ok(())
}

/// Recursively copy a directory tree.
///
/// Thin wrapper over [`homeboy_core::io::copy_tree`] with the
/// extension-lifecycle entry policy (copy any non-directory entry).
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    homeboy_core::io::copy_tree(
        src,
        dst,
        "extension.lifecycle.copy_dir_recursive",
        homeboy_core::io::EntryPolicy::CopyAnyNonDir,
    )
}

// Durable refresh staging may have discarded .git after resolving the source.
// Only a full commit ID can carry that provenance; requested branch names belong
// in .source-requested-ref, not .source-revision.
pub(super) fn resolved_local_source_revision(
    source: &Path,
    revision: Option<&str>,
) -> Option<String> {
    git::head_sha(source).or_else(|| {
        revision
            .filter(|value| super::is_object_id(value))
            .map(str::to_string)
    })
}

/// Install a extension by symlinking a local directory.
pub(super) fn install_from_path(
    source_path: &str,
    id_override: Option<&str>,
    revision: Option<&str>,
    setup_replay: Option<&[String]>,
    run_setup: bool,
) -> Result<InstallResult> {
    let source = local_source_directory(source_path)?;
    let extension_id = local_extension_id(source_path, &source, id_override)?;

    // Check cross-entity name collision before checking extension-specific existence
    config::check_id_collision(&extension_id, "extension")?;

    let source = resolve_local_extension(&source, &extension_id)?;
    load_extension_at(&extension_id, &source)?;

    let extension_dir = paths::extension(&extension_id)?;
    if extension_dir.exists() {
        return Err(Error::validation_invalid_argument(
            "extension_id",
            format!(
                "Extension '{}' already exists at {}",
                extension_id,
                extension_dir.display()
            ),
            Some(extension_id),
            None,
        ));
    }

    local_files::ensure_app_dirs()?;

    install_linked_shared_assets(&source, &extension_dir)?;

    // Create symlink
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source, &extension_dir)
        .map_err(|e| Error::internal_io(e.to_string(), Some("create symlink".to_string())))?;

    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&source, &extension_dir)
        .map_err(|e| Error::internal_io(e.to_string(), Some("create symlink".to_string())))?;

    // For linked (local) extensions, read revision from the source dir if it's a git repo
    let source_revision = resolved_local_source_revision(&source, revision);
    write_source_metadata(
        &extension_dir,
        &source.to_string_lossy(),
        source_revision.clone(),
    );
    super::write_requested_source_ref(&extension_dir, revision);
    if run_setup {
        if let Err(err) = run_install_setup(
            &extension_id,
            &source.to_string_lossy(),
            revision,
            false,
            setup_replay,
        ) {
            let _ = std::fs::remove_file(&extension_dir);
            return Err(err);
        }
    }
    let manifest_path = paths::extension_manifest(&extension_id)?;

    Ok(InstallResult {
        extension_id,
        url: source.to_string_lossy().to_string(),
        path: extension_dir,
        manifest_path,
        source_revision,
    })
}

/// Run the extension's declared setup. `setup_replay` names the command an
/// operator should re-run when setup fails; it defaults to reinstalling from
/// `source`, which is wrong when `source` is a staged copy owned by Homeboy.
pub(super) fn run_install_setup(
    extension_id: &str,
    source: &str,
    revision: Option<&str>,
    replace: bool,
    setup_replay: Option<&[String]>,
) -> Result<()> {
    if let Some(replay) = setup_replay {
        return run_setup_with_retry(extension_id, replay).map(|_| ());
    }
    let mut retry = [
        "homeboy",
        "extension",
        "install",
        "--id",
        extension_id,
        "--",
        source,
    ]
    .map(str::to_owned)
    .to_vec();
    if replace {
        retry.insert(3, "--replace".to_string());
    }
    if let Some(revision) = revision {
        retry.splice(3..3, ["--ref".to_string(), revision.to_string()]);
    }
    run_setup_with_retry(extension_id, &retry).map(|_| ())
}

#[cfg(test)]
mod parallel_shared_asset_tests {
    use super::{resolve_cloned_extension, ROOT_MANIFEST};

    // `update_all` refreshes extensions from one monorepo on parallel threads,
    // and each refresh reinstalls the monorepo's shared trees.
    #[test]
    fn parallel_monorepo_installs_share_their_assets_safely() {
        let url = "https://github.com/Extra-Chill/homeboy";
        let ids = ["alpha", "beta", "gamma", "delta"];
        for round in 0..5 {
            let work = tempfile::tempdir().unwrap();
            let extensions = work.path().join("extensions");
            std::fs::create_dir_all(&extensions).unwrap();
            let clones: Vec<_> = ids
                .iter()
                .map(|id| {
                    let clone = work.path().join(format!("clone-{id}"));
                    let write = |path: &str, data: &str| {
                        let path = clone.join(path);
                        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                        std::fs::write(path, data).unwrap();
                    };
                    write(ROOT_MANIFEST, r#"{"shared_assets":["scripts/lib"]}"#);
                    write(
                        &format!("{id}/{id}.json"),
                        &format!(r#"{{"id":"{id}","name":"{id}","version":"1.0.0"}}"#),
                    );
                    for file in 0..300 {
                        write(&format!("scripts/lib/dir{}/f{file}.sh", file % 10), "lib");
                    }
                    clone
                })
                .collect();
            std::thread::scope(|scope| {
                let installs: Vec<_> = ids
                    .iter()
                    .zip(&clones)
                    .map(|(id, clone)| {
                        let target = extensions.join(id);
                        scope.spawn(move || resolve_cloned_extension(clone, id, &target, url))
                    })
                    .collect();
                for install in installs {
                    install.join().unwrap().unwrap_or_else(|error| {
                        panic!("round {round}: parallel install failed: {error}")
                    });
                }
            });
            let lib = extensions.join("scripts/lib");
            let files = walk_files(&lib);
            assert_eq!(files, 300, "round {round}: shared tree is incomplete");
        }
    }

    fn walk_files(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| !path.file_name().unwrap().to_string_lossy().starts_with('.'))
            .map(|path| if path.is_dir() { walk_files(&path) } else { 1 })
            .sum()
    }
}

#[cfg(test)]
mod source_identity_tests {
    use super::same_extension_source;

    #[test]
    fn spellings_of_one_repository_share_ownership() {
        let homeboy = "https://github.com/Extra-Chill/homeboy";
        for (other, same) in [
            ("https://github.com/Extra-Chill/homeboy.git", true),
            ("https://github.com/extra-chill/homeboy/", true),
            ("git@github.com:Extra-Chill/homeboy.git", true),
            ("https://github.com/Extra-Chill/homeboy-extensions", false),
            ("https://github.example.com/Extra-Chill/homeboy", false),
            ("/srv/homeboy", false),
        ] {
            assert_eq!(same_extension_source(homeboy, other), same, "{other}");
        }
        assert!(same_extension_source("/srv/homeboy.git", "/srv/homeboy/"));
    }
}
