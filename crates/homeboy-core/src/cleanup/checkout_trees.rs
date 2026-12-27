//! Reconstructable trees inside one checkout another lifecycle owns.
//!
//! `repo-artifacts` decides *which* paths are reconstructable: the same
//! declarations, install scopes and Git checks answer here. The caller owns
//! *when*: it proves nothing uses the checkout before it inspects a tree, and
//! again before it removes one. Both steps stop at a deadline and resume.

use std::cell::Cell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::path_usage::{walk_paths, PathUsageOptions};
use super::{
    artifact_declarations, cargo_build_lock_is_held, git_safety, has_tracked_changes_under,
    has_untracked_work_at, is_safe_artifact_path, tracked_files, tracked_pathspec,
    tracks_files_under, GitSafety, LITERAL_PATHSPEC_PREFIX,
};
use crate::{Error, Result};

const NESTED_CHECKOUT: &str = "tree contains a nested Git checkout";

/// A declared tree that passed every Git and path check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutTree {
    pub relative_path: String,
    pub kind: String,
    pub declared_by: String,
    pub rehydrate_command: Option<String>,
}

/// A declared tree that stays, and whether a later pass can decide otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedCheckoutTree {
    pub relative_path: String,
    pub reason: String,
    pub transient: bool,
}

#[derive(Debug, Default)]
pub struct CheckoutTrees {
    pub removable: Vec<CheckoutTree>,
    pub retained: Vec<RetainedCheckoutTree>,
}

/// Resolve every declared tree that exists in `checkout`.
pub fn checkout_trees(checkout: &Path) -> Result<CheckoutTrees> {
    let mut trees = CheckoutTrees::default();
    let mut safety = None;
    let mut eligible = Vec::new();
    for declaration in artifact_declarations(checkout)? {
        let relative_path = declaration.relative_path;
        if fs::symlink_metadata(checkout.join(&relative_path)).is_err() {
            continue;
        }
        let blocked = if declaration.reconstructable {
            let safety = match &mut safety {
                Some(safety) => &*safety,
                empty => empty.insert(git_safety(checkout)?),
            };
            tree_block_reason(checkout, safety, &relative_path)?
        } else {
            Some(("declared artifact is a release asset", false))
        };
        match blocked {
            Some((reason, transient)) => trees.retained.push(RetainedCheckoutTree {
                relative_path,
                reason: reason.to_string(),
                transient,
            }),
            None => eligible.push(CheckoutTree {
                relative_path,
                kind: declaration.kind,
                declared_by: declaration.declared_by,
                rehydrate_command: declaration.rehydrate_command,
            }),
        }
    }
    let pathspecs: Vec<_> = eligible
        .iter()
        .map(|tree| tracked_pathspec(&tree.relative_path))
        .collect();
    let listing = tracked_files(checkout, &pathspecs)?;
    let tracked: std::collections::BTreeSet<_> = listing.split(|byte| *byte == 0).collect();
    for (tree, pathspec) in eligible.into_iter().zip(pathspecs) {
        let path = pathspec
            .strip_prefix(LITERAL_PATHSPEC_PREFIX)
            .expect("literal pathspec");
        let prefix = format!("{path}/");
        if let Some((reason, transient)) = tracked_or_build_block_reason(
            checkout,
            tracked.contains(path.as_bytes())
                || tracked
                    .range(prefix.as_bytes()..)
                    .next()
                    .is_some_and(|file| file.starts_with(prefix.as_bytes())),
        ) {
            trees.retained.push(RetainedCheckoutTree {
                relative_path: tree.relative_path,
                reason: reason.to_string(),
                transient,
            });
        } else {
            trees.removable.push(tree);
        }
    }
    Ok(trees)
}

/// Why `relative_path` must stay, and whether that can change on its own.
fn tree_block_reason(
    checkout: &Path,
    safety: &GitSafety,
    relative_path: &str,
) -> Result<Option<(&'static str, bool)>> {
    let relative = Path::new(relative_path);
    if !is_safe_artifact_path(relative_path)
        || relative.components().any(|part| is_git(part.as_ref()))
    {
        return Ok(Some((
            "declared artifact path is not a safe repo-relative path",
            false,
        )));
    }
    let mut path = checkout.to_path_buf();
    for component in relative.components() {
        path.push(component);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        if metadata.file_type().is_symlink() {
            return Ok(Some(("tree is a symlink or is reached through one", false)));
        }
        // Git answers for the outer checkout only, so a path inside a nested
        // one (a submodule, for example) has no tracked-file evidence here.
        if fs::symlink_metadata(path.join(".git")).is_ok() {
            return Ok(Some((
                "tree is, or is inside, a nested Git checkout",
                false,
            )));
        }
    }
    if has_tracked_changes_under(&safety.dirty_paths, relative_path) {
        return Ok(Some((
            "artifact path contains tracked or staged source changes",
            false,
        )));
    }
    if has_untracked_work_at(&safety.untracked_paths, relative_path) {
        return Ok(Some((
            "artifact path holds untracked work that Git does not ignore",
            false,
        )));
    }
    Ok(None)
}

fn tracked_or_build_block_reason(checkout: &Path, tracked: bool) -> Option<(&'static str, bool)> {
    if tracked {
        Some(("artifact path contains files tracked by Git", false))
    } else if cargo_build_lock_is_held(checkout) {
        Some(("a Cargo build holds the target lock", true))
    } else {
        None
    }
}

