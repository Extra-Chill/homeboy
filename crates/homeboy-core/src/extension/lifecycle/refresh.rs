//! Refresh an installation from an explicit source or its recorded origin.

use std::fs;
use std::path::{Path, PathBuf};

use homeboy_core::error::{Error, Result};
use homeboy_core::paths;
use homeboy_engine_primitives::shell::shell_arg;

use super::install_sources::{
    install_from_path, install_from_url, local_extension_id, local_source_directory,
    resolve_local_extension, resolved_local_source_revision, shared_assets_for_root, ROOT_MANIFEST,
};
use super::repair::{replace_from_path, replace_with_setup};
use super::{
    derive_id_from_url, is_git_url, is_local_source, read_source_url, slugify_id,
    write_source_metadata, InstallResult,
};

#[derive(Debug, Clone)]
pub struct RefreshResult {
    pub extension_id: String,
    pub url: String,
    pub path: PathBuf,
    pub manifest_path: PathBuf,
    pub source_revision: Option<String>,
    pub uninstalled_previous: bool,
}

/// An explicit URL/path takes precedence over a bare installed ID. The ID is
/// looked up on the machine executing refresh, not on a Lab controller.
pub fn refresh(
    source: &str,
    id_override: Option<&str>,
    revision: Option<&str>,
) -> Result<RefreshResult> {
    refresh_with_setup(source, id_override, revision, true)
}

/// Refresh the tree, optionally leaving runtime setup to the caller.
pub fn refresh_with_setup(
    source: &str,
    id_override: Option<&str>,
    revision: Option<&str>,
    run_setup: bool,
) -> Result<RefreshResult> {
    let id = match id_override {
        Some(id) => slugify_id(id)?,
        None if is_local_source(source) => {
            local_extension_id(source, &local_source_directory(source)?, None)?
        }
        None => derive_id_from_url(source)?,
    };
    let extension_dir = paths::extension(&id)?;
    let installed = fs::symlink_metadata(&extension_dir).is_ok();
    let by_id = installed && id_override.is_none() && source == id && !is_local_source(source);
    let (source, saved_ref) = if by_id {
        let source = recorded_refresh_source(&extension_dir, &id)?;
        let saved_ref = super::update::read_source_requested_ref(&extension_dir);
        (source, saved_ref)
    } else {
        (source.to_owned(), None)
    };
    let explicit_ref = revision.is_some();
    let revision = revision.or(saved_ref.as_deref());
    let install = |source: &str, rev: Option<&str>, setup_replay: Option<&[String]>| {
        if installed {
            let replaced = match setup_replay {
                Some(_) => {
                    replace_from_path(source, Some(&id), false, rev, setup_replay, run_setup)
                }
                None => replace_with_setup(source, Some(&id), rev, run_setup, explicit_ref),
            }?;
            Ok(InstallResult {
                extension_id: replaced.extension_id,
                url: replaced.source,
                path: extension_dir.clone(),
                manifest_path: replaced.manifest_path,
                source_revision: replaced.source_revision,
            })
        } else if is_git_url(source) {
            install_from_url(source, Some(&id), rev, run_setup)
        } else {
            install_from_path(source, Some(&id), rev, setup_replay, run_setup)
        }
    };
    let result = if is_git_url(&source)
        || (by_id
            && extension_dir.is_symlink()
            && super::managed_snapshot_path(&extension_dir).is_none())
    {
        install(&source, revision, None)
    } else {
        local_source_directory(&source).and_then(|origin| {
            if installed && !explicit_ref {
                let candidate = resolved_local_source_revision(&origin, revision);
                super::release_revision::guard_replacement(
                    &extension_dir,
                    &origin.to_string_lossy(),
                    candidate.as_deref(),
                )?;
            }
            refresh_snapshot(&origin, &id, revision, install)
        })
    }
    .map_err(|err| {
        if by_id {
            err.with_hint(refresh_command(&source, &id))
        } else {
            err
        }
    })?;
    Ok(RefreshResult {
        extension_id: result.extension_id,
        url: result.url,
        path: result.path,
        manifest_path: result.manifest_path,
        source_revision: result.source_revision,
        uninstalled_previous: installed,
    })
}

fn refresh_command(source: &str, id: &str) -> String {
    format!("homeboy extension refresh {} --id {id}", shell_arg(source))
}

fn recorded_refresh_source(extension_dir: &Path, id: &str) -> Result<String> {
    let recorded = read_source_url(extension_dir);
    let target = fs::read_link(extension_dir).ok().and_then(|target| {
        Some(
            extension_dir
                .parent()?
                .join(target)
                .to_string_lossy()
                .into_owned(),
        )
    });
    if let Some(source) = target
        .into_iter()
        .chain(recorded)
        .find(|source| super::source::managed_snapshot_source(Path::new(source)).is_none())
    {
        return Ok(source);
    }

    let manifest_source = super::load_extension(id)
        .ok()
        .and_then(|manifest| manifest.source_url.clone())
        .filter(|source| is_git_url(source));
    let command = manifest_source.map_or_else(
        || format!("homeboy extension refresh <original-source-path> --id {id}"),
        |source| refresh_command(&source, id),
    );
    Err(Error::validation_invalid_argument(
        "source",
        format!("Extension '{id}' has no recorded original refresh source."),
        Some(id.to_owned()),
        None,
    )
    .with_hint(format!("Refresh from the original source: {command}")))
}

