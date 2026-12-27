//! Safety and Git operations for controller-owned Cook baseline checkouts.

use super::unrecorded::{discover, matching_stash, remove_linked_checkout};
use super::*;
use std::time::{Duration, Instant};

pub const COOK_BASELINE_DIR: &str = "cook-baseline";

/// Map a direct entry of the Cook baseline root to its checkout path.
/// This describes the layout only; callers must validate the checkout on disk.
pub fn cook_baseline_checkout(entry: &Path) -> Option<PathBuf> {
    let name = entry.file_name()?.to_str()?;
    if name.starts_with("baseline-") {
        Some(entry.to_owned())
    } else if name.starts_with("gate-baseline-") || name.starts_with("gate-repro-") {
        Some(entry.join("base"))
    } else {
        None
    }
}

/// Only the layouts created by Cook are eligible, and symlinks cannot route
/// removal to another checkout.
pub fn is_cook_baseline(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .ok()
        .and_then(|relative| relative.iter().next())
        .and_then(|entry| cook_baseline_checkout(&root.join(entry)))
        .as_deref()
        == Some(path)
        && path.is_absolute()
        && path.canonicalize().as_deref().ok() == Some(path)
}

/// Fence an in-process baseline (including gate replays that have no run plan).
/// Detached dispatch transfers protection to its durable controller plan.
pub fn hold_cook_baseline(path: &Path) -> Result<fs::File> {
    let file = fs::File::open(path.join(".git"))
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    FileExt::lock_shared(&file).map_err(|error| Error::internal_io(error.to_string(), None))?;
    Ok(file)
}

/// An inspected detached checkout that cleanup may size and remove. Neither
/// removal nor pruning changes candidate refs.
pub struct ReclaimableCookBaseline {
    path: PathBuf,
    source: PathBuf,
    _lock: fs::File,
}

impl ReclaimableCookBaseline {
    pub fn estimated_bytes(&self, deadline: Option<Instant>) -> u64 {
        store_ops::measure_cleanup_candidate(&self.path, deadline)
    }

    pub fn remove(self, deadline: Option<Instant>) -> Result<()> {
        remove_linked_checkout(&self.source, &self.path, true, deadline)?;
        if let Some(holder) = self
            .path
            .parent()
            .filter(|holder| cook_baseline_checkout(holder).as_deref() == Some(self.path.as_path()))
        {
            // Never remove other contents of a holder.
            let _ = fs::remove_dir(holder);
        }
        Ok(())
    }
}

/// Require all commits reachable only through this checkout to be synthetic.
/// Candidate refs cover candidates written with a configured human identity,
/// along with their ancestry. For terminal release, local branches and tags
/// also preserve history; orphan discovery requires the stricter remote proof.
pub fn inspect_cook_baseline(
    path: &Path,
    min_idle: Option<Duration>,
    deadline: Option<Instant>,
) -> Result<std::result::Result<ReclaimableCookBaseline, &'static str>> {
    let Some(checkout) = discover(&path.to_string_lossy(), deadline)? else {
        return Ok(Err("not_a_linked_worktree"));
    };
    store_ops::verify_linked_worktree_root_until(path, deadline)?;
    let lock = fs::File::open(path.join(".git"))
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    if !FileExt::try_lock_exclusive(&lock)
        .map_err(|error| Error::internal_io(error.to_string(), None))?
    {
        return Ok(Err("live_cook_or_run"));
    }
    if checkout.branch.is_some() || checkout.head.is_empty() {
        return Ok(Err("not_a_detached_commit"));
    }
    if min_idle.is_some_and(|floor| checkout.idle_for().is_none_or(|idle| idle < floor)) {
        return Ok(Err("within_idle_floor"));
    }
    if std::env::current_dir()
        .and_then(|cwd| cwd.canonicalize())
        .map_err(|error| Error::internal_io(error.to_string(), None))?
        .starts_with(path)
        || crate::cleanup::cargo_build_lock_is_held(path)
    {
        return Ok(Err("checkout_in_use"));
    }
    let run =
        |args| store_ops::run_inventory_git_until(path, args, "inspect Cook baseline", deadline);
    let status = run(&[
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--ignore-submodules=none",
    ])?;
    // An interrupted removal can leave only unstaged deletions. Require the
    // full status before treating those as safe: bounded Git captures a tail.
    if !status.is_empty()
        && (min_idle.is_none()
            || status.len() >= homeboy_engine_primitives::command::DEFAULT_CAPTURE_LIMIT_BYTES
            || !status.lines().all(|row| row.starts_with(" D "))
            // A missing intent-to-add file also shows as ` D `, but is not
            // in HEAD. Require the index to agree with the commit.
            || !run(&[
                "diff-index",
                "--cached",
                "--name-only",
                "--ignore-submodules=none",
                "HEAD",
                "--",
            ])?
            .is_empty())
    {
        return Ok(Err("dirty_worktree"));
    }
    if matching_stash(path, None, &checkout.head, deadline)?.is_some() {
        return Ok(Err("worktree_has_stash"));
    }
    let mut args = vec![
        "log",
        "--format=%an%x00%ae%x00%s",
        &checkout.head,
        "--not",
        "--remotes",
        "--glob=refs/homeboy/candidates/*",
    ];
    if min_idle.is_none() {
        args.extend(["--branches", "--tags"]);
    }
    if !run(&args)?.lines().all(is_synthetic_cook_commit) {
        return Ok(Err("unpreserved_human_commit"));
    }
    Ok(Ok(ReclaimableCookBaseline {
        path: checkout.worktree,
        source: checkout.primary_checkout,
        _lock: lock,
    }))
}

fn is_synthetic_cook_commit(line: &str) -> bool {
    matches!(
        line.strip_prefix("Homeboy\0homeboy@localhost\0"),
        Some(
            "homeboy: current Cook baseline"
                | "homeboy: Cook pre-existing candidate baseline"
                | "homeboy: cook candidate"
        )
    )
}