fn is_git(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case(".git")
}

/// Resumable inspection of one tree: its size and whether
/// it contains a nested Git checkout. Complete once nothing is `pending`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutTreeInspection {
    pub relative_path: String,
    pending: Vec<PathBuf>,
    pub bytes: u64,
    pub inodes: u64,
    nested_checkout: bool,
}

impl CheckoutTreeInspection {
    /// Checkpoint a tree whose inspection has not started yet.
    pub fn new(checkout: &Path, relative_path: &str) -> Self {
        Self {
            relative_path: relative_path.to_string(),
            pending: vec![checkout.join(relative_path)],
            ..Default::default()
        }
    }

    pub fn is_complete(&self) -> bool {
        self.pending.is_empty()
    }

    /// Why the inspected tree must stay.
    pub fn block_reason(&self) -> Option<&'static str> {
        self.nested_checkout.then_some(NESTED_CHECKOUT)
    }
}

/// Inspect a tree until `deadline`, continuing `resume` when it stopped early.
/// Every call visits at least one entry, so repeated passes finish.
pub fn inspect_checkout_tree(
    checkout: &Path,
    relative_path: &str,
    resume: Option<CheckoutTreeInspection>,
    deadline: Option<Instant>,
) -> Result<CheckoutTreeInspection> {
    let mut inspection = resume
        .filter(|resume| resume.relative_path == relative_path && !resume.is_complete())
        .unwrap_or_else(|| CheckoutTreeInspection::new(checkout, relative_path));
    // A resumed entry can have vanished since the previous pass.
    inspection
        .pending
        .retain(|path| fs::symlink_metadata(path).is_ok());
    let nested = Cell::new(false);
    let filter = |path: &Path| {
        if path.file_name().is_some_and(is_git) {
            nested.set(true);
        }
        true
    };
    let walk = walk_paths(
        std::mem::take(&mut inspection.pending),
        PathUsageOptions {
            deadline,
            entry_filter: Some(&filter),
            allow_first_step: true,
            dedupe_hard_links: true,
            ..Default::default()
        },
        &mut Instant::now,
    )?;
    inspection.pending = walk.pending;
    inspection.bytes += walk.usage.logical_bytes;
    inspection.inodes += walk.inodes;
    inspection.nested_checkout |= nested.get();
    Ok(inspection)
}

/// What one removal attempt freed. An interrupted removal leaves the rest of
/// the tree for the next pass, which finds it through the same declaration.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CheckoutTreeRemoval {
    pub bytes: u64,
    pub inodes: u64,
    pub complete: bool,
    /// Why the rest of the tree stayed, unless the deadline stopped it.
    pub retained: Option<RetainedCheckoutTree>,
    /// Directory entries unlinked. A hard link elsewhere keeps its inode, so
    /// this can exceed `inodes`.
    unlinked: u64,
}

/// Recheck the tree against Git and the filesystem, then remove it until
/// `deadline`. Symlinks inside it are unlinked, never followed.
pub fn remove_checkout_tree(
    checkout: &Path,
    tree: &CheckoutTree,
    deadline: Option<Instant>,
    minimum_work: Duration,
) -> Result<CheckoutTreeRemoval> {
    let mut removal = CheckoutTreeRemoval::default();
    let retained = |reason: String, transient| {
        Some(RetainedCheckoutTree {
            relative_path: tree.relative_path.clone(),
            reason,
            transient,
        })
    };
    let blocked = match tree_block_reason(checkout, &git_safety(checkout)?, &tree.relative_path)? {
        Some(reason) => Some(reason),
        None => tracked_or_build_block_reason(
            checkout,
            tracks_files_under(checkout, &tree.relative_path)?,
        ),
    };
    if let Some((reason, transient)) = blocked {
        removal.retained = retained(reason.to_string(), transient);
        return Ok(removal);
    }
    let deadline = deadline.map(|end| end.max(Instant::now() + minimum_work));
    match remove_entries(&checkout.join(&tree.relative_path), deadline, &mut removal) {
        Ok(complete) => removal.complete = complete,
        Err(error) => {
            removal.retained = retained(format!("tree could not be removed: {error}"), true);
        }
    }
    Ok(removal)
}

/// Returns whether `path` is gone. Always removes at least one entry.
fn remove_entries(
    path: &Path,
    deadline: Option<Instant>,
    removal: &mut CheckoutTreeRemoval,
) -> io::Result<bool> {
    if removal.unlinked > 0 && deadline.is_some_and(|end| Instant::now() >= end) {
        return Ok(false);
    }
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        metadata => metadata?,
    };
    if metadata.is_dir() {
        let entries = fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?;
        if entries.iter().any(|entry| is_git(&entry.file_name())) {
            return Err(io::Error::other(NESTED_CHECKOUT));
        }
        for entry in entries {
            if !remove_entries(&entry.path(), deadline, removal)? {
                return Ok(false);
            }
        }
        fs::remove_dir(path)?;
        removal.inodes += 1;
    } else {
        fs::remove_file(path)?;
        if is_last_link(&metadata) {
            removal.bytes += metadata.len();
            removal.inodes += 1;
        }
    }
    removal.unlinked += 1;
    Ok(true)
}

#[cfg(unix)]
fn is_last_link(metadata: &fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(metadata) <= 1
}

#[cfg(not(unix))]
fn is_last_link(_metadata: &fs::Metadata) -> bool {
    true
}
