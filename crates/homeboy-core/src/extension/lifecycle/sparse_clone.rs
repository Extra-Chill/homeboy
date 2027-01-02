//! Prepare URL sources without materializing unrelated monorepo trees.
use std::path::{Component, Path};

use homeboy_core::error::{Error, Result};
use homeboy_core::extension::root_manifest::{ExtensionRootManifest, SharedAssetDeclaration};
use homeboy_core::git;

const ROOT_MANIFEST: &str = "homeboy-extension-root.json";

pub(super) fn clone_extension(
    url: &str,
    target: &Path,
    revision: Option<&str>,
    id: &str,
) -> Result<()> {
    clone_extensions(url, target, revision, &[id])
}

/// Prepare one checkout holding every requested extension (and the shared
/// assets their roots declare), so a batch fetches the source only once.
pub(super) fn clone_extensions(
    url: &str,
    target: &Path,
    revision: Option<&str>,
    ids: &[&str],
) -> Result<()> {
    clone_with_history(url, target, revision, ids, &[])
}

pub(super) fn clone_with_history(
    url: &str,
    target: &Path,
    revision: Option<&str>,
    ids: &[&str],
    previous: &[&str],
) -> Result<()> {
    clone_ids_with_history(url, target, revision, ids, previous, |cwd, args| {
        git::run_git_with_env_timeout(
            cwd,
            args,
            "prepare extension source",
            &[],
            super::EXTENSION_SOURCE_PREPARE_TIMEOUT,
        )
    })
}

#[cfg(test)]
pub(super) fn clone_with_runner(
    url: &str,
    target: &Path,
    revision: Option<&str>,
    id: &str,
    run: impl FnMut(&Path, &[&str]) -> Result<String>,
) -> Result<()> {
    clone_ids_with_runner(url, target, revision, &[id], run)
}

#[cfg(test)]
pub(super) fn clone_ids_with_runner(
    url: &str,
    target: &Path,
    revision: Option<&str>,
    ids: &[&str],
    run: impl FnMut(&Path, &[&str]) -> Result<String>,
) -> Result<()> {
    clone_ids_with_history(url, target, revision, ids, &[], run)
}

fn clone_ids_with_history(
    url: &str,
    target: &Path,
    revision: Option<&str>,
    ids: &[&str],
    previous: &[&str],
    mut run: impl FnMut(&Path, &[&str]) -> Result<String>,
) -> Result<()> {
    if let Err(error) =
        prepare_sparse_checkout(url, target, revision, ids, previous, false, &mut run)
    {
        discard_sparse_checkout(target, &error)?;
        git::clone_repo_at_ref_with_timeout(
            url,
            target,
            revision,
            super::EXTENSION_SOURCE_PREPARE_TIMEOUT,
        )?;
    }
    Ok(())
}

pub(super) fn checkout_pinned_extensions(
    url: &str,
    target: &Path,
    commit: &str,
    ids: &[&str],
    check_cancelled: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let run = |cwd: &Path, args: &[&str], context: &str| {
        git::run_git_cancellable(
            cwd,
            args,
            context,
            super::EXTENSION_SOURCE_PREPARE_TIMEOUT,
            check_cancelled,
        )
    };
    if let Err(error) = prepare_sparse_checkout(
        url,
        target,
        Some(commit),
        ids,
        &[],
        ids.len() > 1,
        |cwd, args| run(cwd, args, "prepare pinned extension source"),
    ) {
        check_cancelled()?;
        discard_sparse_checkout(target, &error)?;
        git::clone_repo_at_ref_with_runner(url, target, Some(commit), run)?;
    }
    let resolved = run(
        target,
        &["rev-parse", "--verify", "HEAD"],
        "verify pinned extension source",
    )?;
    verify_commit(commit, resolved.trim())
}

fn discard_sparse_checkout(target: &Path, error: &Error) -> Result<()> {
    eprintln!("Sparse extension clone failed; falling back to full blobless clone: {error}");
    if target.exists() {
        std::fs::remove_dir_all(target).map_err(|error| {
            Error::internal_io(error.to_string(), Some("clean sparse clone".into()))
        })?;
    }
    Ok(())
}

fn verify_commit(commit: &str, resolved: &str) -> Result<()> {
    if !commit.eq_ignore_ascii_case(resolved) {
        return Err(Error::invalid_argument(
            "revision",
            "Git resolved a different commit than requested",
        ));
    }
    Ok(())
}