fn refresh_snapshot(
    origin: &Path,
    id: &str,
    revision: Option<&str>,
    install: impl FnOnce(&str, Option<&str>, Option<&[String]>) -> Result<InstallResult>,
) -> Result<InstallResult> {
    let source = resolve_local_extension(origin, id)?;
    if super::source::managed_snapshot_source(&source).is_some() {
        return Err(Error::validation_invalid_argument(
            "source",
            "Cannot refresh from a managed snapshot; use the original source instead",
            Some(source.to_string_lossy().into_owned()),
            None,
        ));
    }
    let source_revision = resolved_local_source_revision(origin, revision);
    let durable_root = paths::extension_source_root(id)?;
    let sources = durable_root
        .parent()
        .expect("extension source root has a parent");
    let io_error = |err: std::io::Error| {
        Error::internal_io(
            err.to_string(),
            Some("stage extension refresh snapshot".to_owned()),
        )
    };
    fs::create_dir_all(sources).map_err(io_error)?;
    if sources
        .canonicalize()
        .map_err(io_error)?
        .starts_with(&source)
    {
        return Err(Error::validation_invalid_argument(
            "source",
            "Local source contains the managed snapshot store",
            Some(source.to_string_lossy().into_owned()),
            None,
        ));
    }
    let temp = tempfile::tempdir_in(sources).map_err(io_error)?;
    let staged = temp.path().join("snapshot");
    let staged_extension = staged.join(id);
    fs::create_dir_all(&staged_extension).map_err(io_error)?;
    for entry in fs::read_dir(&source).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        // A snapshot has no independent Git checkout. In particular a copied
        // worktree's .git file would still point back at the original index.
        if entry.file_name() == ".git" {
            continue;
        }
        let target = staged_extension.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target).map_err(io_error)?;
        }
    }
    if let Some(root) = source.parent() {
        let manifest = root.join(ROOT_MANIFEST);
        if manifest.is_file() {
            fs::copy(manifest, staged.join(ROOT_MANIFEST)).map_err(io_error)?;
        }
        for asset in shared_assets_for_root(root) {
            // Shared roots must stay within the source and snapshot trees.
            if Path::new(&asset)
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return Err(Error::validation_invalid_argument(
                    "shared_assets",
                    "Invalid shared asset path",
                    Some(asset),
                    None,
                ));
            }
            if root.join(&asset).is_dir() {
                copy_tree(&root.join(&asset), &staged.join(asset))?;
            }
        }
    }

    let backup = temp.path().join("previous");
    let had_previous = fs::symlink_metadata(&durable_root).is_ok();
    if had_previous {
        fs::rename(&durable_root, &backup).map_err(io_error)?;
    }
    let attempt = fs::rename(&staged, &durable_root)
        .map_err(io_error)
        .and_then(|()| {
            // The staged snapshot is rolled back when setup fails, so the
            // replay must refresh from the original source.
            let mut replay = ["homeboy", "extension", "refresh"]
                .map(str::to_owned)
                .to_vec();
            replay.push(origin.to_string_lossy().into_owned());
            replay.extend(["--id".to_owned(), id.to_owned()]);
            if let Some(revision) = revision {
                replay.extend(["--ref".to_owned(), revision.to_owned()]);
            }
            install(
                &durable_root.join(id).to_string_lossy(),
                source_revision.as_deref().or(revision),
                Some(&replay),
            )
        });
    let mut result = match attempt {
        Ok(result) => result,
        Err(err) => {
            if had_previous {
                let restore = (|| {
                    if durable_root.exists() {
                        fs::rename(&durable_root, &staged)?;
                    }
                    fs::rename(&backup, &durable_root)
                })();
                if let Err(restore) = restore {
                    let retained = temp.keep();
                    return Err(err.with_hint(format!(
                        "Could not restore previous snapshot ({restore}); backup retained at {}",
                        retained.join("previous").display()
                    )));
                }
            } else if durable_root.exists() {
                let _ = fs::rename(&durable_root, &staged);
            }
            return Err(err);
        }
    };
    result.url = origin.to_string_lossy().into_owned();
    result.source_revision = source_revision;
    write_source_metadata(&result.path, &result.url, result.source_revision.clone());
    super::write_requested_source_ref(&result.path, revision);
    Ok(result)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    homeboy_core::io::copy_tree(
        src,
        dst,
        "extension.refresh.snapshot",
        homeboy_core::io::EntryPolicy::CopyAnyNonDir,
    )
}