fn prepare_sparse_checkout(
    url: &str,
    target: &Path,
    revision: Option<&str>,
    ids: &[&str],
    previous: &[&str],
    allow_missing_ids: bool,
    mut run: impl FnMut(&Path, &[&str]) -> Result<String>,
) -> Result<()> {
    let target_path = target.to_string_lossy();
    let commit = revision.filter(|rev| super::release_revision::is_object_id(rev));
    let head = if let Some(commit) = commit {
        let mut args = vec!["init"];
        if commit.len() == 64 {
            args.push("--object-format=sha256");
        }
        args.push(&target_path);
        run(Path::new("."), &args)?;
        run(target, &["remote", "add", "origin", url])?;
        let mut fetch = vec!["fetch", "--depth=1", "--filter=blob:none", "origin", commit];
        let target_only = fetch.len();
        let previous: std::collections::BTreeSet<_> = previous
            .iter()
            .copied()
            .filter(|rev| {
                *rev != commit
                    && rev.len() == commit.len()
                    && super::release_revision::is_object_id(rev)
            })
            .collect();
        fetch.extend(previous);
        if let Err(error) = run(target, &fetch) {
            if fetch.len() == target_only {
                return Err(error);
            }
            // Old trees only enable a no-op. Never let a vanished old
            // commit stop us materializing the selected target.
            run(target, &fetch[..target_only])?;
        }
        if fetch.len() == target_only {
            "FETCH_HEAD"
        } else {
            commit
        }
    } else {
        let mut args = vec![
            "clone",
            "--depth=1",
            "--filter=blob:none",
            "--no-checkout",
            "--sparse",
        ];
        if let Some(revision) = revision {
            args.extend(["--branch", revision]);
        }
        args.extend([url, &target_path]);
        run(Path::new("."), &args)?;
        "HEAD"
    };
    let resolved = run(target, &["rev-parse", "--verify", head])?;
    let revision = resolved.trim();
    if let Some(commit) = commit {
        verify_commit(commit, revision)?;
    }
    let tree = run(target, &["ls-tree", "-r", "--name-only", "-z", revision])?;
    let files: Vec<_> = tree.split('\0').filter(|s| !s.is_empty()).collect();
    if ids
        .iter()
        .any(|id| files.contains(&format!("{id}.json").as_str()))
    {
        // A root extension owns its whole repository (including runtime files).
        run(target, &["sparse-checkout", "disable"])?;
        run(target, &["checkout", "--quiet", revision])?;
        return Ok(());
    }
    let mut roots = vec![String::new()];
    let mut nested: Vec<_> = files
        .iter()
        .filter_map(|path| path.strip_suffix(&format!("/{ROOT_MANIFEST}")))
        .filter(|root| !root.split('/').any(|part| part.starts_with('.')))
        .collect();
    nested.sort();
    roots.extend(nested.into_iter().map(|root| format!("{root}/")));
    let mut paths: Vec<String> = Vec::new();
    let mut seen_roots: Vec<&String> = Vec::new();
    for id in ids {
        let Some(root) = roots
            .iter()
            .find(|root| files.contains(&format!("{root}{id}/{id}.json").as_str()))
        else {
            if allow_missing_ids {
                continue; // Report absent pins individually during extraction.
            }
            return Err(Error::internal_io(
                format!("No sparse layout found for extension {id}"),
                None,
            ));
        };
        let extension_path = format!("{root}{id}");
        if !paths.contains(&extension_path) {
            paths.push(extension_path);
        }
        if seen_roots.contains(&root) {
            continue;
        }
        seen_roots.push(root);
        let manifest_path = format!("{root}{ROOT_MANIFEST}");
        if !files.contains(&manifest_path.as_str()) {
            continue;
        }
        let raw = run(target, &["show", &format!("{revision}:{manifest_path}")])?;
        // Match the resolver's treatment of invalid root declarations.
        let Ok(manifest) = serde_json::from_str::<ExtensionRootManifest>(&raw) else {
            continue;
        };
        for asset in manifest.shared_assets {
            let path = SharedAssetDeclaration::path(asset).trim().to_string();
            if path.is_empty() {
                continue;
            }
            // Never let a declaration become a sparse-checkout option or
            // escape the owning root. The normal resolver validates it too.
            if Path::new(&path)
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(Error::internal_io("Unsafe shared asset path", None));
            }
            let asset_path = format!("{root}{path}");
            if !paths.contains(&asset_path) {
                paths.push(asset_path);
            }
        }
    }
    if paths.is_empty() {
        // An empty cone hides the manifests used to report available extensions.
        return Err(Error::internal_io("No sparse extension layout found", None));
    }
    // Cone mode includes files in every ancestor, so the owning root
    // manifest is included without selecting its entire directory.
    let mut args = vec!["sparse-checkout", "set", "--cone", "--"];
    args.extend(paths.iter().map(String::as_str));
    run(target, &args)?;
    run(target, &["checkout", "--quiet", revision])?;
    Ok(())
}
