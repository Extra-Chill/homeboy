use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::agent_task::AgentTaskOutcome;
use homeboy_core::observation::ObservationStore;
use homeboy_core::output::{OutputBudget, OutputPresentation, OutputTruncation};
use homeboy_core::{git, paths, Error, Result};
use homeboy_error::posix_quote_arg;

mod dependency_trees;
mod orphaned_worktree;
use dependency_trees::WorkspaceUses;
pub use dependency_trees::{
    DependencyTree, DependencyTreeReport, DependencyTreeState, RetainedDependencyTree,
    ShortenedRecoveryWindow, TREE_WORK_HEADROOM,
};

pub const CONTROLLER_SCRATCH_SCHEMA: &str = "homeboy/controller-scratch/v1";
const INTERRUPTED_RETENTION: &str = "P1D";
const RETENTION_OWNER_SUMMARY_LIMIT: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControllerScratchResource {
    pub path: String,
    pub run_id: String,
    #[serde(default)]
    pub plan_id: String,
    pub task_id: String,
    #[serde(default)]
    pub attempt: u32,
    pub root_bound: String,
    pub owner_pid: u32,
    #[serde(default)]
    pub lifecycle_state: String,
    #[serde(default)]
    pub lease_id: String,
    pub reconstructable: bool,
    /// Previously recorded size estimate; reporting never inventories retained leases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Controller-created temporary state that can be removed even when it is a
    /// detached Git checkout with no upstream.
    #[serde(default)]
    pub ephemeral: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    pub created_at: String,
    /// Commit the scheduler prepared this attempt's checkout at. Recovery
    /// bundles only `<base_sha>..HEAD`, the commits the attempt produced.
    /// Resources without one (provider-registered, or recorded before the
    /// base was tracked) fall back to bundling all of HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalized_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_evidence: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted_at: Option<String>,
    /// Git registration identity of a linked worktree materialized inside this
    /// lease, recorded when the worktree is created.
    ///
    /// The live path does not need it — a linked worktree's own `.git` pointer
    /// file names its registration, and reading that is stronger evidence than
    /// anything we could remember. This field exists for the case the pointer
    /// file is already gone: a registration whose directory was deleted behind
    /// Git is exactly the leak #10568 describes, and pruning it requires
    /// knowing which repository holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_worktree: Option<ControllerScratchGitWorktree>,
    /// Progress of reclaiming dependency and build trees inside this lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency_trees: Option<DependencyTreeState>,
}

/// Where a linked Git worktree is registered.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControllerScratchGitWorktree {
    /// Absolute path of the linked worktree itself.
    pub path: String,
    /// Absolute path of the repository the worktree is registered against.
    pub source_root: String,
    /// Absolute path of the registration directory Git keeps for this worktree
    /// (`<repo>/.git/worktrees/<id>`). Recorded so a stranded registration can
    /// be removed by identity instead of by a repository-wide
    /// `git worktree prune`, which would also reap registrations Homeboy does
    /// not own.
    pub registration: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllerScratchAllocation {
    pub path: PathBuf,
    pub lease_id: String,
    pub(crate) index_path: PathBuf,
}

/// Allocate and durably register one scheduler-owned temporary root for a
/// provider dispatch attempt under `data_root`. Allocation remains separate
/// from terminal lease handling and retention policy.
pub fn allocate_attempt_at(
    data_root: &Path,
    run_id: &str,
    plan_id: &str,
    task_id: &str,
    attempt: u32,
) -> Result<ControllerScratchAllocation> {
    let store = data_root.join("controller-scratch");
    allocate_attempt_at_roots(
        run_id,
        plan_id,
        task_id,
        attempt,
        store.join("attempts"),
        store.join("resources.json"),
    )
}

fn allocate_attempt_at_roots(
    run_id: &str,
    plan_id: &str,
    task_id: &str,
    attempt: u32,
    root: PathBuf,
    index_path: PathBuf,
) -> Result<ControllerScratchAllocation> {
    fs::create_dir_all(&root).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("create {}", root.display())),
        )
    })?;
    let root = root.canonicalize().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("canonicalize {}", root.display())),
        )
    })?;
    let lease_id = uuid::Uuid::new_v4().to_string();
    let path = root
        .join(paths::sanitize_path_segment(run_id))
        .join(paths::sanitize_path_segment(plan_id))
        .join(paths::sanitize_path_segment(task_id))
        .join(format!("attempt-{attempt}"))
        .join(&lease_id);

    // Directories are created under the index lock so cleanup, which prunes
    // empty attempt directories under the same lock, cannot remove a parent
    // of a lease that is not registered yet.
    let path = with_index_lock(&index_path, || {
        fs::create_dir_all(&path).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create {}", path.display())),
            )
        })?;
        let path = path.canonicalize().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("canonicalize {}", path.display())),
            )
        })?;
        if path == root || !path.starts_with(&root) {
            return Err(Error::validation_invalid_argument(
                "controller_scratch.path",
                "allocated scratch path must be contained by its root",
                Some(path.display().to_string()),
                None,
            ));
        }
        let mut index = read_or_recover_index_at_unlocked(&index_path)?;
        index.resources.push(ControllerScratchResource {
            path: path.display().to_string(),
            run_id: run_id.to_string(),
            plan_id: plan_id.to_string(),
            task_id: task_id.to_string(),
            attempt,
            root_bound: root.display().to_string(),
            owner_pid: std::process::id(),
            lifecycle_state: "active".to_string(),
            lease_id: lease_id.clone(),
            size_bytes: None,
            reconstructable: true,
            ephemeral: false,
            source_ref: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            finalized_at: None,
            terminal_reason: None,
            terminal_evidence: None,
            interrupted_at: None,
            git_worktree: None,
            dependency_trees: None,
            base_sha: None,
        });
        write_index_at_unlocked(&index_path, &index)?;
        Ok(path)
    })?;

    Ok(ControllerScratchAllocation {
        path,
        lease_id,
        index_path,
    })
}

/// Releases one scheduler-owned attempt after its candidate evidence has been
/// harvested. The first terminal record is authoritative, making retries and
/// duplicate provider completions safe to replay.
pub fn release_attempt(
    allocation: &ControllerScratchAllocation,
    reason: &str,
    evidence: serde_json::Value,
) -> Result<()> {
    with_index_lock(&allocation.index_path, || {
        let mut index = read_index_at_unlocked(&allocation.index_path)?;
        let Some(resource) = index.resources.iter_mut().find(|resource| {
            resource.lease_id == allocation.lease_id
                && Path::new(&resource.path) == allocation.path.as_path()
        }) else {
            // Cleanup drops the row of a finalized lease once its directory is
            // gone, so a late release of one has nothing left to record.
            if !allocation.path.exists() {
                return Ok(());
            }
            return Err(Error::validation_invalid_argument(
                "controller_scratch.lease_id",
                "allocated scratch lease is not registered",
                Some(allocation.lease_id.clone()),
                None,
            ));
        };
        if resource.finalized_at.is_none() {
            resource.lifecycle_state = "released".to_string();
            resource.finalized_at = Some(chrono::Utc::now().to_rfc3339());
            resource.terminal_reason = Some(reason.to_string());
            resource.terminal_evidence = Some(evidence);
            write_index_at_unlocked(&allocation.index_path, &index)?;
        }
        Ok(())
    })
}

/// Persist a terminal record that authorizes destructive attempt compaction.
/// Unlike ordinary release replay, an already-finalized lease is accepted only
/// when it contains byte-for-byte the same evidence. A different earlier
/// terminal record cannot accidentally authorize a later force removal.
pub fn release_attempt_with_compaction_authorization(
    allocation: &ControllerScratchAllocation,
    reason: &str,
    evidence: serde_json::Value,
) -> Result<()> {
    with_index_lock(&allocation.index_path, || {
        let mut index = read_index_at_unlocked(&allocation.index_path)?;
        let Some(resource) = index.resources.iter_mut().find(|resource| {
            resource.lease_id == allocation.lease_id
                && Path::new(&resource.path) == allocation.path.as_path()
        }) else {
            return Err(Error::validation_invalid_argument(
                "controller_scratch.lease_id",
                "allocated scratch lease is not registered",
                Some(allocation.lease_id.clone()),
                None,
            ));
        };
        if resource.finalized_at.is_none() {
            resource.lifecycle_state = "released".to_string();
            resource.finalized_at = Some(chrono::Utc::now().to_rfc3339());
            resource.terminal_reason = Some(reason.to_string());
            resource.terminal_evidence = Some(evidence);
            return write_index_at_unlocked(&allocation.index_path, &index);
        }
        if resource.terminal_reason.as_deref() == Some(reason)
            && resource.terminal_evidence.as_ref() == Some(&evidence)
        {
            return Ok(());
        }
        Err(Error::validation_invalid_argument(
            "controller_scratch.compaction_authorization",
            "lease already has different terminal evidence and cannot authorize compaction",
            Some(allocation.lease_id.clone()),
            None,
        ))
    })
}

/// Release `allocation` as a terminal attempt whose owner process has exited,
/// as a crashed or finished scheduler leaves it.
///
/// Retention fixtures outside this crate need a lease that cleanup may reclaim
/// without forging the index layout this module owns.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn release_aged_attempt_by_exited_owner_for_test(
    allocation: &ControllerScratchAllocation,
) -> Result<()> {
    release_attempt(allocation, "test", serde_json::Value::Null)?;
    with_index_lock(&allocation.index_path, || {
        let mut index = read_index_at_unlocked(&allocation.index_path)?;
        for resource in index
            .resources
            .iter_mut()
            .filter(|resource| resource.lease_id == allocation.lease_id)
        {
            resource.owner_pid = u32::MAX;
            resource.finalized_at = Some("2020-01-01T00:00:00Z".to_owned());
        }
        write_index_at_unlocked(&allocation.index_path, &index)
    })
}

/// Mark a controller-owned allocation as disposable temporary state. This is
/// intentionally separate from ordinary attempt scratch: an interrupted
/// detached checkout has no upstream by design, so the normal unpushed-Git
/// retention guard would otherwise retain it forever.
pub fn mark_attempt_ephemeral(allocation: &ControllerScratchAllocation) -> Result<()> {
    with_index_lock(&allocation.index_path, || {
        let mut index = read_index_at_unlocked(&allocation.index_path)?;
        let resource = index
            .resources
            .iter_mut()
            .find(|resource| {
                resource.lease_id == allocation.lease_id
                    && Path::new(&resource.path) == allocation.path.as_path()
            })
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "controller_scratch.lease_id",
                    "allocated scratch lease is not registered",
                    Some(allocation.lease_id.clone()),
                    None,
                )
            })?;
        resource.ephemeral = true;
        write_index_at_unlocked(&allocation.index_path, &index)
    })
}

/// Record the attempt checkout prepared inside an allocated scratch lease: the
/// commit it was prepared at, and the Git registration of its linked worktree,
/// binding both to the durable run that owns the lease (#10568, #15052).
///
/// The base bounds terminal recovery to the commits the attempt produced.
///
/// The registration is read back out of Git rather than taken from the caller:
/// the worktree's own `.git` pointer file is the only authority on which
/// repository holds its registration, and a caller-supplied source root that
/// disagrees with it would let cleanup prune the wrong repository. A path that
/// is not a linked worktree records no registration and is not an error —
/// providers may materialize plain directories.
pub fn record_attempt_workspace(
    allocation: &ControllerScratchAllocation,
    worktree: &Path,
    base_sha: &str,
) -> Result<()> {
    let registration = linked_worktree_registration(worktree);
    with_index_lock(&allocation.index_path, || {
        let mut index = read_index_at_unlocked(&allocation.index_path)?;
        let resource = index
            .resources
            .iter_mut()
            .find(|resource| {
                resource.lease_id == allocation.lease_id
                    && Path::new(&resource.path) == allocation.path.as_path()
            })
            .ok_or_else(|| {
                Error::validation_invalid_argument(
                    "controller_scratch.lease_id",
                    "allocated scratch lease is not registered",
                    Some(allocation.lease_id.clone()),
                    None,
                )
            })?;
        resource.git_worktree = registration;
        resource.base_sha = Some(base_sha.to_string());
        write_index_at_unlocked(&allocation.index_path, &index)
    })
}

/// Resolve the Git registration of a *linked* worktree from its own on-disk
/// pointer file.
///
/// A linked worktree's `.git` is a regular file containing
/// `gitdir: <repo>/.git/worktrees/<id>`, and that registration directory holds
/// a `gitdir` file pointing back at `<worktree>/.git`. Both files are written
/// by Git, so following them is ownership by recorded metadata, not by a
/// database join — and requiring the two to agree makes a half-written or
/// recycled registration unusable rather than merely suspicious.
///
/// The worktree path is taken from Git's own back-pointer rather than from the
/// argument, so the recorded string is byte-identical to what a later prune
/// will read back. Canonicalizing our argument instead would disagree with Git
/// on any platform where the temporary or home directory is reached through a
/// symlink.
///
/// A normal checkout (`.git` is a directory) has no registration to prune and
/// answers `None`, as does any pointer that cannot be parsed, resolved, or
/// cross-checked. Fail closed: the consequence of guessing here is
/// `git worktree remove` against the wrong repository.
fn linked_worktree_registration(worktree: &Path) -> Option<ControllerScratchGitWorktree> {
    let pointer = worktree.join(".git");
    if !fs::symlink_metadata(&pointer).ok()?.is_file() {
        return None;
    }
    let contents = fs::read_to_string(&pointer).ok()?;
    let registration = contents.lines().find_map(|line| {
        line.trim()
            .strip_prefix("gitdir:")
            .map(|value| PathBuf::from(value.trim()))
    })?;
    // `<repo>/.git/worktrees/<id>` -> `<repo>`. Anything shallower is not a
    // linked-worktree registration and is refused rather than reinterpreted.
    let registrations = registration.parent()?;
    if registrations.file_name()? != "worktrees" {
        return None;
    }
    let source_root = registrations.parent()?.parent()?;
    if !source_root.is_dir() {
        return None;
    }
    // Git's back-pointer: `<registration>/gitdir` names `<worktree>/.git`.
    let back_pointer = fs::read_to_string(registration.join("gitdir")).ok()?;
    let recorded_worktree = PathBuf::from(back_pointer.trim()).parent()?.to_path_buf();
    if recorded_worktree.canonicalize().ok()? != worktree.canonicalize().ok()? {
        return None;
    }
    Some(ControllerScratchGitWorktree {
        path: recorded_worktree.display().to_string(),
        source_root: source_root.canonicalize().ok()?.display().to_string(),
        registration: registration.display().to_string(),
    })
}

/// Remove one stranded Git worktree registration whose directory is already
/// gone, by identity.
///
/// Repository-wide `git worktree prune` would also reap registrations Homeboy
/// never created, so this removes exactly the recorded registration and only
/// when the registration itself still agrees that it belongs to this path:
///
/// * the worktree path must really be absent — an existing worktree is live;
/// * `<registration>/gitdir` must still name exactly `<worktree>/.git`, so a
///   reused or recycled registration id can never be mistaken for ours. The
///   recorded path came out of this same file, so this is an exact match, not
///   a normalization guess;
/// * a `locked` marker retains, exactly as Git's own prune does.
///
/// Every failure retains. Nothing here consults the run database.
fn prune_stranded_worktree_registration(registration: &ControllerScratchGitWorktree) -> bool {
    let worktree = Path::new(&registration.path);
    if worktree.exists() {
        return false;
    }
    let directory = Path::new(&registration.registration);
    if directory.join("locked").exists() {
        return false;
    }
    if registered_git_file(registration) != Some(worktree.join(".git")) {
        return false;
    }
    fs::remove_dir_all(directory).is_ok()
}

/// The `<worktree>/.git` path a registration directory currently names.
fn registered_git_file(registration: &ControllerScratchGitWorktree) -> Option<PathBuf> {
    fs::read_to_string(Path::new(&registration.registration).join("gitdir"))
        .ok()
        .map(|recorded| PathBuf::from(recorded.trim()))
}

/// Whether Git may still hold this worktree's registration. Git reuses freed
/// registration ids, so one that now names another worktree is not ours. A
/// registration that cannot be read counts as remaining.
fn worktree_registration_remains(registration: &ControllerScratchGitWorktree) -> bool {
    Path::new(&registration.registration)
        .try_exists()
        .unwrap_or(true)
        && registered_git_file(registration)
            .is_none_or(|git_file| git_file == Path::new(&registration.path).join(".git"))
}

/// Unregister every linked Git worktree inside a scratch lease using Git's own
/// lifecycle operation, before the lease's bytes are removed.
///
/// Removing the lease with `remove_dir_all` alone would delete a *registered*
/// worktree behind Git's back and leave
/// `<repo>/.git/worktrees/<id>` alive in a shared repository, inflating every
/// worktree inventory for months (Git only expires registrations during `gc`,
/// after `gc.worktreePruneExpire`).
///
/// `Some(reason)` means nothing was deleted and the lease is retained for
/// reporting. There is deliberately no fall-back to deleting the directory: a
/// retained lease is recoverable, a stranded registration in someone else's
/// repository is not.
///
/// `--force` is required rather than optional here: the recovery path
/// intentionally admits a workspace whose contents were bundled and verified
/// while still dirty. Every guard `--force` would skip has already been proved
/// by `cleanup_block_reason` with stronger evidence.
fn unregister_scratch_git_worktrees(path: &Path) -> Option<String> {
    for worktree in [path.to_path_buf(), path.join("workspace")] {
        let Some(registration) = linked_worktree_registration(&worktree) else {
            continue;
        };
        if git::run_git(
            Path::new(&registration.source_root),
            &["worktree", "remove", "--force", registration.path.as_str()],
            "git worktree remove",
        )
        .is_err()
        {
            return Some(format!(
                "linked Git worktree `{}` could not be unregistered from `{}`; retained so its registration is not stranded",
                registration.path, registration.source_root
            ));
        }
    }
    None
}

/// Proof that unregistering a linked worktree cannot destroy committed work.
///
/// `git worktree remove` deletes the worktree and its registration; it never
/// deletes objects. What it does remove is the worktree's detached HEAD as a
/// reachability root, so a commit only that HEAD referenced becomes unreachable
/// and eventually collectable. The work is therefore preserved exactly when
/// every commit reachable from the worktree's HEAD is already reachable from a
/// branch, a tag, or a remote-tracking ref in the owning repository — refs that
/// outlive the worktree.
///
/// This is strictly stronger than the `@{upstream}` test it replaces for this
/// shape. `@{upstream}..HEAD == 0` means the commits are reachable from a
/// remote-tracking ref, which `--remotes` already covers; it is never weaker.
/// Another attempt worktree's detached HEAD deliberately does not count as an
/// anchor — it is exactly as ephemeral as this one.
///
/// Every failure answers "not preserved".
fn attempt_worktree_commits_are_preserved(worktree: &Path, source_root: &Path) -> bool {
    let Ok(head) = git::run_git(worktree, &["rev-parse", "HEAD"], "git rev-parse HEAD") else {
        return false;
    };
    let head = head.trim().to_string();
    if head.is_empty() {
        return false;
    }
    git::run_git(
        source_root,
        &[
            "rev-list",
            "--count",
            head.as_str(),
            "--not",
            "--branches",
            "--tags",
            "--remotes",
        ],
        "git rev-list unanchored attempt commits",
    )
    .map(|count| count.trim() == "0")
    .unwrap_or(false)
}

#[cfg(test)]
pub(crate) fn abandon_attempt_for_test(allocation: &ControllerScratchAllocation) -> Result<()> {
    with_index_lock(&allocation.index_path, || {
        let mut index = read_index_at_unlocked(&allocation.index_path)?;
        let resource = index
            .resources
            .iter_mut()
            .find(|resource| resource.lease_id == allocation.lease_id)
            .expect("test allocation is registered");
        resource.owner_pid = u32::MAX;
        write_index_at_unlocked(&allocation.index_path, &index)
    })
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ControllerScratchIndex {
    #[serde(default = "schema")]
    schema: String,
    #[serde(default)]
    resources: Vec<ControllerScratchResource>,
}

#[derive(Debug, Serialize)]
pub struct ControllerScratchCleanupOutput {
    pub command: &'static str,
    pub mode: &'static str,
    /// Registered attempt Git worktrees still present on disk. Aggregate
    /// visibility for #10568: these inflate every repository's worktree
    /// inventory until their lease converges.
    pub registered_worktree_count: usize,
    /// Leases whose directory is already gone. Each may hold a Git registration
    /// stranded in a shared repository, which keeps its index row.
    pub stale_registration_count: usize,
    /// Stranded registrations removed by identity during this apply.
    pub stale_registrations_pruned: usize,
    pub candidate_count: usize,
    pub applied_count: usize,
    pub skipped_count: usize,
    /// Byte totals exclude resources whose size was unavailable within budget.
    pub estimated_bytes: u64,
    /// Measured inode estimates; unknown trees are excluded from the totals.
    pub estimated_inodes: u64,
    pub reclaimed_inodes: u64,
    pub unknown_reclaimed_inode_count: usize,
    pub unknown_candidate_size_count: usize,
    pub unknown_reclaimed_size_count: usize,
    /// Bytes that would be eligible under the DEFAULT lifecycle retention
    /// policy (i.e. with no `--older-than-days` override). Equal to
    /// `estimated_bytes` when no override is active; smaller when an override
    /// unlocks additional interrupted/orphaned scratch that is still inside its
    /// default retention window. Lets operators see exactly how much a
    /// pressure-reclaim override adds versus normal cleanup.
    pub default_policy_eligible_bytes: u64,
    /// Bytes eligible ONLY because of an explicit retention override
    /// (`estimated_bytes - default_policy_eligible_bytes`). Zero when no
    /// override is active.
    pub override_unlocked_bytes: u64,
    pub reclaimed_bytes: u64,
    /// Dependency and build trees inside retained workspaces. None of the
    /// counts or byte totals above include them.
    pub dependency_trees: DependencyTreeReport,
    /// Workspaces reclaimed only after durable candidate preservation.
    pub preserved_workspace_bytes: u64,
    /// Preserved workspaces whose recovery omitted untracked files over the
    /// preservation bound; each such entry lists what was left out.
    pub partially_preserved_workspace_count: usize,
    pub preserved_workspaces: Vec<serde_json::Value>,
    pub candidates: Vec<ControllerScratchCandidate>,
    pub candidate_detail: OutputTruncation,
    /// Reclaimable terminal-run recovery directories. They are inspected after
    /// the lease walk and are included in the counts and byte totals above.
    pub recovery_candidates: Vec<ControllerScratchRecovery>,
    pub recovery_candidate_detail: OutputTruncation,
    /// Recovery directories retention still holds.
    pub recovery_retained_count: usize,
    pub skipped: Vec<ControllerScratchSkipped>,
    pub skipped_detail: OutputTruncation,
    pub retention_reasons: Vec<ControllerScratchRetentionReason>,
    /// Sum of recorded size estimates only; excludes leases with unknown size.
    pub retained_bytes_by_reason: BTreeMap<String, u64>,
    /// Retained leases without a recorded size, grouped by reason. Unknown is
    /// not zero bytes and never triggers a filesystem walk.
    pub retained_unknown_bytes_count_by_reason: BTreeMap<String, usize>,
    pub has_more: bool,
    /// Counts and byte estimates describe this inspected page, not the whole store.
    pub inspected_count: usize,
    pub uninspected_resource_count: usize,
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
    pub drain_command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControllerScratchCandidate {
    pub path: String,
    pub run_id: String,
    pub task_id: String,
    pub size_bytes: Option<u64>,
    pub inodes: Option<u64>,
    pub owner_pid: u32,
    pub lease_id: String,
    pub reason: String,
    pub lifecycle_state: String,
    pub source_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ControllerScratchSkipped {
    pub path: String,
    pub run_id: Option<String>,
    pub owner_pid: Option<u32>,
    pub lifecycle_state: Option<String>,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_command: Option<String>,
}

/// Bounded retention inventory for operators investigating cleanup convergence.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ControllerScratchRetentionReason {
    pub reason: String,
    pub resource_count: usize,
    pub owners: Vec<ControllerScratchRetentionOwner>,
    pub additional_owner_count: usize,
    pub additional_owner_resource_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_reason_count: Option<usize>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ControllerScratchRetentionOwner {
    pub run_id: String,
    pub resource_count: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct ControllerScratchCleanupOptions {
    pub apply: bool,
    /// Reclaim candidates one pass may admit. Retained leases the walk passes
    /// to reach them do not count against it.
    pub limit: usize,
    /// Return all detail rows rather than the normal agent-facing response budget.
    pub full: bool,
    /// Optional override for interrupted/orphaned retention, in seconds,
    /// exposed by `--older-than-days`, which also overrides the released-lease age.
    /// This only affects time comparisons, never owner, run, finalization,
    /// or dirty/unpushed safety guards.
    pub retention_override_seconds: Option<i64>,
}

/// Read-only lifecycle inventory used by retained-storage reporting. Unlike
/// cleanup, this neither reconciles leases nor writes the scratch index.
#[derive(Debug, Serialize)]
pub struct ControllerScratchRetainedResource {
    pub path: String,
    pub run_id: String,
    pub task_id: String,
    pub owner_pid: u32,
    pub lifecycle_state: String,
    pub reason: String,
    pub liveness: String,
    pub age_seconds: Option<u64>,
    pub size_bytes: Option<u64>,
}

pub fn retained_storage_inventory() -> Result<Vec<ControllerScratchRetainedResource>> {
    let index_path = index_path()?;
    with_index_lock(&index_path, || {
        let index = read_index_unlocked()?;
        let now = chrono::Utc::now();
        let mut resources = Vec::new();
        let mut sizing = ScratchSizing::new(None);
        for resource in index.resources {
            let path = PathBuf::from(&resource.path);
            if !path.exists() {
                continue;
            }
            let (reason, liveness) = if !resource.reconstructable {
                (
                    "resource is not explicitly reconstructable",
                    "unknown/unmanaged",
                )
            } else if homeboy_engine_primitives::command::process_is_running(resource.owner_pid) {
                ("owner process is still running", "active")
            } else if resource.finalized_at.is_none() {
                ("resource has not been finalized by its owning run", "stale")
            } else if resource.lifecycle_state == "released" {
                ("released resource is awaiting guarded cleanup", "terminal")
            } else {
                (
                    "resource is awaiting lifecycle retention cleanup",
                    "terminal",
                )
            };
            let age_seconds = chrono::DateTime::parse_from_rfc3339(&resource.created_at)
                .ok()
                .map(|created| {
                    now.signed_duration_since(created.with_timezone(&chrono::Utc))
                        .num_seconds()
                        .max(0) as u64
                });
            resources.push(ControllerScratchRetainedResource {
                path: resource.path,
                run_id: resource.run_id,
                task_id: resource.task_id,
                owner_pid: resource.owner_pid,
                lifecycle_state: resource.lifecycle_state,
                reason: reason.to_string(),
                liveness: liveness.to_string(),
                age_seconds,
                size_bytes: resource.size_bytes.or_else(|| sizing.measure(&path)),
            });
        }
        Ok(resources)
    })
}

/// Artifact-root subtree of terminal workspace recoveries, one directory per
/// run. Run finalization writes it and this module owns its retention.
const RECOVERY_DIR: &str = "controller-scratch-recovery";

/// Where one lease's recovery artifacts are written.
fn lease_recovery_dir(resource: &ControllerScratchResource, artifact_root: &Path) -> PathBuf {
    artifact_root
        .join(RECOVERY_DIR)
        .join(paths::sanitize_path_segment(&resource.run_id))
        .join(paths::sanitize_path_segment(&resource.lease_id))
}

/// One run's recovery directory and what retention decides for it.
#[derive(Debug, Clone, Serialize)]
pub struct ControllerScratchRecovery {
    pub path: String,
    pub run_id: String,
    pub state: ControllerScratchRecoveryState,
    pub age_seconds: u64,
    pub size_bytes: Option<u64>,
    pub inodes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerScratchRecoveryState {
    /// Terminal, no lease of the run left on disk, and past retention.
    Reclaimable,
    RunActive,
    /// A lease of the run still exists, and its recovery may be what lets
    /// that lease converge.
    LeaseOnDisk,
    WithinRetention,
}

impl ControllerScratchRecoveryState {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Reclaimable => "terminal run recovery past its retention window",
            Self::RunActive => "owning run is still active",
            Self::LeaseOnDisk => "a scratch lease of the owning run is still on disk",
            Self::WithinRetention => "recovery retention has not expired",
        }
    }

    pub fn liveness(self) -> &'static str {
        match self {
            Self::Reclaimable => "reclaimable",
            Self::RunActive => "active",
            Self::LeaseOnDisk => "lifecycle_pinned",
            Self::WithinRetention => "terminal",
        }
    }
}

/// Where recoveries live and how long a terminal run keeps them.
struct RecoveryRetention {
    artifact_root: PathBuf,
    min_age: std::time::Duration,
    released_min_age: std::time::Duration,
    trees: dependency_trees::TreeOutcome,
}

impl RecoveryRetention {
    fn configured() -> Result<Self> {
        let policy = homeboy_core::cleanup::resolve_cleanup_policy(
            homeboy_core::cleanup::CleanupPolicyOverrides::default(),
        )?;
        Ok(Self {
            artifact_root: paths::artifact_root()?,
            min_age: policy.controller_scratch_recovery_min_age(),
            released_min_age: policy.controller_scratch_recovery_min_age(),
            trees: Default::default(),
        })
    }
}

/// Read-only recovery inventory for retained-storage reporting.
pub fn recovery_retained_storage_inventory() -> Result<Vec<ControllerScratchRecovery>> {
    let index_path = index_path()?;
    let observation = ObservationStore::open_initialized()?;
    let retention = RecoveryRetention::configured()?;
    with_index_lock(&index_path, || {
        recovery_inventory(
            &retention,
            &read_index_at_unlocked(&index_path)?,
            &observation,
            std::time::SystemTime::now(),
        )
    })
}

/// Classify every run directory under the recovery root. A directory is
/// reclaimable once its run is terminal, none of the run's leases remain on
/// disk, and its newest recovery is older than the retention window. The run
/// directory's mtime advances whenever a lease recovery is added to it.
fn recovery_inventory(
    retention: &RecoveryRetention,
    index: &ControllerScratchIndex,
    observation: &ObservationStore,
    now: std::time::SystemTime,
) -> Result<Vec<ControllerScratchRecovery>> {
    Ok(recovery_inventory_page(
        retention,
        index,
        observation,
        now,
        None,
        usize::MAX,
        None,
        &mut ScratchSizing::new(None),
    )?
    .0)
}

/// Walk recovery evidence only as far as this page can report. Recursive sizing
/// belongs inside this walk, never in an eager whole-store inventory.
fn recovery_inventory_page(
    retention: &RecoveryRetention,
    index: &ControllerScratchIndex,
    observation: &ObservationStore,
    now: std::time::SystemTime,
    cursor: Option<&str>,
    limit: usize,
    deadline: Option<Instant>,
    sizing: &mut ScratchSizing,
) -> Result<(Vec<ControllerScratchRecovery>, Option<String>)> {
    let root = retention.artifact_root.join(RECOVERY_DIR);
    let listing = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), None))
        }
        Err(error) => {
            return Err(Error::internal_io(
                error.to_string(),
                Some(format!("read {}", root.display())),
            ))
        }
    };
    let mut entries = Vec::new();
    for entry in listing {
        match entry {
            Ok(entry) => entries.push(entry),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(Error::from_io_error(
                    &error,
                    Some(format!("read {}", root.display())),
                ));
            }
        }
    }
    entries.sort_by_key(|entry| entry.file_name());
    // Sanitizing every lease id for every recovery made evidence collection
    // quadratic in the store size. Build the ownership lookup once per page.
    let mut leases_by_directory: BTreeMap<String, Vec<&ControllerScratchResource>> =
        BTreeMap::new();
    for resource in &index.resources {
        leases_by_directory
            .entry(paths::sanitize_path_segment(&resource.run_id))
            .or_default()
            .push(resource);
    }
    let mut recoveries = Vec::new();
    let mut last = cursor.unwrap_or("").to_string();
    let mut inspected = 0;
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if cursor.is_some_and(|cursor| name.as_str() <= cursor) {
            continue;
        }
        if recoveries.len() >= limit
            || (inspected > 0 && deadline.is_some_and(|end| Instant::now() >= end))
        {
            return Ok((recoveries, Some(last)));
        }
        inspected += 1;
        last = name;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(Error::from_io_error(
                    &error,
                    Some(format!("stat {}", path.display())),
                ));
            }
        };
        if !metadata.is_dir() {
            continue;
        }
        let modified = metadata.modified().map_err(|error| {
            Error::internal_io(error.to_string(), Some(format!("stat {}", path.display())))
        })?;
        // Directories are named by the sanitized run id; the index holds the
        // exact run ids that map to each one.
        let directory = entry.file_name().to_string_lossy().into_owned();
        let leases = leases_by_directory
            .get(&directory)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut run_ids: Vec<&str> = leases
            .iter()
            .map(|resource| resource.run_id.as_str())
            .collect();
        run_ids.sort_unstable();
        run_ids.dedup();
        if run_ids.is_empty() {
            run_ids.push(&directory);
        }
        let mut run_active = false;
        for run_id in &run_ids {
            run_active |= observation
                .get_run(run_id)?
                .is_some_and(|run| matches!(run.status.as_str(), "queued" | "running"));
        }
        let age = now.duration_since(modified).unwrap_or_default();
        let state = if run_active {
            ControllerScratchRecoveryState::RunActive
        } else if leases
            .iter()
            .any(|resource| Path::new(&resource.path).exists())
        {
            ControllerScratchRecoveryState::LeaseOnDisk
        } else if age < retention.min_age {
            ControllerScratchRecoveryState::WithinRetention
        } else {
            ControllerScratchRecoveryState::Reclaimable
        };
        let measurement = sizing.measure_tree(&path);
        recoveries.push(ControllerScratchRecovery {
            size_bytes: measurement.map(|(bytes, _)| bytes),
            inodes: measurement.map(|(_, inodes)| inodes),
            path: path.display().to_string(),
            run_id: run_ids[0].to_string(),
            state,
            age_seconds: age.as_secs(),
        });
    }
    recoveries.sort_by(|left, right| left.path.cmp(&right.path));
    Ok((recoveries, None))
}

pub(crate) fn register_outcome_resources_at(
    data_root: &Path,
    run_id: &str,
    outcomes: &[AgentTaskOutcome],
) -> Result<()> {
    register_outcome_resources_at_index(
        data_root.join("controller-scratch/resources.json"),
        run_id,
        outcomes,
    )
}

fn register_outcome_resources_at_index(
    index_path: PathBuf,
    run_id: &str,
    outcomes: &[AgentTaskOutcome],
) -> Result<()> {
    with_index_lock(&index_path, || {
        register_outcome_resources_unlocked(&index_path, run_id, outcomes)
    })
}

fn register_outcome_resources_unlocked(
    index_path: &Path,
    run_id: &str,
    outcomes: &[AgentTaskOutcome],
) -> Result<()> {
    let mut index = read_index_at_unlocked(index_path)?;
    let mut changed = false;
    for outcome in outcomes {
        let values = outcome
            .metadata
            .get("controller_scratch")
            .map(|value| {
                value
                    .as_array()
                    .cloned()
                    .unwrap_or_else(|| vec![value.clone()])
            })
            .unwrap_or_default();
        for value in values {
            let Some(path) = value.get("path").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let path = PathBuf::from(path).canonicalize().map_err(|error| {
                Error::validation_invalid_argument(
                    "controller_scratch.path",
                    error.to_string(),
                    Some(path.to_string()),
                    None,
                )
            })?;
            let root = value
                .get("root_bound")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| path.parent().unwrap_or(&path).to_path_buf())
                .canonicalize()
                .map_err(|error| {
                    Error::validation_invalid_argument(
                        "controller_scratch.root_bound",
                        error.to_string(),
                        None,
                        None,
                    )
                })?;
            if path == root || !path.starts_with(&root) {
                return Err(Error::validation_invalid_argument(
                    "controller_scratch.path",
                    "scratch path must be contained by its declared root",
                    Some(path.display().to_string()),
                    None,
                ));
            }
            let resource = ControllerScratchResource {
                path: path.display().to_string(),
                run_id: run_id.to_string(),
                plan_id: String::new(),
                task_id: outcome.task_id.clone(),
                attempt: 0,
                root_bound: root.display().to_string(),
                owner_pid: std::process::id(),
                lifecycle_state: "provider_registered".to_string(),
                // Provider resources arrive after their materialization, so
                // assign their lease while adopting them into our index.
                lease_id: uuid::Uuid::new_v4().to_string(),
                size_bytes: value.get("size_bytes").and_then(serde_json::Value::as_u64),
                reconstructable: value
                    .get("reconstructable")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                ephemeral: value
                    .get("ephemeral")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                source_ref: value
                    .get("source_ref")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                created_at: chrono::Utc::now().to_rfc3339(),
                finalized_at: None,
                terminal_reason: None,
                terminal_evidence: None,
                interrupted_at: None,
                git_worktree: None,
                dependency_trees: None,
                base_sha: None,
            };
            index
                .resources
                .retain(|existing| existing.path != resource.path);
            index.resources.push(resource);
            changed = true;
        }
    }
    if changed {
        write_index_at_unlocked(index_path, &index)?;
    }
    Ok(())
}

/// Marks all resources owned by a terminal run as finalized, including failed
/// and cancelled exits, so retention starts regardless of task outcome.
pub fn finalize_run(run_id: &str) -> Result<()> {
    finalize_run_at_index(index_path()?, paths::artifact_root, run_id)
}

#[cfg(test)]
pub(crate) fn finalize_run_at(data_root: &Path, run_id: &str) -> Result<()> {
    finalize_run_at_index(
        data_root.join("controller-scratch/resources.json"),
        paths::artifact_root,
        run_id,
    )
}

pub(crate) fn finalize_run_at_explicit_roots(
    data_root: &Path,
    artifact_root: &Path,
    run_id: &str,
) -> Result<()> {
    finalize_run_at_index(
        data_root.join("controller-scratch/resources.json"),
        || Ok(artifact_root.to_path_buf()),
        run_id,
    )
}

#[cfg(test)]
fn finalize_run_at_roots(index_path: PathBuf, artifact_root: PathBuf, run_id: &str) -> Result<()> {
    finalize_run_at_index(index_path, || Ok(artifact_root.clone()), run_id)
}

fn finalize_run_at_index(
    index_path: PathBuf,
    artifact_root: impl Fn() -> Result<PathBuf>,
    run_id: &str,
) -> Result<()> {
    with_index_lock(&index_path, || {
        finalize_run_unlocked(&index_path, &artifact_root, run_id)
    })
}

fn finalize_run_unlocked(
    index_path: &Path,
    artifact_root: &impl Fn() -> Result<PathBuf>,
    run_id: &str,
) -> Result<()> {
    let mut index = read_index_at_unlocked(index_path)?;
    let now = chrono::Utc::now().to_rfc3339();
    let mut changed = false;
    for resource in &mut index.resources {
        if resource.run_id == run_id {
            if resource.finalized_at.is_none() {
                resource.finalized_at = Some(now.clone());
                changed = true;
            }
            let has_recovery_evidence = recovery_evidence_is_current(resource);
            let stale_dirty_workspace = !resource.ephemeral
                && git_safety_path(resource, Path::new(&resource.path))
                    .is_some_and(|workspace| git_dirty_or_unpushed(&workspace));
            let needs_recovery = !has_recovery_evidence
                && (matches!(
                    resource.lifecycle_state.as_str(),
                    "active" | "provider_registered"
                ) || resource.lifecycle_state == "interrupted"
                    || stale_dirty_workspace);
            if needs_recovery {
                let workspace_recovery =
                    recover_authoritative_workspace(resource, &artifact_root()?);
                resource.lifecycle_state = "interrupted".to_string();
                resource.interrupted_at = Some(now.clone());
                resource.terminal_reason = Some("owning_run_terminalized".to_string());
                resource.terminal_evidence = Some(serde_json::json!({
                    "run_id": run_id,
                    "retention": INTERRUPTED_RETENTION,
                    "workspace_recovery": workspace_recovery,
                }));
                changed = true;
            }
        }
    }
    if changed {
        write_index_at_unlocked(index_path, &index)?;
    }
    Ok(())
}

/// One bounded cleanup pass.
///
/// `options.limit` bounds the reclaim candidates a pass admits, not the
/// retained leases it walks past to find them; `deadline` bounds that walk.
/// When the deadline is spent the pass stops at a resource boundary and
/// reports `has_more` with a resumable cursor.
///
/// An apply pass first drops converged rows from the index, whatever the walk
/// position (see [`resource_converged`]).
pub fn cleanup(
    options: ControllerScratchCleanupOptions,
    cursor: Option<&str>,
    deadline: Option<Instant>,
) -> Result<ControllerScratchCleanupOutput> {
    let index_path = index_path()?;
    let observation = ObservationStore::open_initialized()?;
    let mut recovery = RecoveryRetention::configured()?;
    with_cleanup_lock(&index_path, options.apply, deadline, || {
        let pressure = dependency_trees::prepare(&index_path, &mut recovery)?;
        let saved = (cursor.is_none() && options.apply)
            .then(|| read_walk_position(&index_path))
            .flatten();
        let this_cursor = cursor.or(saved.as_deref());
        let tree_cursor = this_cursor.and_then(|value| value.strip_prefix(TREE_CURSOR_PREFIX));
        let mut output = cleanup_walk(
            &index_path,
            &observation,
            &recovery,
            options,
            cursor,
            deadline,
            WorkspaceUseSource::default(),
        )?;
        if output.has_more {
            output.dependency_trees.recovery_window = pressure;
        } else {
            let (report, continuation) = dependency_trees::reclaim(
                &index_path,
                &observation,
                &recovery,
                options,
                deadline,
                pressure,
                tree_cursor,
            )?;
            output.dependency_trees = report;
            if let Some(continuation) = continuation {
                let next = format!("{TREE_CURSOR_PREFIX}{continuation}");
                output.has_more = true;
                output.next_command = Some(cleanup_page_command(options, Some(&next)));
                output.next_cursor = Some(next);
            }
            if options.apply && cursor.is_none() {
                unless_full(
                    &index_path,
                    write_walk_position(&index_path, output.next_cursor.as_deref()),
                )?;
            }
        }
        Ok(output)
    })
}

#[cfg(test)]
fn cleanup_at_index(
    index_path: &Path,
    observation: &ObservationStore,
    recovery: &RecoveryRetention,
    options: ControllerScratchCleanupOptions,
    cursor: Option<&str>,
    deadline: Option<Instant>,
) -> Result<ControllerScratchCleanupOutput> {
    // The fixture owns its scratch and recovery roots; read Cook ownership
    // from the same isolated data root, not the gate runner's environment.
    let data_root = index_path.parent().and_then(Path::parent).unwrap();
    let read = || {
        WorkspaceUses::read_in_store(Ok(
            crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(
                data_root.to_path_buf(),
            ),
        ))
    };
    with_cleanup_lock(index_path, options.apply, deadline, || {
        cleanup_walk(
            index_path,
            observation,
            recovery,
            options,
            cursor,
            deadline,
            WorkspaceUseSource {
                read: &read,
                now: &Instant::now,
            },
        )
    })
}

fn with_cleanup_lock<T>(
    index_path: &Path,
    apply: bool,
    deadline: Option<Instant>,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    // Serialize destructive passes and their shared cursor, not allocations.
    if apply {
        let root = index_path.parent().expect("scratch index parent");
        fs::create_dir_all(root)?;
        // Lock the existing directory: no additional inode is needed at ENOSPC.
        let file = File::open(root)?;
        let _guard = if let Some(deadline) = deadline {
            use fs4::fs_std::FileExt;
            while !file.try_lock_exclusive()? {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(Error::cleanup_category_locked("controller scratch cleanup"));
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(25)));
            }
            ControllerScratchIndexLock { file }
        } else {
            ControllerScratchIndexLock::lock(file)?
        };
        operation()
    } else {
        operation()
    }
}

struct WorkspaceUseSource<'a> {
    read: &'a dyn Fn() -> WorkspaceUses,
    now: &'a dyn Fn() -> Instant,
}

impl Default for WorkspaceUseSource<'_> {
    fn default() -> Self {
        Self {
            read: &WorkspaceUses::read,
            now: &Instant::now,
        }
    }
}

fn cleanup_walk(
    index_path: &Path,
    observation: &ObservationStore,
    recovery: &RecoveryRetention,
    options: ControllerScratchCleanupOptions,
    cursor: Option<&str>,
    deadline: Option<Instant>,
    workspace_use: WorkspaceUseSource<'_>,
) -> Result<ControllerScratchCleanupOutput> {
    if options.limit == 0 {
        return Err(Error::validation_invalid_argument(
            "controller_scratch.limit",
            "inspection limit must be positive",
            None,
            None,
        ));
    }
    let mut index = if options.apply {
        with_index_lock(index_path, || {
            let mut index = read_index_at_unlocked(index_path)?;
            let now = chrono::Utc::now();
            let mut changed = false;
            index.resources.retain_mut(|resource| {
                if resource_converged(resource, recovery, now) {
                    changed = true;
                    return false;
                }
                if matches!(Path::new(&resource.path).try_exists(), Ok(false)) {
                    changed |= compact_missing_resource(resource);
                } else if let Some(state) = &mut resource.dependency_trees {
                    changed |= state.discard_finished_inspection(Path::new(&resource.path));
                }
                true
            });
            if changed {
                unless_full(index_path, write_index_at_unlocked(index_path, &index))?;
            }
            Ok(index)
        })?
    } else {
        read_index_at_unlocked(index_path)?
    };
    // Cursorless apply resumes either phase; dry runs and explicit cursors
    // never alter the saved walk position.
    let resumes_walk = cursor.is_none() && options.apply;
    let mut saved_position = resumes_walk
        .then(|| read_walk_position(index_path))
        .flatten();
    let resumed_cursor = saved_position.clone();
    let cursor = cursor.or(resumed_cursor.as_deref());
    let recovery_cursor = cursor.and_then(|value| value.strip_prefix(RECOVERY_CURSOR_PREFIX));
    let tree_phase = cursor.is_some_and(|value| value.starts_with(TREE_CURSOR_PREFIX));
    let lease_cursor = cursor
        .filter(|cursor| *cursor != LEASE_START_CURSOR && recovery_cursor.is_none() && !tree_phase)
        .map(|cursor| {
            LeasePosition::parse(cursor).ok_or_else(|| {
                Error::validation_invalid_argument(
                    "controller_scratch.cursor",
                    "expected a controller-scratch continuation cursor",
                    Some(cursor.to_string()),
                    None,
                )
            })
        })
        .transpose()?;
    // Enumerate identity only before walking. Filesystem walks, Git probes and
    // lifecycle lookups happen only for resources the walk reaches. The cursor
    // is a place in creation order, so it outlives the row it was taken from.
    let mut ordered: Vec<_> = index
        .resources
        .iter()
        .enumerate()
        .map(|(position, resource)| (LeasePosition::of(resource), position))
        .collect();
    if recovery_cursor.is_some() || tree_phase {
        ordered.clear();
    } else if let Some(resume) = &lease_cursor {
        ordered.retain(|(lease, _)| lease > resume);
    }
    ordered.sort();
    // Only durably registered resources are cleanup candidates. In particular,
    // do not infer ownership by scanning a shared system temporary directory.
    let mut skipped = Vec::new();
    let mut skipped_bytes = 0;
    // Complete, lightweight (reason, run_id) record of every skipped resource,
    // used to compute an accurate `skipped_count` and `retention_reasons`
    // summary even when the materialized `skipped` rows are capped.
    let mut all_skips: Vec<(String, Option<String>)> = Vec::new();
    let mut applied_count = 0;
    let mut reclaimed_bytes = 0;
    let mut reclaimed_inodes = 0;
    let mut unknown_reclaimed_inode_count = 0;
    // Bytes among the eligible set that would also clear the DEFAULT retention
    // window (no override). Used to report override-unlocked bytes separately.
    let mut default_policy_eligible_bytes: u64 = 0;
    let now = chrono::Utc::now();
    let mut eligible = Vec::new();
    let mut orphaned_candidates = std::collections::HashSet::new();
    // Leases whose bytes are already gone but whose Git registration is not.
    // Nothing else in this function can see them: the loop below skips a
    // missing path entirely, so a registration deleted behind Git stayed
    // stranded in its source repository indefinitely (#10568).
    let mut stranded: Vec<usize> = Vec::new();
    let mut registered_worktree_count = 0;
    // Retained leases do not consume candidate slots. The deadline bounds
    // inspection; the saved cursor advances even on a page with no candidates.
    let mut retained_bytes_by_reason = BTreeMap::new();
    let mut retained_unknown_bytes_count_by_reason = BTreeMap::new();
    let mut preserved_workspaces = Vec::new();
    let mut preserved_workspace_bytes = 0;
    let mut partially_preserved_workspace_count = 0;
    let mut inspected_count = 0;
    // Removal of admitted candidates shares the deadline. The walk takes at
    // most half of it so an apply pass leaves time to remove what it admitted
    // and to persist that, instead of being reaped by its supervisor first.
    let walk_deadline = deadline.map(|end| {
        let now = Instant::now();
        now + end.saturating_duration_since(now) / 2
    });
    let mut sizing = ScratchSizing::new(walk_deadline);
    let mut last_checkpoint = Instant::now();
    let mut workspace_uses = None;
    for (lease, position) in &ordered {
        let position = *position;
        if eligible.len() >= options.limit
            || (inspected_count > 0
                && walk_deadline.is_some_and(|deadline| Instant::now() >= deadline))
        {
            break;
        }
        inspected_count += 1;
        let resource = &index.resources[position];
        let path = PathBuf::from(&resource.path);
        if !path.exists() {
            // Only a finalized lease is a converged one. An unfinalized row
            // whose directory is missing may still belong to a dispatch that
            // has not materialized its scratch yet.
            if resource.finalized_at.is_some() && resource.git_worktree.is_some() {
                stranded.push(position);
            }
            continue;
        }
        // A lease can outlive its worktree — an operator or a partial cleanup
        // can remove `<lease>/workspace` on its own — so registration liveness
        // is asked of the worktree path, not of the lease.
        if let Some(registration) = resource.git_worktree.as_ref() {
            if Path::new(&registration.path).exists() {
                registered_worktree_count += 1;
            } else if resource.finalized_at.is_some() {
                stranded.push(position);
            }
        }
        let orphaned = orphaned_worktree::workspace(resource).is_some();
        let retry_recovery = !orphaned
            && !resource.ephemeral
            && cleanup_lifecycle_block_reason(
                observation,
                resource,
                &path,
                now,
                options.retention_override_seconds,
                recovery.released_min_age_for(resource),
            )?
            .is_none()
            && (resource.git_worktree.is_none() || git_safety_path(resource, &path).is_some())
            && terminal_recovery_inputs_established(resource, &path)
            && !recovery_evidence_is_current(resource);
        let mut unrecorded_recovery = None;
        if retry_recovery && options.apply {
            let resource = &mut index.resources[position];
            // Recovery and terminal finalization write to the same artifact paths.
            // Serialize those writes and commit the evidence before any deletion.
            let recorded = with_index_lock(index_path, || {
                let mut current = read_index_at_unlocked(index_path)?;
                let Some(row) = current.resources.iter_mut().find(|row| *row == resource) else {
                    return Ok(false);
                };
                let evidence = recover_authoritative_workspace(row, &recovery.artifact_root);
                let recorded = &mut row
                    .terminal_evidence
                    .get_or_insert_with(|| serde_json::json!({}))["workspace_recovery"];
                if *recorded != evidence {
                    *recorded = evidence;
                    resource
                        .terminal_evidence
                        .clone_from(&row.terminal_evidence);
                    write_index_at_unlocked(index_path, &current)?;
                }
                Ok(true)
            });
            match recorded {
                Ok(true) => {}
                Ok(false) => unrecorded_recovery = Some(REMOVAL_RACE_REASON.to_string()),
                Err(error) if error.is_storage_exhausted() => {
                    unrecorded_recovery = Some(format!(
                        "workspace recovery could not be recorded before removal: {}",
                        error.message
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        let resource = &index.resources[position];
        let recovery_pending = retry_recovery
            && !options.apply
            && git_safety_path(resource, &path).is_some_and(|workspace| {
                git::run_git(&workspace, &["ls-files", "--stage"], "git ls-files --stage")
                    .is_ok_and(|staged| !staged.lines().any(|line| line.starts_with("160000 ")))
            });
        let mut early_reclaim = false;
        let reason = if orphaned {
            // This worktree cannot be compared to Git or recovered again.
            // Only complete, verified artifacts can shorten its window.
            let guard = cleanup_lifecycle_block_reason(
                observation,
                resource,
                &path,
                now,
                Some(0),
                Duration::ZERO,
            )?
            .or_else(|| {
                workspace_uses
                    .get_or_insert_with(workspace_use.read)
                    .block_reason(resource)
                    .map(str::to_string)
            });
            if guard.is_some() {
                guard
            } else {
                let retention = cleanup_lifecycle_block_reason(
                    observation,
                    resource,
                    &path,
                    now,
                    options.retention_override_seconds,
                    recovery.released_min_age_for(resource),
                )?;
                early_reclaim = retention.is_some() && complete_recovery_artifacts(resource);
                if early_reclaim {
                    None
                } else {
                    retention
                }
            }
        } else if unrecorded_recovery.is_some() {
            unrecorded_recovery
        } else if recovery_pending {
            None
        } else {
            cleanup_block_reason_with_observation(
                observation,
                resource,
                &path,
                now,
                options.retention_override_seconds,
                recovery.released_min_age_for(resource),
            )?
        };
        let reason = reason.or_else(|| {
            workspace_uses
                .get_or_insert_with(workspace_use.read)
                .block_reason(resource)
                .map(str::to_string)
        });
        if let Some(reason) = reason {
            record_retained_size(
                &mut retained_bytes_by_reason,
                &mut retained_unknown_bytes_count_by_reason,
                &reason,
                resource.size_bytes,
            );
            // Keep every row for an explicit `--full` inspection. The default
            // response admits rows directly to its item/byte budget so a large
            // retained index is not materialized before it is truncated.
            all_skips.push((
                retention_reason_key(&reason).to_string(),
                Some(resource.run_id.clone()),
            ));
            append_skipped_detail(
                &mut skipped,
                &mut skipped_bytes,
                options,
                ControllerScratchSkipped {
                    path: resource.path.clone(),
                    run_id: Some(resource.run_id.clone()),
                    owner_pid: Some(resource.owner_pid),
                    lifecycle_state: Some(resource.lifecycle_state.clone()),
                    recovery_command: scratch_recovery_command(resource),
                    reason,
                },
            )?;
            // Save a walked prefix even if a subsequent Git probe overruns
            // the supervisor deadline. Never advance past an admitted lease
            // until the mutation phase has settled it.
            if resumes_walk && eligible.is_empty() && last_checkpoint.elapsed().as_secs() >= 1 {
                saved_position = Some(lease.cursor());
                unless_full(
                    index_path,
                    write_walk_position(index_path, saved_position.as_deref()),
                )?;
                last_checkpoint = Instant::now();
            }
            continue;
        }
        let measured = sizing.measure_tree(&path);
        let size_bytes = resource.size_bytes.or(measured.map(|(bytes, _)| bytes));
        let inodes = measured.map(|(_, inodes)| inodes);
        // Would this candidate also be eligible under the DEFAULT policy (no
        // override)? The override only relaxes the retention time window, and
        // every other guard has already passed, so default-eligibility reduces
        // to the default retention window still being expired.
        let owning_run = observation.get_run(&resource.run_id)?;
        if early_reclaim
            || resource_retention_window_expired(
                resource,
                owning_run.as_ref(),
                &path,
                now,
                recovery.released_min_age_for(resource),
            )
        {
            default_policy_eligible_bytes += size_bytes.unwrap_or(0);
        }
        if orphaned {
            orphaned_candidates.insert(resource.lease_id.clone());
        }
        eligible.push(ControllerScratchCandidate {
            path: resource.path.clone(),
            run_id: resource.run_id.clone(),
            task_id: resource.task_id.clone(),
            size_bytes,
            inodes,
            owner_pid: resource.owner_pid,
            lease_id: resource.lease_id.clone(),
            reason: if early_reclaim {
                ORPHANED_WORKTREE_REASON.to_string()
            } else if recovery_pending {
                "recovery will be re-evaluated on apply".to_string()
            } else if resource.lifecycle_state == "interrupted"
                && !homeboy_engine_primitives::command::process_is_running(resource.owner_pid)
                && recovery_evidence_is_current(resource)
            {
                "interrupted_owner_dead".to_string()
            } else {
                resource.terminal_reason.clone().unwrap_or_default()
            },
            lifecycle_state: resource.lifecycle_state.clone(),
            source_ref: resource.source_ref.clone(),
        });
    }
    let uninspected_resource_count = ordered.len().saturating_sub(inspected_count);
    let mut next_cursor =
        (uninspected_resource_count > 0).then(|| ordered[inspected_count - 1].0.cursor());
    let stale_registration_count = stranded.len();
    let mut stale_registrations_pruned = 0;
    if options.apply {
        for position in stranded {
            let resource = &mut index.resources[position];
            let Some(registration) = resource.git_worktree.as_ref() else {
                continue;
            };
            if prune_stranded_worktree_registration(registration) {
                // Clearing the record stops re-reporting a registration that is
                // gone and lets the row converge.
                let original = resource.clone();
                resource.git_worktree = None;
                update_resource(index_path, &original, resource)?;
                stale_registrations_pruned += 1;
            }
        }
    }
    let candidate_count = eligible.len();
    let estimated_bytes: u64 = eligible
        .iter()
        .filter_map(|candidate| candidate.size_bytes)
        .sum();
    let mut estimated_inodes: u64 = eligible.iter().filter_map(|row| row.inodes).sum();
    let mut unknown_candidate_size_count = eligible
        .iter()
        .filter(|candidate| candidate.size_bytes.is_none())
        .count();
    let mut unknown_reclaimed_size_count = 0;
    let mut has_more = uninspected_resource_count > 0;
    let mutation_candidate_count = candidate_count;
    let mutation_candidates = eligible;
    let mut removed = Vec::new();
    let mut removal_error = None;
    // Never reuse the eligibility walk's observation at the removal boundary.
    let mut removal_workspace_uses: Option<(Instant, WorkspaceUses)> = None;
    let resume_before = |candidate: &ControllerScratchCandidate| {
        let digest = sha256(candidate.path.as_bytes());
        ordered
            .iter()
            .position(|(lease, _)| lease.digest == digest)
            .and_then(|position| position.checked_sub(1))
            .map(|position| ordered[position].0.cursor())
            .or_else(|| cursor.map(str::to_string))
            .or_else(|| Some(LEASE_START_CURSOR.to_string()))
    };
    for (attempted, candidate) in mutation_candidates.iter().enumerate() {
        // Like the walk, always make progress: the first admitted candidate
        // is removed even when the budget is already spent.
        if options.apply && attempted > 0 && deadline.is_some_and(|end| Instant::now() >= end) {
            // Resume just before the first unremoved candidate so the next
            // pass revisits it rather than walking past it. The walk began
            // after `cursor`, which is therefore the fallback.
            next_cursor = resume_before(candidate);
            has_more = true;
            break;
        }
        if options.apply {
            let released_min_age = index
                .resources
                .iter()
                .find(|resource| resource.lease_id == candidate.lease_id)
                .map_or(recovery.released_min_age, |resource| {
                    recovery.released_min_age_for(resource)
                });
            // Refresh the selected row before repeating the deletion proof.
            let current = read_index_at_unlocked(index_path)?;
            if removal_workspace_uses
                .as_ref()
                .is_none_or(|(completed, _)| {
                    (workspace_use.now)().duration_since(*completed) > Duration::from_secs(1)
                })
            {
                let uses = (workspace_use.read)();
                removal_workspace_uses = Some(((workspace_use.now)(), uses));
            }
            let (_, uses) = removal_workspace_uses
                .as_ref()
                .expect("removal observation");
            let removal = remove_candidate_from_index(
                &current,
                observation,
                uses,
                candidate,
                now,
                options.retention_override_seconds,
                released_min_age,
                deadline,
                orphaned_candidates
                    .contains(&candidate.lease_id)
                    .then_some((index_path, workspace_use.read)),
            );
            match removal {
                Ok(ScratchRemoval::Paused) => {
                    next_cursor = resume_before(candidate);
                    has_more = true;
                    break;
                }
                Err(error) => {
                    removal_error = Some(error);
                    break;
                }
                Ok(ScratchRemoval::Removed) => {
                    removed.push(candidate);
                    applied_count += 1;
                    unknown_reclaimed_size_count += usize::from(candidate.size_bytes.is_none());
                    let bytes = candidate.size_bytes.unwrap_or(0);
                    reclaimed_bytes += bytes;
                    reclaimed_inodes += candidate.inodes.unwrap_or(0);
                    unknown_reclaimed_inode_count += usize::from(candidate.inodes.is_none());
                    if let Some(recovery) = index
                        .resources
                        .iter()
                        .find(|resource| resource.lease_id == candidate.lease_id)
                        .and_then(|resource| resource.terminal_evidence.as_ref())
                        .and_then(|evidence| evidence.get("workspace_recovery"))
                        .filter(|recovery| recovery["state"] == "recovered")
                    {
                        preserved_workspace_bytes += bytes;
                        let partial = recovery["partial"] == true;
                        if partial {
                            partially_preserved_workspace_count += 1;
                        }
                        preserved_workspaces.push(serde_json::json!({
                            "run_id": candidate.run_id,
                            "reclaimed_bytes": candidate.size_bytes,
                            "partial": partial,
                            "omitted_untracked_bytes": recovery
                                .pointer("/omitted_untracked/bytes")
                                .and_then(serde_json::Value::as_u64)
                                .unwrap_or(0),
                            "recovery": recovery,
                        }));
                    }
                }
                Ok(ScratchRemoval::Skipped(reason)) => {
                    record_retained_size(
                        &mut retained_bytes_by_reason,
                        &mut retained_unknown_bytes_count_by_reason,
                        &reason,
                        candidate.size_bytes,
                    );
                    all_skips.push((
                        retention_reason_key(&reason).to_string(),
                        Some(candidate.run_id.clone()),
                    ));
                    append_skipped_detail(
                        &mut skipped,
                        &mut skipped_bytes,
                        options,
                        ControllerScratchSkipped {
                            path: candidate.path.clone(),
                            run_id: Some(candidate.run_id.clone()),
                            owner_pid: Some(candidate.owner_pid),
                            lifecycle_state: Some(candidate.lifecycle_state.clone()),
                            recovery_command: None,
                            reason,
                        },
                    )?;
                }
            }
        }
    }
    record_removals(index_path, &removed)?;
    if let Some(error) = removal_error {
        return Err(error);
    }
    // Recovery evidence is a second resumable phase, inspected after lease
    // removal so a reclaimed lease no longer pins its run's recovery.
    let recoveries = if has_more || tree_phase {
        Vec::new()
    } else if inspected_count > 0 && deadline.is_some_and(|end| Instant::now() >= end) {
        next_cursor = Some(RECOVERY_CURSOR_PREFIX.to_string());
        has_more = true;
        Vec::new()
    } else {
        let (rows, continuation) = recovery_inventory_page(
            recovery,
            &index,
            observation,
            std::time::SystemTime::now(),
            recovery_cursor,
            options.limit.saturating_sub(candidate_count),
            walk_deadline,
            &mut sizing,
        )?;
        if let Some(continuation) = continuation {
            next_cursor = Some(format!("{RECOVERY_CURSOR_PREFIX}{continuation}"));
            has_more = true;
        }
        rows
    };
    let recovery_retained_count = recoveries
        .iter()
        .filter(|recovery| recovery.state != ControllerScratchRecoveryState::Reclaimable)
        .count();
    let recovery_candidates: Vec<_> = recoveries
        .into_iter()
        .filter(|recovery| recovery.state == ControllerScratchRecoveryState::Reclaimable)
        .collect();
    let recovery_bytes: u64 = recovery_candidates
        .iter()
        .filter_map(|recovery| recovery.size_bytes)
        .sum();
    estimated_inodes += recovery_candidates
        .iter()
        .filter_map(|row| row.inodes)
        .sum::<u64>();
    unknown_candidate_size_count += recovery_candidates
        .iter()
        .filter(|candidate| candidate.size_bytes.is_none())
        .count();
    if options.apply {
        let mut resume = recovery_cursor.unwrap_or_default();
        for (attempted, candidate) in recovery_candidates.iter().enumerate() {
            if attempted > 0 && deadline.is_some_and(|end| Instant::now() >= end) {
                next_cursor = Some(format!("{RECOVERY_CURSOR_PREFIX}{resume}"));
                has_more = true;
                break;
            }
            let path = Path::new(&candidate.path);
            let directory = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            resume = directory;
            // The listing used a snapshot. A newly registered lease or a run
            // reopened since then must still pin its recovery evidence.
            let current = read_index_at_unlocked(index_path)?;
            let mut pinned = observation
                .get_run(&candidate.run_id)?
                .is_some_and(|run| matches!(run.status.as_str(), "queued" | "running"));
            for row in &current.resources {
                if paths::sanitize_path_segment(&row.run_id) == directory {
                    pinned |= Path::new(&row.path).exists()
                        || observation
                            .get_run(&row.run_id)?
                            .is_some_and(|run| matches!(run.status.as_str(), "queued" | "running"));
                }
            }
            let still_expired = fs::symlink_metadata(path).is_ok_and(|metadata| {
                metadata.is_dir()
                    && metadata.modified().is_ok_and(|modified| {
                        modified.elapsed().unwrap_or_default() >= recovery.min_age
                    })
            });
            if pinned || !still_expired {
                continue;
            }
            fs::remove_dir_all(path).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(format!("remove {}", candidate.path)),
                )
            })?;
            applied_count += 1;
            unknown_reclaimed_size_count += usize::from(candidate.size_bytes.is_none());
            reclaimed_bytes += candidate.size_bytes.unwrap_or(0);
            reclaimed_inodes += candidate.inodes.unwrap_or(0);
            unknown_reclaimed_inode_count += usize::from(candidate.inodes.is_none());
        }
    }
    if resumes_walk && !tree_phase && saved_position != next_cursor {
        unless_full(
            index_path,
            write_walk_position(index_path, next_cursor.as_deref()),
        )?;
    }
    let recovery_candidate_count = recovery_candidates.len();
    let (recovery_candidates, recovery_candidate_detail) = present_detail(
        recovery_candidates,
        options,
        recovery_candidate_count,
        format!("{} --full", cleanup_page_command(options, cursor)),
    )?;
    let candidate_count = candidate_count + recovery_candidate_count;
    let estimated_bytes = estimated_bytes + recovery_bytes;
    default_policy_eligible_bytes += recovery_bytes;
    let (candidates, candidate_detail) = present_detail(
        mutation_candidates,
        options,
        mutation_candidate_count,
        format!("{} --full", cleanup_page_command(options, cursor)),
    )?;
    let skipped_count = all_skips.len();
    let skipped_detail = skipped_detail_metadata(
        &skipped,
        skipped_count,
        skipped_bytes,
        options.full,
        format!("{} --full", cleanup_page_command(options, cursor)),
    );
    Ok(ControllerScratchCleanupOutput {
        command: "cleanup.controller-scratch",
        mode: if options.apply { "apply" } else { "dry_run" },
        registered_worktree_count,
        stale_registration_count,
        stale_registrations_pruned,
        candidate_count,
        applied_count,
        skipped_count,
        estimated_bytes,
        estimated_inodes,
        reclaimed_inodes,
        unknown_reclaimed_inode_count,
        unknown_candidate_size_count,
        unknown_reclaimed_size_count,
        default_policy_eligible_bytes,
        override_unlocked_bytes: estimated_bytes.saturating_sub(default_policy_eligible_bytes),
        reclaimed_bytes,
        dependency_trees: DependencyTreeReport::default(),
        candidates,
        candidate_detail,
        recovery_candidates,
        recovery_candidate_detail,
        recovery_retained_count,
        retained_bytes_by_reason,
        retained_unknown_bytes_count_by_reason,
        preserved_workspace_bytes,
        partially_preserved_workspace_count,
        preserved_workspaces,
        retention_reasons: summarize_retention(&all_skips, options),
        skipped,
        skipped_detail,
        has_more,
        inspected_count,
        uninspected_resource_count,
        next_command: next_cursor
            .as_deref()
            .map(|cursor| cleanup_page_command(options, Some(cursor))),
        next_cursor,
        drain_command: cleanup_command(ControllerScratchCleanupOptions {
            apply: true,
            limit: options.limit.saturating_mul(10).max(1),
            full: false,
            retention_override_seconds: options.retention_override_seconds,
        }),
    })
}

fn append_skipped_detail(
    skipped: &mut Vec<ControllerScratchSkipped>,
    skipped_bytes: &mut usize,
    options: ControllerScratchCleanupOptions,
    detail: ControllerScratchSkipped,
) -> Result<()> {
    let detail_bytes = serde_json::to_vec(&detail)
        .map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize cleanup detail".to_string()),
            )
        })?
        .len();
    if options.full
        || (skipped.len() < options.limit.min(OutputBudget::COLLECTION.max_items)
            && skipped_bytes.saturating_add(detail_bytes) <= OutputBudget::COLLECTION.max_bytes)
    {
        *skipped_bytes = skipped_bytes.saturating_add(detail_bytes);
        skipped.push(detail);
    }
    Ok(())
}

fn skipped_detail_metadata(
    skipped: &[ControllerScratchSkipped],
    total_items: usize,
    returned_bytes: usize,
    full: bool,
    export_command: String,
) -> OutputTruncation {
    let returned_items = skipped.len();
    let truncated = returned_items < total_items;
    if full {
        return OutputTruncation {
            presentation: OutputPresentation::LosslessExport,
            total_items,
            returned_items,
            omitted_items: 0,
            total_bytes: returned_bytes,
            returned_bytes,
            omitted_bytes: 0,
            total_bytes_known: true,
            truncated: false,
            continue_command: export_command.clone(),
            export_command,
        };
    }
    OutputTruncation {
        presentation: OutputPresentation::BoundedCollection,
        total_items,
        returned_items,
        omitted_items: total_items.saturating_sub(returned_items),
        // The default path does not serialize omitted rows solely to compute a
        // byte total. Exact aggregate counts remain available above.
        total_bytes: returned_bytes,
        returned_bytes,
        omitted_bytes: 0,
        total_bytes_known: !truncated,
        truncated,
        continue_command: export_command.clone(),
        export_command,
    }
}

/// Bound response presentation separately from the ordered set admitted for
/// mutation. `--full` is the explicit lossless inspection mode.
fn present_detail<T>(
    items: Vec<T>,
    options: ControllerScratchCleanupOptions,
    total_items: usize,
    export_command: String,
) -> Result<(Vec<T>, OutputTruncation)>
where
    T: Clone + Serialize,
{
    let total_bytes = items.iter().try_fold(0usize, |total, item| {
        serde_json::to_vec(item)
            .map(|value| total.saturating_add(value.len()))
            .map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("serialize cleanup detail".to_string()),
                )
            })
    })?;
    if options.full {
        return Ok((
            items,
            OutputTruncation {
                presentation: OutputPresentation::LosslessExport,
                total_items,
                returned_items: total_items,
                omitted_items: 0,
                total_bytes,
                returned_bytes: total_bytes,
                omitted_bytes: 0,
                total_bytes_known: true,
                truncated: false,
                continue_command: export_command.clone(),
                export_command,
            },
        ));
    }

    let mut returned = Vec::new();
    let mut returned_bytes: usize = 0;
    for item in items {
        let item_bytes = serde_json::to_vec(&item)
            .map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("serialize cleanup detail".to_string()),
                )
            })?
            .len();
        if returned.len() >= options.limit.min(OutputBudget::COLLECTION.max_items)
            || returned_bytes.saturating_add(item_bytes) > OutputBudget::COLLECTION.max_bytes
        {
            break;
        }
        returned_bytes += item_bytes;
        returned.push(item);
    }
    let returned_items = returned.len();
    let omitted_items = total_items.saturating_sub(returned_items);
    Ok((
        returned,
        OutputTruncation {
            presentation: OutputPresentation::BoundedCollection,
            total_items,
            returned_items,
            omitted_items,
            total_bytes,
            returned_bytes,
            omitted_bytes: total_bytes.saturating_sub(returned_bytes),
            total_bytes_known: true,
            truncated: omitted_items > 0,
            continue_command: export_command.clone(),
            export_command,
        },
    ))
}

// Keep resource-specific paths and recovery evidence in detail rows, not in
// summary keys: otherwise each retained resource can create its own bucket.
fn retention_reason_key(reason: &str) -> &str {
    if reason.starts_with("workspace preservation required:") {
        "workspace preservation required"
    } else if reason.starts_with("linked Git worktree `") {
        "linked Git worktree could not be unregistered"
    } else {
        reason
    }
}

fn record_retained_size(
    bytes_by_reason: &mut BTreeMap<String, u64>,
    unknown_count_by_reason: &mut BTreeMap<String, usize>,
    reason: &str,
    bytes: Option<u64>,
) {
    let key = retention_reason_key(reason).to_string();
    if let Some(bytes) = bytes {
        *bytes_by_reason.entry(key).or_default() += bytes;
    } else {
        *unknown_count_by_reason.entry(key).or_default() += 1;
    }
}

/// Summarize every skipped resource by reason and owning run. Takes the complete
/// lightweight `(reason, run_id)` record so aggregates stay exact when the
/// default response bounds detailed rows.
fn summarize_retention(
    all_skips: &[(String, Option<String>)],
    options: ControllerScratchCleanupOptions,
) -> Vec<ControllerScratchRetentionReason> {
    let owner_limit = if options.full {
        usize::MAX
    } else {
        options.limit.min(RETENTION_OWNER_SUMMARY_LIMIT)
    };
    let mut reasons = BTreeMap::<String, BTreeMap<String, usize>>::new();
    for (reason, run_id) in all_skips {
        let Some(run_id) = run_id.as_deref() else {
            continue;
        };
        *reasons
            .entry(reason.clone())
            .or_default()
            .entry(run_id.to_string())
            .or_default() += 1;
    }
    let mut rows: Vec<_> = reasons
        .into_iter()
        .map(|(reason, owners)| {
            let resource_count = owners.values().sum();
            let mut owners = owners
                .into_iter()
                .map(|(run_id, resource_count)| ControllerScratchRetentionOwner {
                    run_id,
                    resource_count,
                })
                .collect::<Vec<_>>();
            owners.sort_by(|left, right| {
                right
                    .resource_count
                    .cmp(&left.resource_count)
                    .then_with(|| left.run_id.cmp(&right.run_id))
            });
            let additional_owner_count = owners.len().saturating_sub(owner_limit);
            let additional_owner_resource_count = owners
                .iter()
                .skip(owner_limit)
                .map(|owner| owner.resource_count)
                .sum();
            owners.truncate(owner_limit);
            ControllerScratchRetentionReason {
                reason,
                resource_count,
                owners,
                additional_owner_count,
                additional_owner_resource_count,
                additional_reason_count: None,
            }
        })
        .collect();
    rows.sort_unstable_by(|left, right| {
        right
            .resource_count
            .cmp(&left.resource_count)
            .then_with(|| left.reason.cmp(&right.reason))
    });
    if rows.len() > owner_limit && owner_limit > 0 {
        let omitted = rows.split_off(owner_limit - 1);
        rows.push(ControllerScratchRetentionReason {
            reason: "other".to_string(),
            resource_count: omitted.iter().map(|row| row.resource_count).sum(),
            owners: Vec::new(),
            additional_owner_count: 0,
            additional_owner_resource_count: 0,
            additional_reason_count: Some(omitted.len()),
        });
    }
    rows
}

/// The lifecycle a lease is effectively in at inspection time, derived from
/// owner-side records and external evidence instead of persisted. Release and
/// run finalization own the durable lifecycle; cleanup derives it read-only,
/// even when apply refreshes workspace recovery evidence.
///
/// * A recorded finalization wins: the lease is in the state its owner wrote,
///   aged from that finalization. One exception: a lease that never left
///   `active` was never claimed by an owner-side writer, so it is orphaned
///   even when a finalization timestamp exists.
/// * Without a recorded finalization, a terminal observation run is
///   authoritative evidence that the lease was interrupted even when a crash
///   prevented the owner-side finalization callback; its effective
///   finalization time is the run's own finish time, so an inspection cannot
///   restart retention from the repair.
/// * With neither record, an `active` lease under a terminal or missing run
///   whose owner is dead is orphaned, aged from the lease path's own mtime
///   (the `None` finalization falls through to the mtime comparison in
///   [`retention_expired`]); any other state simply is not finalized yet.
fn effective_lifecycle<'a>(
    resource: &'a ControllerScratchResource,
    owning_run: Option<&'a homeboy_core::observation::RunRecord>,
) -> (&'a str, Option<&'a str>) {
    let Some(finalized_at) = resource.finalized_at.as_deref() else {
        return match owning_run {
            Some(run) => ("interrupted", run.finished_at.as_deref()),
            None => (
                if resource.lifecycle_state == "active" {
                    "orphaned"
                } else {
                    resource.lifecycle_state.as_str()
                },
                None,
            ),
        };
    };
    if resource.lifecycle_state == "active" {
        return ("orphaned", Some(finalized_at));
    }
    (resource.lifecycle_state.as_str(), Some(finalized_at))
}

fn cleanup_lifecycle_block_reason(
    observation: &ObservationStore,
    resource: &ControllerScratchResource,
    path: &Path,
    now: chrono::DateTime<chrono::Utc>,
    retention_override_seconds: Option<i64>,
    released_min_age: std::time::Duration,
) -> Result<Option<String>> {
    if !resource.reconstructable {
        return Ok(Some(
            "resource is not explicitly reconstructable".to_string(),
        ));
    }
    let root = PathBuf::from(&resource.root_bound).canonicalize().ok();
    let canonical = path.canonicalize().ok();
    if root.is_none()
        || canonical.is_none()
        || !canonical
            .as_ref()
            .is_some_and(|path| path.starts_with(root.as_ref().unwrap()))
    {
        return Ok(Some(
            "resource escaped its registered root bound".to_string(),
        ));
    }
    let owning_run = observation.get_run(&resource.run_id)?;
    let terminal = owning_run
        .as_ref()
        .map(|run| !matches!(run.status.as_str(), "queued" | "running"))
        .unwrap_or(true);
    if !terminal {
        return Ok(Some("owning run is still active".to_string()));
    }
    if homeboy_engine_primitives::command::process_is_running(resource.owner_pid) {
        return Ok(Some("owner process is still running".to_string()));
    }
    // Derive the effective lifecycle instead of reconciling the row: an
    // inspection is read-only and must never restart retention or rewrite a
    // lifecycle its owner did not record.
    let (lifecycle_state, finalized_at) = effective_lifecycle(resource, owning_run.as_ref());
    if lifecycle_state != "orphaned" && finalized_at.is_none() {
        return Ok(Some(
            "resource has not been finalized by its owning run".to_string(),
        ));
    }
    let released_age_seconds = retention_override_seconds
        .unwrap_or_else(|| i64::try_from(released_min_age.as_secs()).unwrap_or(i64::MAX));
    if lifecycle_state == "released"
        && released_age_seconds > 0
        && !retention_expired(finalized_at, &format!("{released_age_seconds}s"), path, now)
    {
        return Ok(Some("retention has not expired".to_string()));
    }
    let interrupted_owner_dead = lifecycle_state == "interrupted"
        && !homeboy_engine_primitives::command::process_is_running(resource.owner_pid)
        && recovery_evidence_is_current(resource);
    // Only the time-window comparison honors the override. All the guards above
    // (still-active run, running owner, not yet finalized) have already returned,
    // and the dirty/unpushed guard below still applies — so an aggressive
    // override only affects interrupted/orphaned retention, never admits
    // in-use resources.
    let override_retention = retention_override_seconds.map(|seconds| format!("{seconds}s"));
    let retention = override_retention
        .as_deref()
        .unwrap_or(INTERRUPTED_RETENTION);
    if matches!(lifecycle_state, "interrupted" | "orphaned")
        && !interrupted_owner_dead
        && !retention_expired(finalized_at, retention, path, now)
    {
        return Ok(Some(if lifecycle_state == "orphaned" {
            "terminal or missing run has a dead active lease owner; orphaned retention has started"
                .to_string()
        } else {
            "retention has not expired".to_string()
        }));
    }
    Ok(None)
}

fn cleanup_block_reason_with_observation(
    observation: &ObservationStore,
    resource: &ControllerScratchResource,
    path: &Path,
    now: chrono::DateTime<chrono::Utc>,
    retention_override_seconds: Option<i64>,
    released_min_age: std::time::Duration,
) -> Result<Option<String>> {
    let reason = cleanup_lifecycle_block_reason(
        observation,
        resource,
        path,
        now,
        retention_override_seconds,
        released_min_age,
    )?;
    if reason.is_some() {
        return Ok(reason);
    }
    if !resource.ephemeral {
        match git_safety_path(resource, path) {
            Some(path) if recovered_workspace_matches(resource, &path) => {}
            Some(path) if terminal_evidence_attempt_workspace_matches(resource, &path) => {}
            Some(path) if promoted_attempt_workspace_matches(resource, &path) => {}
            Some(path) if git_dirty_or_unpushed(&path) => {
                let recovery = resource
                    .terminal_evidence
                    .as_ref()
                    .and_then(|evidence| evidence.get("workspace_recovery"));
                return Ok(Some(recovery.map_or_else(
                    || "git checkout has dirty or unpushed state".to_string(),
                    |value| {
                        if value["state"] == "recovered" {
                            "git checkout has dirty or unpushed state".to_string()
                        } else {
                            format!("workspace preservation required: {value}")
                        }
                    },
                )));
            }
            Some(_) => {}
            None if resource.git_worktree.as_ref().is_some_and(|registration| {
                !matches!(fs::symlink_metadata(&registration.path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            }) => {
                return Ok(Some(
                    "recorded Git worktree could not be verified".to_string(),
                ));
            }
            None if resource.plan_id.is_empty() => {
                return Ok(Some(
                    "resource has no explicit authoritative Git checkout".to_string(),
                ));
            }
            None => {}
        }
    }
    Ok(None)
}

/// Whether an already-eligible candidate would ALSO clear its default retention
/// window (i.e. would be a candidate even without an override). Callers must
/// only use this for resources that have already passed the other cleanup
/// guards; it evaluates the time window alone.
fn resource_retention_window_expired(
    resource: &ControllerScratchResource,
    owning_run: Option<&homeboy_core::observation::RunRecord>,
    path: &Path,
    now: chrono::DateTime<chrono::Utc>,
    released_min_age: std::time::Duration,
) -> bool {
    let (lifecycle_state, finalized_at) = effective_lifecycle(resource, owning_run);
    match lifecycle_state {
        "released" => {
            released_min_age.is_zero()
                || retention_expired(
                    finalized_at,
                    &format!("{}s", released_min_age.as_secs()),
                    path,
                    now,
                )
        }
        "interrupted" | "orphaned" => {
            retention_expired(finalized_at, INTERRUPTED_RETENTION, path, now)
        }
        _ => true,
    }
}

/// Whether nothing needs this row any more: its owner finalized the lease, the
/// default retention window has expired, and the lease directory, its Git
/// worktree registration and its recovery artifacts are all gone.
/// `--older-than-days` does not apply; it exists to free bytes, and these rows
/// hold none.
///
/// Costs a few `stat` calls at most, so every row can be asked on every pass.
/// Anything that cannot be read keeps the row.
fn resource_converged(
    resource: &ControllerScratchResource,
    recovery: &RecoveryRetention,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let path = Path::new(&resource.path);
    resource.finalized_at.is_some()
        && matches!(path.try_exists(), Ok(false))
        && resource_retention_window_expired(resource, None, path, now, recovery.released_min_age)
        && !resource
            .git_worktree
            .as_ref()
            .is_some_and(worktree_registration_remains)
        && !recovery_artifact_remains(resource, &recovery.artifact_root)
}

/// Whether any recovery artifact of this lease survives, either where recovery
/// writes it or at a path the evidence recorded.
fn recovery_artifact_remains(resource: &ControllerScratchResource, artifact_root: &Path) -> bool {
    let remains = |path: &Path| path.try_exists().unwrap_or(true);
    if remains(&lease_recovery_dir(resource, artifact_root)) {
        return true;
    }
    let Some(evidence) = resource
        .terminal_evidence
        .as_ref()
        .and_then(|evidence| evidence.get("workspace_recovery"))
    else {
        return false;
    };
    [
        "/patch/path",
        "/candidate_patch/path",
        "/commits_patch/path",
        "/bundle/path",
        "/omitted_untracked/list/path",
    ]
    .iter()
    .filter_map(|pointer| evidence.pointer(pointer)?.as_str())
    .any(|path| remains(Path::new(path)))
}

fn retention_expired(
    finalized_at: Option<&str>,
    retention: &str,
    path: &Path,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let seconds = retention
        .strip_suffix('s')
        .and_then(|value| value.parse::<i64>().ok())
        .or_else(|| {
            retention
                .strip_prefix('P')
                .and_then(|value| value.strip_suffix('D'))
                .and_then(|value| value.parse::<i64>().ok())
                .map(|days| days * 86400)
        })
        .unwrap_or(i64::MAX);
    let reference = finalized_at
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&chrono::Utc))
        .or_else(|| {
            fs::metadata(path)
                .ok()?
                .modified()
                .ok()
                .map(chrono::DateTime::<chrono::Utc>::from)
        });
    reference.is_some_and(|time| now.signed_duration_since(time).num_seconds() >= seconds)
}

/// Outcome of one destructive-boundary attempt. A skip carries its exact reason
/// so a lease retained for an unregisterable Git worktree is reported as such
/// rather than as an anonymous "changed or disappeared".
enum ScratchRemoval {
    Removed,
    Paused,
    Skipped(String),
}

const REMOVAL_RACE_REASON: &str = "resource changed or disappeared before deletion";
const ORPHANED_WORKTREE_REASON: &str = "Git worktree registration is gone and recovery is complete";

fn remove_candidate_from_index(
    index: &ControllerScratchIndex,
    observation: &ObservationStore,
    workspace_uses: &WorkspaceUses,
    candidate: &ControllerScratchCandidate,
    now: chrono::DateTime<chrono::Utc>,
    retention_override_seconds: Option<i64>,
    released_min_age: std::time::Duration,
    deadline: Option<Instant>,
    orphaned_boundary: Option<(&Path, &dyn Fn() -> WorkspaceUses)>,
) -> Result<ScratchRemoval> {
    let Some(position) = index.resources.iter().position(|resource| {
        resource.lease_id == candidate.lease_id
            && resource.path == candidate.path
            && resource.owner_pid == candidate.owner_pid
    }) else {
        return Ok(ScratchRemoval::Skipped(REMOVAL_RACE_REASON.to_string()));
    };
    let resource = &index.resources[position];
    let path = Path::new(&resource.path);
    if let Some((index_path, read_workspace_uses)) = orphaned_boundary {
        let Some(workspace) = orphaned_worktree::workspace(resource) else {
            return Ok(ScratchRemoval::Skipped(REMOVAL_RACE_REASON.to_string()));
        };
        if cleanup_lifecycle_block_reason(
            observation,
            resource,
            path,
            now,
            Some(0),
            Duration::ZERO,
        )?
        .is_some()
        {
            return Ok(ScratchRemoval::Skipped(REMOVAL_RACE_REASON.to_string()));
        }
        if cleanup_lifecycle_block_reason(
            observation,
            resource,
            path,
            now,
            retention_override_seconds,
            released_min_age,
        )?
        .is_some()
            && !complete_recovery_artifacts(resource)
        {
            return Ok(ScratchRemoval::Skipped(REMOVAL_RACE_REASON.to_string()));
        }
        if let Some(reason) = read_workspace_uses().block_reason(resource) {
            return Ok(ScratchRemoval::Skipped(reason.to_string()));
        }
        // Hashing and reading current workspace users can take time. Do not
        // authorize a changed lease with evidence gathered from an older row.
        if !read_index_at_unlocked(index_path)?
            .resources
            .iter()
            .any(|row| row == resource)
            || cleanup_lifecycle_block_reason(
                observation,
                resource,
                path,
                chrono::Utc::now(),
                Some(0),
                Duration::ZERO,
            )?
            .is_some()
            || orphaned_worktree::workspace(resource).is_none()
        {
            return Ok(ScratchRemoval::Skipped(REMOVAL_RACE_REASON.to_string()));
        }
        return match orphaned_worktree::remove(path, workspace, deadline) {
            Ok(true) => Ok(ScratchRemoval::Removed),
            Ok(false) => Ok(ScratchRemoval::Paused),
            Err(error) => Ok(ScratchRemoval::Skipped(format!(
                "orphaned Git worktree could not be removed: {error}"
            ))),
        };
    }
    // Re-validate with the SAME retention override used for eligibility, so a
    // candidate that qualified under `--older-than-days` is not spuriously
    // re-blocked here (which would leave it un-deleted forever).
    if !path.exists()
        || cleanup_block_reason_with_observation(
            observation,
            resource,
            path,
            now,
            retention_override_seconds,
            released_min_age,
        )?
        .is_some()
    {
        return Ok(ScratchRemoval::Skipped(REMOVAL_RACE_REASON.to_string()));
    }
    if let Some(reason) = workspace_uses.block_reason(resource) {
        return Ok(ScratchRemoval::Skipped(reason.to_string()));
    }
    // Git first. A registered worktree deleted behind Git leaves a live
    // registration in a shared repository that nothing reaps (#10568).
    if let Some(reason) = unregister_scratch_git_worktrees(path) {
        return Ok(ScratchRemoval::Skipped(reason));
    }
    // `git worktree remove` already deleted the worktree; the enclosing lease
    // directory can still hold provider scratch beside it.
    if path.exists() {
        fs::remove_dir_all(path).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("remove {}", path.display())),
            )
        })?;
    }
    Ok(ScratchRemoval::Removed)
}

fn update_resource(
    index_path: &Path,
    original: &ControllerScratchResource,
    replacement: &ControllerScratchResource,
) -> Result<()> {
    with_index_lock(index_path, || {
        let mut index = read_index_at_unlocked(index_path)?;
        if let Some(row) = index.resources.iter_mut().find(|row| *row == original) {
            *row = replacement.clone();
            unless_full(index_path, write_index_at_unlocked(index_path, &index))?;
        }
        Ok(())
    })
}

fn record_removals(index_path: &Path, removed: &[&ControllerScratchCandidate]) -> Result<()> {
    if removed.is_empty() {
        return Ok(());
    }
    with_index_lock(index_path, || {
        let mut index = read_index_at_unlocked(index_path)?;
        for candidate in removed {
            if let Some(position) = index
                .resources
                .iter()
                .position(|row| row.lease_id == candidate.lease_id && row.path == candidate.path)
            {
                let row = &mut index.resources[position];
                if matches!(Path::new(&row.path).try_exists(), Ok(false)) {
                    row.git_worktree = None;
                    compact_missing_resource(row);
                    prune_reclaimed_attempt_dirs(&index, position);
                }
            }
        }
        unless_full(index_path, write_index_at_unlocked(index_path, &index))
    })
}

fn compact_missing_resource(resource: &mut ControllerScratchResource) -> bool {
    let mut changed = resource.dependency_trees.take().is_some();
    // An unfinalized allocation may not have materialized yet. Keep its inputs.
    if resource.finalized_at.is_none() {
        return changed;
    }
    changed |= resource.size_bytes.take().is_some();
    changed |= resource.base_sha.take().is_some();
    changed |= resource.source_ref.take().is_some();
    changed |= resource.interrupted_at.take().is_some();
    changed |= resource.terminal_reason.take().is_some();
    // Convergence still checks recorded recovery paths, including legacy paths
    // outside the normal per-lease recovery directory.
    if let Some(old) = resource.terminal_evidence.take() {
        let mut evidence = serde_json::json!({});
        if let Some(recovery) = old.get("workspace_recovery") {
            for key in ["patch", "candidate_patch", "commits_patch", "bundle"] {
                if let Some(path) = recovery[key]["path"].as_str() {
                    evidence["workspace_recovery"][key]["path"] = path.into();
                }
            }
            if let Some(path) = recovery["omitted_untracked"]["list"]["path"].as_str() {
                evidence["workspace_recovery"]["omitted_untracked"]["list"]["path"] = path.into();
            }
        }
        if evidence["workspace_recovery"].is_object() {
            changed |= evidence != old;
            resource.terminal_evidence = Some(evidence);
        } else {
            changed = true;
        }
    }
    changed
}

/// Directory levels below `attempts/<run>` down to a lease:
/// `<plan>/<task>/attempt-<n>/<lease>`.
const ATTEMPT_LEASE_DEPTH: usize = 4;

/// Once a run's last lease is reclaimed, remove its `attempts/<run>` shell.
/// Only empty directories go: a subtree holding any file, or the existing
/// directory of any registered lease (an allocated lease may still be empty),
/// is kept. Allocation creates its directories under the same index lock, so
/// this cannot race a new lease into a removed parent. Best effort: a
/// directory that cannot be removed simply stays.
fn prune_reclaimed_attempt_dirs(index: &ControllerScratchIndex, position: usize) {
    let resource = &index.resources[position];
    let run_dir =
        Path::new(&resource.root_bound).join(paths::sanitize_path_segment(&resource.run_id));
    if !Path::new(&resource.path).starts_with(&run_dir) {
        return;
    }
    let registered: std::collections::HashSet<&Path> = index
        .resources
        .iter()
        .map(|resource| Path::new(&resource.path))
        // Only this run's leases can sit below its directory. Checking every
        // row made each removal stat the whole store.
        .filter(|path| path.starts_with(&run_dir) && path.exists())
        .collect();
    prune_empty_dirs(&run_dir, &registered, ATTEMPT_LEASE_DEPTH);
}

/// Remove `dir` when it holds nothing but prunable empty directories. Returns
/// whether it was removed.
fn prune_empty_dirs(
    dir: &Path,
    registered: &std::collections::HashSet<&Path>,
    depth: usize,
) -> bool {
    if registered.contains(dir) {
        return false;
    }
    let Ok(metadata) = fs::symlink_metadata(dir) else {
        return false;
    };
    if !metadata.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut empty = true;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        if depth == 0 || !prune_empty_dirs(&entry.path(), registered, depth - 1) {
            empty = false;
        }
    }
    empty && fs::remove_dir(dir).is_ok()
}

fn cleanup_command(options: ControllerScratchCleanupOptions) -> String {
    let mut command = format!(
        "homeboy cleanup --include controller-scratch --limit {}",
        options.limit
    );
    if options.apply {
        command.push_str(" --apply");
    }
    if let Some(seconds) = options.retention_override_seconds {
        // CLI input is integral days, and production callers preserve that
        // representation as seconds in cleanup options.
        command.push_str(&format!(" --older-than-days {}", seconds / 86_400));
    }
    command
}

fn git_dirty_or_unpushed(path: &Path) -> bool {
    // Gitignore declares disposable output; only non-ignored work needs preservation.
    let status = git::run_git(path, &["status", "--porcelain=v1"], "git status");
    let Ok(status) = status else {
        return true;
    };
    if !status.trim().is_empty() {
        return true;
    }
    git_unpushed(path)
}

fn git_unpushed(path: &Path) -> bool {
    // A linked attempt worktree is created with `git worktree add --detach`, so
    // it has no upstream *by construction*: `@{upstream}..HEAD` can never
    // resolve, the error branch below answered "unpushed", and every attempt
    // worktree was therefore retained forever. That is the non-convergence
    // behind #10568's 174 surviving attempt worktrees. Reachability is the
    // question that actually applies to a detached checkout.
    if let Some(registration) = linked_worktree_registration(path) {
        return !attempt_worktree_commits_are_preserved(path, Path::new(&registration.source_root));
    }
    git::run_git(
        path,
        &["rev-list", "--count", "@{upstream}..HEAD"],
        "git rev-list upstream",
    )
    .map(|count| count.trim() != "0")
    .unwrap_or(true)
}

/// A promoted provider attempt may remain intentionally staged so the harvested
/// patch is recoverable. It is removable only when the durable applied-promotion
/// record authenticates that exact patch and no committed or extra worktree state
/// has appeared since harvesting.
fn promoted_attempt_workspace_matches(
    resource: &ControllerScratchResource,
    workspace: &Path,
) -> bool {
    let Ok(record) = crate::agent_task_lifecycle::exact_record(&resource.run_id) else {
        return false;
    };
    // An unreadable promotion authenticates nothing: keep the workspace.
    let Ok(Some(promotion)) =
        crate::agent_task_service::recorded_promotion_report_typed(record.cook_delivery())
    else {
        return false;
    };
    if promotion.status != crate::agent_task_promotion::AgentTaskPromotionStatus::Applied
        || promotion.source.run_id.as_deref() != Some(resource.run_id.as_str())
        || promotion.source.task_id != resource.task_id
        || promotion.candidate.is_none()
    {
        return false;
    }
    let candidate = promotion.candidate.as_ref().expect("checked candidate");
    let recorded = resource
        .terminal_evidence
        .as_ref()
        .and_then(|evidence| evidence.pointer("/outcome/candidate"))
        .and_then(|value| {
            serde_json::from_value::<crate::agent_task::AgentTaskCandidate>(value.clone()).ok()
        });
    recorded.as_ref() == Some(candidate)
        && workspace_matches_candidate_commit(workspace, &candidate.candidate_sha)
}

/// A scheduler may stop after persisting authorization but before it can call
/// `git worktree remove --force`. The release record is then the only durable
/// authority for compaction; revalidate both the recorded artifact and the
/// current checkout before allowing ordinary scratch cleanup to converge.
fn terminal_evidence_attempt_workspace_matches(
    resource: &ControllerScratchResource,
    workspace: &Path,
) -> bool {
    let Some(evidence) = resource.terminal_evidence.as_ref() else {
        return false;
    };
    let Some(authorization) = evidence.get("compaction_authorization") else {
        return false;
    };
    if authorization
        .get("outcome")
        .and_then(serde_json::Value::as_str)
        != Some("authorized")
        || !matches!(
            authorization
                .get("reason")
                .and_then(serde_json::Value::as_str),
            Some("timeout") | Some("provider_rotation")
        )
    {
        return false;
    }
    let Some(candidate) = authorization.get("candidate").cloned().and_then(|value| {
        serde_json::from_value::<crate::agent_task::AgentTaskCandidate>(value).ok()
    }) else {
        return false;
    };
    evidence.pointer("/outcome/candidate") == authorization.get("candidate")
        && crate::agent_task_promotion::validate_candidate_commit(workspace, &candidate).is_ok()
        && crate::agent_task_candidate_tree::validate_immutable_candidate_tree(
            workspace,
            &candidate.candidate_sha,
        )
        .is_ok()
}

/// Verify that a checkout is exactly the immutable candidate commit: HEAD is the
/// candidate and no tracked, untracked or ignored state exists beside it.
pub(crate) fn workspace_matches_candidate_commit(workspace: &Path, candidate_sha: &str) -> bool {
    let Ok(head) = git::run_git(workspace, &["rev-parse", "HEAD"], "git rev-parse HEAD") else {
        return false;
    };
    if head.trim() != candidate_sha {
        return false;
    }
    let Ok(git_dir) = git::run_git(
        workspace,
        &["rev-parse", "--absolute-git-dir"],
        "git rev-parse absolute git dir",
    ) else {
        return false;
    };
    // The path is per-worktree for linked checkouts. Never unregister a
    // checkout while another process may own its exact index lock; a later
    // controller-scratch pass can converge after the lock clears (#13448).
    if Path::new(git_dir.trim()).join("index.lock").exists() {
        return false;
    }
    // Ignored provider output is outside the candidate commit, so it retains
    // the checkout as much as tracked or untracked changes do.
    let readonly_env = &[("GIT_OPTIONAL_LOCKS".to_string(), "0".to_string())];
    git::run_git_with_env(
        workspace,
        &["status", "--porcelain=v1", "--ignored", "--", "."],
        "git status",
        readonly_env,
    )
    .is_ok_and(|status| status.trim().is_empty())
}

fn git_safety_path(resource: &ControllerScratchResource, path: &Path) -> Option<PathBuf> {
    if is_git_checkout(path) {
        return Some(path.to_path_buf());
    }

    // Scheduler-owned attempt roots contain one authoritative checkout at this
    // fixed path. Other nested repositories are provider/test temporary state,
    // not source candidates, and must not retain the whole scratch lease.
    if !resource.plan_id.is_empty() {
        let workspace = path.join("workspace");
        if is_git_checkout(&workspace) {
            return Some(workspace);
        }
    }

    None
}

/// A dirty terminal workspace becomes a preservation candidate only once its
/// owning run's terminal state and recovery inputs are established on the
/// lease. Terminal replay projects them by marking the lease `interrupted`.
/// Otherwise the owner must have finalized it (not left it `active`) and either
/// recorded the base that bounds the candidate's commits or left no unpushed
/// commits, so HEAD itself is a sound base. Anything else stays retained with
/// the ordinary dirty/unpushed reason until terminal replay records recovery.
fn terminal_recovery_inputs_established(resource: &ControllerScratchResource, path: &Path) -> bool {
    resource.lifecycle_state == "interrupted"
        || (resource.lifecycle_state != "active"
            && (resource.base_sha.is_some()
                || git_safety_path(resource, path)
                    .is_some_and(|workspace| !git_unpushed(&workspace))))
}

fn recovery_evidence_is_current(resource: &ControllerScratchResource) -> bool {
    let recovery = resource
        .terminal_evidence
        .as_ref()
        .and_then(|evidence| evidence.get("workspace_recovery"));
    match recovery
        .and_then(|recovery| recovery.get("state"))
        .and_then(serde_json::Value::as_str)
    {
        Some("recovered") => git_safety_path(resource, Path::new(&resource.path))
            .is_some_and(|workspace| recovered_workspace_matches(resource, &workspace)),
        Some("explicitly_ephemeral") => resource.ephemeral,
        Some("authoritative_checkout_absent") => {
            !resource.plan_id.is_empty()
                && git_safety_path(resource, Path::new(&resource.path)).is_none()
        }
        _ => false,
    }
}

fn recover_authoritative_workspace(
    resource: &ControllerScratchResource,
    artifact_root: &Path,
) -> serde_json::Value {
    recover_authoritative_workspace_inner(resource, artifact_root).unwrap_or_else(|error| {
        serde_json::json!({
            "state": "recovery_failed",
            "message": error.message,
        })
    })
}

/// Total size of the untracked files a recovery patch may carry. Tracked
/// changes and commits are always preserved; untracked files beyond this bound
/// (typically build output and vendored trees) are listed in the recovery
/// evidence instead of being archived at near-workspace size (#18395).
const RECOVERY_UNTRACKED_BYTE_LIMIT: u64 = 4 * 1024 * 1024;

/// Omitted untracked paths named inline in the recovery record; the complete
/// list is written beside the patches.
const RECOVERY_OMITTED_INLINE_LIMIT: usize = 50;

/// Untracked files a recovery patch left out because they exceeded
/// [`RECOVERY_UNTRACKED_BYTE_LIMIT`], sorted by path.
#[derive(Debug, Default, PartialEq, Eq)]
struct OmittedUntracked {
    paths: Vec<String>,
    bytes: u64,
}

impl OmittedUntracked {
    fn listing(&self) -> Vec<u8> {
        let mut listing = Vec::new();
        for path in &self.paths {
            listing.extend_from_slice(path.as_bytes());
            listing.push(b'\n');
        }
        listing
    }
}

/// Capture the worktree on top of HEAD without changing the real index
/// (including any staged/unstaged split). Untracked files are bounded by
/// [`RECOVERY_UNTRACKED_BYTE_LIMIT`].
fn recovery_patch(workspace: &Path) -> Result<(Vec<u8>, OmittedUntracked)> {
    let (mut patches, omitted) = recovery_patches(workspace, &["HEAD"])?;
    Ok((patches.remove(0), omitted))
}

/// Stage tracked changes plus the untracked files that fit the bound in a
/// private index, and diff it against each of `bases`.
fn recovery_patches(workspace: &Path, bases: &[&str]) -> Result<(Vec<Vec<u8>>, OmittedUntracked)> {
    let index = homeboy_core::git::private_index(workspace)?;
    let env = vec![(
        "GIT_INDEX_FILE".to_string(),
        index.path().display().to_string(),
    )];
    let real_index = git::run_git(
        workspace,
        &["rev-parse", "--git-path", "index"],
        "resolve worktree index",
    )?;
    let real_index = workspace.join(real_index.trim());
    // Keep the stat cache so add only re-hashes changed files. Git resolves
    // the per-worktree index for linked worktrees as well as normal checkouts.
    match fs::copy(&real_index, index.path()) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            git::run_git_with_env(
                workspace,
                &["read-tree", "HEAD"],
                "initialize recovery index",
                &env,
            )?;
        }
        Err(error) => {
            return Err(Error::internal_io(
                error.to_string(),
                Some(format!("copy recovery index from {}", real_index.display())),
            ));
        }
    }
    git::run_git_with_env(
        workspace,
        &["add", "-u", "--", "."],
        "stage recovery tracked changes",
        &env,
    )?;
    let omitted = stage_bounded_untracked(workspace, &env)?;
    let patches = bases
        .iter()
        .map(|base| {
            git::run_git_bytes_with_env(
                workspace,
                &[
                    "diff",
                    "--cached",
                    "--binary",
                    "--full-index",
                    "--find-renames",
                    base,
                    "--",
                    ".",
                ],
                "capture recovery patch",
                &env,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((patches, omitted))
}

/// Stage the smallest non-ignored untracked files first until the next one
/// would exceed the bound, so source files beside a large build tree are kept.
/// Everything left out is returned so it can be reported, never dropped
/// silently.
fn stage_bounded_untracked(workspace: &Path, env: &[(String, String)]) -> Result<OmittedUntracked> {
    let listing = git::run_git_with_env(
        workspace,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ],
        "list recovery untracked files",
        env,
    )?;
    let mut untracked: Vec<(u64, String)> = listing
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(|path| {
            // An embedded repository is listed as `dir/` and staged as a
            // gitlink, which carries no file bytes.
            let bytes = if path.ends_with('/') {
                0
            } else {
                fs::symlink_metadata(workspace.join(path)).map_or(0, |metadata| metadata.len())
            };
            (bytes, path.to_string())
        })
        .collect();
    untracked.sort();
    let mut included = Vec::new();
    let mut included_bytes = 0u64;
    let mut omitted = OmittedUntracked::default();
    for (bytes, path) in untracked {
        if included_bytes.saturating_add(bytes) <= RECOVERY_UNTRACKED_BYTE_LIMIT {
            included_bytes += bytes;
            included.push(format!(":(literal){path}"));
        } else {
            omitted.bytes += bytes;
            omitted.paths.push(path);
        }
    }
    omitted.paths.sort();
    for chunk in included.chunks(512) {
        let mut args = vec!["add", "--"];
        args.extend(chunk.iter().map(String::as_str));
        git::run_git_with_env(workspace, &args, "stage recovery untracked files", env)?;
    }
    Ok(omitted)
}

fn omitted_untracked_evidence(omitted: &OmittedUntracked) -> serde_json::Value {
    serde_json::json!({
        "count": omitted.paths.len(),
        "bytes": omitted.bytes,
        "byte_limit": RECOVERY_UNTRACKED_BYTE_LIMIT,
        "paths": omitted.paths.iter().take(RECOVERY_OMITTED_INLINE_LIMIT).collect::<Vec<_>>(),
        "paths_truncated": omitted.paths.len() > RECOVERY_OMITTED_INLINE_LIMIT,
    })
}

fn recover_authoritative_workspace_inner(
    resource: &ControllerScratchResource,
    artifact_root: &Path,
) -> Result<serde_json::Value> {
    if resource.ephemeral {
        return Ok(serde_json::json!({ "state": "explicitly_ephemeral" }));
    }
    let root = Path::new(&resource.path);
    let Some(workspace) = git_safety_path(resource, root) else {
        return Ok(serde_json::json!({
            "state": if resource.plan_id.is_empty() {
                "authoritative_checkout_unknown"
            } else {
                "authoritative_checkout_absent"
            },
        }));
    };
    let status = git::run_git(&workspace, &["status", "--porcelain=v1"], "git status")?;
    let staged = git::run_git(&workspace, &["ls-files", "--stage"], "git ls-files --stage")?;
    if staged.lines().any(|line| line.starts_with("160000 ")) {
        return Ok(serde_json::json!({
            "state": "submodules_retained",
            "workspace": workspace,
        }));
    }
    let head = git::run_git(&workspace, &["rev-parse", "HEAD"], "git rev-parse HEAD")?;
    let head = head.trim();
    let base = resource.base_sha.as_deref().unwrap_or(head);
    // Both patches restore onto their base the commits, tracked changes, and
    // the untracked files within the bound. Anything omitted is listed.
    let (mut patches, omitted) = recovery_patches(&workspace, &["HEAD", base])?;
    let candidate_patch = patches.pop().unwrap_or_default();
    let patch = patches.pop().unwrap_or_default();
    let recovery_root = lease_recovery_dir(resource, artifact_root);
    fs::create_dir_all(&recovery_root).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("create {}", recovery_root.display())),
        )
    })?;
    let patch_path = recovery_root.join("tracked-changes.patch");
    fs::write(&patch_path, &patch).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(format!("write {}", patch_path.display())),
        )
    })?;
    let candidate_path = recovery_root.join("candidate.patch");
    fs::write(&candidate_path, &candidate_patch).map_err(|error| {
        Error::internal_io(error.to_string(), Some("write candidate patch".to_string()))
    })?;
    let commits = git::run_git_bytes_with_env(
        &workspace,
        &[
            "format-patch",
            "--stdout",
            "--binary",
            &format!("{base}..{head}"),
        ],
        "preserve candidate commits",
        &[],
    )?;
    let commits_path = recovery_root.join("commits.patch");
    fs::write(&commits_path, &commits).map_err(|error| {
        Error::internal_io(error.to_string(), Some("write commit patches".to_string()))
    })?;
    let omitted_listing = omitted.listing();
    let omitted_path = recovery_root.join("omitted-untracked.txt");
    if !omitted.paths.is_empty() {
        fs::write(&omitted_path, &omitted_listing).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("write omitted untracked listing".to_string()),
            )
        })?;
    }
    // Flush artifacts before recording authority to delete the only checkout.
    let mut artifacts = vec![&patch_path, &candidate_path, &commits_path];
    if !omitted.paths.is_empty() {
        artifacts.push(&omitted_path);
    }
    for path in artifacts {
        fs::File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(format!("sync {}", path.display())))
            })?;
    }
    let mut recovery = serde_json::json!({
        "candidate_patch": {"path": candidate_path, "sha256": sha256(&candidate_patch)},
        "commits_patch": {"path": commits_path, "sha256": sha256(&commits)},
        "candidate_base": base,
        "state": "recovered",
        "workspace": workspace,
        "head": head,
        "status": status,
        "patch": {
            "path": patch_path,
            "sha256": sha256(&patch),
        },
    });
    if let Some(base) = resource.base_sha.as_deref() {
        recovery["base"] = serde_json::json!(base);
    }
    // Partial preservation is explicit: the record names what was left out.
    recovery["partial"] = serde_json::json!(!omitted.paths.is_empty());
    if !omitted.paths.is_empty() {
        let mut evidence = omitted_untracked_evidence(&omitted);
        evidence["list"] = serde_json::json!({
            "path": omitted_path,
            "sha256": sha256(&omitted_listing),
        });
        recovery["omitted_untracked"] = evidence;
    }
    // Committed work is preserved in exactly one of three ways, and the
    // bundle carries only what nothing else already holds (#15052).
    if head_is_remote_reachable(&workspace, head)? {
        recovery["head_remote_reachable"] = serde_json::json!(true);
    } else if resource.base_sha.as_deref() != Some(head) {
        // `<base>..HEAD` is the attempt's own commits, restorable onto a
        // checkout of the base. Only a resource with no recorded base bundles
        // all of HEAD.
        let revisions = resource
            .base_sha
            .as_deref()
            .map_or_else(|| "HEAD".to_string(), |base| format!("{base}..HEAD"));
        let bundle_path = recovery_root.join("workspace.bundle");
        let bundle_arg = bundle_path.display().to_string();
        git::run_git(
            &workspace,
            &git::bounded_pack_args(["bundle", "create", &bundle_arg, &revisions]),
            "git bundle create",
        )?;
        recovery["bundle"] = serde_json::json!({
            "path": bundle_path,
            "sha256": file_sha256(&bundle_path)?,
        });
    }
    // Flush the bundle and directory entries as well as patch contents before
    // the index can authorize removal of this checkout.
    if let Some(path) = recovery
        .pointer("/bundle/path")
        .and_then(serde_json::Value::as_str)
    {
        fs::File::open(path)
            .and_then(|file| file.sync_all())
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some("sync recovery bundle".to_string()))
            })?;
    }
    fs::File::open(&recovery_root)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("sync recovery directory".to_string()),
            )
        })?;
    Ok(recovery)
}

/// Whether every commit reachable from `head` is already reachable from a
/// remote-tracking ref, so the commits outlive this checkout without a bundle.
fn head_is_remote_reachable(workspace: &Path, head: &str) -> Result<bool> {
    let unreachable = git::run_git(
        workspace,
        &["rev-list", "--count", head, "--not", "--remotes"],
        "git rev-list commits absent from remote-tracking refs",
    )?;
    Ok(unreachable.trim() == "0")
}

fn recovery_artifact_matches(
    artifact: &serde_json::Value,
    digest: impl FnOnce(&Path) -> Option<String>,
) -> bool {
    artifact["path"]
        .as_str()
        .zip(artifact["sha256"].as_str())
        .is_some_and(|(path, expected)| digest(Path::new(path)).as_deref() == Some(expected))
}

fn complete_recovery_artifacts(resource: &ControllerScratchResource) -> bool {
    let Some(recovery) = resource
        .terminal_evidence
        .as_ref()
        .and_then(|evidence| evidence.get("workspace_recovery"))
        .filter(|recovery| recovery["state"] == "recovered" && recovery["partial"] == false)
    else {
        return false;
    };
    recovery_artifact_matches(&recovery["patch"], |path| {
        orphaned_worktree::evidence_digest(resource, path)
    }) && [
        "/candidate_patch",
        "/commits_patch",
        "/bundle",
        "/omitted_untracked/list",
    ]
    .into_iter()
    .filter_map(|pointer| recovery.pointer(pointer))
    .all(|artifact| {
        recovery_artifact_matches(artifact, |path| {
            orphaned_worktree::evidence_digest(resource, path)
        })
    })
}

/// Whether the recorded recovery still describes this checkout exactly, so the
/// checkout holds nothing the recovery does not. Accepts every recovery form:
/// a bundle of the commits, a HEAD reachable from a remote-tracking ref, or a
/// HEAD equal to the recorded base. Any failure to prove it answers `false`,
/// which retains the checkout.
fn recovered_workspace_matches(resource: &ControllerScratchResource, workspace: &Path) -> bool {
    let Some(recovery) = resource
        .terminal_evidence
        .as_ref()
        .and_then(|evidence| evidence.get("workspace_recovery"))
        .filter(|recovery| recovery["state"] == "recovered")
    else {
        return false;
    };
    let field = |pointer: &str| {
        recovery
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
    };
    let (Some(expected_head), Some(patch_path), Some(patch_sha256)) =
        (field("/head"), field("/patch/path"), field("/patch/sha256"))
    else {
        return false;
    };
    for key in ["candidate_patch", "commits_patch"] {
        if let Some(artifact) = recovery.get(key) {
            if !recovery_artifact_matches(artifact, |path| file_sha256(path).ok()) {
                return false;
            }
        }
    }
    let commits_preserved = match recovery.get("bundle") {
        Some(artifact) => recovery_artifact_matches(artifact, |path| file_sha256(path).ok()),
        // A remote-tracking ref can be pruned after recovery, so reachability
        // is proved again rather than trusted from the record.
        None if recovery["head_remote_reachable"] == true => {
            head_is_remote_reachable(workspace, expected_head).unwrap_or(false)
        }
        None => field("/base") == Some(expected_head),
    };
    let expected_status = recovery.get("status").and_then(serde_json::Value::as_str);
    let current_head = git::run_git(workspace, &["rev-parse", "HEAD"], "git rev-parse HEAD").ok();
    let current_status = git::run_git(workspace, &["status", "--porcelain=v1"], "git status").ok();
    let current_patch = recovery_patch(workspace).ok();
    // The omitted set is part of what the record describes: a file that
    // crosses the bound in either direction requires fresh preservation.
    let omitted_matches = |omitted: &OmittedUntracked| match recovery.get("omitted_untracked") {
        None => omitted.paths.is_empty(),
        Some(recorded) => {
            recorded["bytes"].as_u64() == Some(omitted.bytes)
                && recorded
                    .pointer("/list/sha256")
                    .and_then(serde_json::Value::as_str)
                    == Some(sha256(&omitted.listing()).as_str())
                && recorded
                    .pointer("/list/path")
                    .and_then(serde_json::Value::as_str)
                    .zip(
                        recorded
                            .pointer("/list/sha256")
                            .and_then(serde_json::Value::as_str),
                    )
                    .is_some_and(|(path, expected)| {
                        file_sha256(Path::new(path)).ok().as_deref() == Some(expected)
                    })
        }
    };

    commits_preserved
        && Some(expected_head) == current_head.as_deref().map(str::trim)
        && expected_status == current_status.as_deref()
        && current_patch.as_ref().is_some_and(|(patch, omitted)| {
            sha256(patch) == patch_sha256 && omitted_matches(omitted)
        })
        && file_sha256(Path::new(patch_path)).ok().as_deref() == Some(patch_sha256)
}

use homeboy_engine_primitives::content_hash::{sha256_file as file_sha256, sha256_hex as sha256};

const LEASE_CURSOR_PREFIX: &str = "controller-scratch:";
const LEASE_START_CURSOR: &str = "controller-scratch:start";
const RECOVERY_CURSOR_PREFIX: &str = "controller-scratch-recovery:";
const TREE_CURSOR_PREFIX: &str = "controller-scratch-trees:";

/// A lease's place in the cleanup walk: oldest creation time first, with the
/// path digest as a deterministic tie-breaker.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LeasePosition {
    created_at: String,
    digest: String,
}

impl LeasePosition {
    fn of(resource: &ControllerScratchResource) -> Self {
        Self {
            created_at: resource.created_at.clone(),
            digest: sha256(resource.path.as_bytes()),
        }
    }

    fn cursor(&self) -> String {
        format!("{LEASE_CURSOR_PREFIX}{}@{}", self.digest, self.created_at)
    }

    fn parse(cursor: &str) -> Option<Self> {
        let (digest, created_at) = cursor.strip_prefix(LEASE_CURSOR_PREFIX)?.split_once('@')?;
        (digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()))
        .then(|| Self {
            created_at: created_at.to_string(),
            digest: digest.to_string(),
        })
    }
}

/// The cursor the last cursorless apply stopped at, in the lease or recovery
/// walk. It lives beside the index so that advancing it does not rewrite every
/// row. A missing or unreadable position restarts the walk.
fn read_walk_position(index_path: &Path) -> Option<String> {
    fs::read_to_string(walk_position_path(index_path))
        .ok()
        .filter(|cursor| {
            cursor == LEASE_START_CURSOR
                || cursor.starts_with(RECOVERY_CURSOR_PREFIX)
                || cursor.starts_with(TREE_CURSOR_PREFIX)
                || LeasePosition::parse(cursor).is_some()
        })
}

fn write_walk_position(index_path: &Path, cursor: Option<&str>) -> Result<()> {
    write_atomically(
        &walk_position_path(index_path),
        cursor.unwrap_or_default().as_bytes(),
    )
}

fn walk_position_path(index_path: &Path) -> PathBuf {
    index_path.with_extension("walk")
}

fn cleanup_page_command(options: ControllerScratchCleanupOptions, cursor: Option<&str>) -> String {
    match cursor {
        Some(cursor) => format!(
            "{} --cursor {}",
            cleanup_command(options),
            posix_quote_arg(cursor)
        ),
        None => cleanup_command(options),
    }
}

fn scratch_recovery_command(resource: &ControllerScratchResource) -> Option<String> {
    (resource.lifecycle_state != "active").then(|| {
        "homeboy cleanup --include controller-scratch --apply --older-than-days 0".to_string()
    })
}

fn is_git_checkout(path: &Path) -> bool {
    git::run_git(
        path,
        &["rev-parse", "--show-toplevel"],
        "git rev-parse top-level",
    )
    .ok()
    .and_then(|top_level| PathBuf::from(top_level.trim()).canonicalize().ok())
    .zip(path.canonicalize().ok())
    .is_some_and(|(top_level, path)| top_level == path)
}

/// Best-effort accounting, separate from lifecycle and deletion decisions.
/// Bound both a single large tree and the total work spent on one inventory.
struct ScratchSizing {
    deadline: Instant,
    remaining_entries: usize,
}

impl ScratchSizing {
    fn new(deadline: Option<Instant>) -> Self {
        let ceiling = Instant::now() + std::time::Duration::from_secs(2);
        Self {
            deadline: deadline.map_or(ceiling, |end| end.min(ceiling)),
            remaining_entries: 250_000,
        }
    }

    fn measure(&mut self, path: &Path) -> Option<u64> {
        self.measure_tree(path).map(|(bytes, _)| bytes)
    }

    fn measure_tree(&mut self, path: &Path) -> Option<(u64, u64)> {
        let deadline = self
            .deadline
            .min(Instant::now() + std::time::Duration::from_millis(500));
        let mut seen = std::collections::HashSet::new();
        let bytes = path_size(path, deadline, &mut self.remaining_entries, &mut seen)?;
        Some((bytes, seen.len() as u64))
    }
}

/// Entries that vanish mid-walk count as zero; an incomplete walk never
/// produces a byte estimate. Symlinks are measured without following them.
fn path_size(
    path: &Path,
    deadline: Instant,
    remaining_entries: &mut usize,
    seen: &mut std::collections::HashSet<(u64, u64)>,
) -> Option<u64> {
    if *remaining_entries == 0 || Instant::now() >= deadline {
        return None;
    }
    *remaining_entries -= 1;
    #[cfg(test)]
    tests::SIZE_WALK_CALLS.with(|calls| calls.set(calls.get() + 1));
    let vanished = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if vanished(&error) => return Some(0),
        Err(_) => return None,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        seen.insert((metadata.dev(), metadata.ino()));
    }
    #[cfg(not(unix))]
    seen.insert((0, *remaining_entries as u64));
    if !metadata.is_dir() {
        return Some(metadata.len());
    }
    let mut entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if vanished(&error) => return Some(0),
        Err(_) => return None,
    };
    entries.try_fold(metadata.len(), |total, entry| match entry {
        Ok(entry) => Some(total + path_size(&entry.path(), deadline, remaining_entries, seen)?),
        Err(error) if vanished(&error) => Some(total),
        Err(_) => None,
    })
}

fn index_path() -> Result<PathBuf> {
    Ok(paths::controller_scratch_store()?.join("resources.json"))
}

fn with_index_lock<T>(index_path: &Path, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let lock_path = index_path.with_extension("lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(format!("create {}", parent.display())),
            )
        })?;
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    let opened = match options.open(&lock_path) {
        // A full filesystem cannot create the lock file but can link one, and
        // the index is the only file sure to exist. The lock's bytes are never
        // read or written, and index writes replace the index's own name.
        Err(error) if homeboy_core::error::io_error_is_storage_exhausted(&error) => {
            match fs::hard_link(index_path, &lock_path) {
                Err(link) if link.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
                _ => options.open(&lock_path),
            }
        }
        opened => opened,
    };
    let file = opened.map_err(|error| {
        Error::internal_io(error.to_string(), Some(lock_path.display().to_string()))
    })?;
    let _guard = ControllerScratchIndexLock::lock(file)?;
    operation()
}

struct ControllerScratchIndexLock {
    file: File,
}

impl ControllerScratchIndexLock {
    #[cfg(unix)]
    fn lock(file: File) -> Result<Self> {
        use std::os::fd::AsRawFd;

        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(Error::internal_io(
                std::io::Error::last_os_error().to_string(),
                Some("lock controller scratch index".to_string()),
            ));
        }
        Ok(Self { file })
    }

    #[cfg(not(unix))]
    fn lock(file: File) -> Result<Self> {
        Ok(Self { file })
    }
}

impl Drop for ControllerScratchIndexLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

fn read_index_unlocked() -> Result<ControllerScratchIndex> {
    read_index_at_unlocked(&index_path()?)
}

fn read_index_at_unlocked(path: &Path) -> Result<ControllerScratchIndex> {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|error| {
            Error::internal_json(error.to_string(), Some(path.display().to_string()))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ControllerScratchIndex {
            schema: schema(),
            resources: Vec::new(),
        }),
        Err(error) => Err(Error::internal_io(
            error.to_string(),
            Some(path.display().to_string()),
        )),
    }
}

/// A controller using an older non-atomic writer can expose transient partial
/// bytes even while this process holds the index lock. Retry once before
/// classifying the durable index as malformed.
fn read_or_recover_index_at_unlocked(path: &Path) -> Result<ControllerScratchIndex> {
    let raw = read_index_bytes(path)?;
    let first_error = match serde_json::from_str(&raw) {
        Ok(index) => return Ok(index),
        Err(error) => error,
    };
    let retried_raw = read_index_bytes(path)?;
    match serde_json::from_str(&retried_raw) {
        Ok(index) => Ok(index),
        Err(retried_error) => {
            if let Ok(document) = serde_json::from_str::<serde_json::Value>(&retried_raw) {
                return salvage_compatible_resources(path, document, &retried_error.to_string());
            }
            let quarantine_path = preserve_index_bytes(path, "corrupt")?;
            eprintln!(
                "Homeboy quarantined syntactically invalid controller scratch index {} to {} after two reads; first parse error: {}; retry parse error: {}; allocating a fresh scratch root",
                path.display(),
                quarantine_path.display(),
                first_error,
                retried_error
            );
            Ok(ControllerScratchIndex {
                schema: schema(),
                resources: Vec::new(),
            })
        }
    }
}

fn read_index_bytes(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(raw),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok("{}".to_string()),
        Err(error) => Err(Error::internal_io(
            error.to_string(),
            Some(path.display().to_string()),
        )),
    }
}

fn salvage_compatible_resources(
    path: &Path,
    document: serde_json::Value,
    parse_context: &str,
) -> Result<ControllerScratchIndex> {
    let Some(document) = document.as_object() else {
        return quarantine_incompatible_index(
            path,
            parse_context,
            "top-level JSON value is not an object",
        );
    };
    let Some(resources) = document
        .get("resources")
        .and_then(serde_json::Value::as_array)
    else {
        return quarantine_incompatible_index(
            path,
            parse_context,
            "top-level resources field is not an array",
        );
    };
    let mut compatible_resources = Vec::with_capacity(resources.len());
    let mut incompatible_count = 0;
    for resource in resources {
        match serde_json::from_value(resource.clone()) {
            Ok(resource) => compatible_resources.push(resource),
            Err(_) => incompatible_count += 1,
        }
    }
    let preserved_path = preserve_index_bytes(path, "incompatible")?;
    eprintln!(
        "Homeboy salvaged {} compatible controller scratch resources from {} after typed parse failure ({} incompatible resource(s); context: {}); preserved original bytes at {}",
        compatible_resources.len(),
        path.display(),
        incompatible_count,
        parse_context,
        preserved_path.display()
    );
    Ok(ControllerScratchIndex {
        schema: document
            .get("schema")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(schema),
        resources: compatible_resources,
    })
}

fn quarantine_incompatible_index(
    path: &Path,
    parse_context: &str,
    shape_context: &str,
) -> Result<ControllerScratchIndex> {
    let quarantine_path = preserve_index_bytes(path, "incompatible")?;
    eprintln!(
        "Homeboy quarantined controller scratch index {} to {} because it is syntactically valid but structurally incompatible ({}; parse context: {}); allocating a fresh scratch root",
        path.display(),
        quarantine_path.display(),
        shape_context,
        parse_context
    );
    Ok(ControllerScratchIndex {
        schema: schema(),
        resources: Vec::new(),
    })
}

fn preserve_index_bytes(path: &Path, classification: &str) -> Result<PathBuf> {
    let preserved_path = path.with_file_name(format!(
        "{}.{}-{}",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("resources.json"),
        classification,
        uuid::Uuid::new_v4()
    ));
    fs::rename(path, &preserved_path).map_err(|error| {
        Error::internal_io(
            format!(
                "could not preserve controller scratch index {} at {}: {}",
                path.display(),
                preserved_path.display(),
                error
            ),
            Some(path.display().to_string()),
        )
    })?;
    Ok(preserved_path)
}

/// Accept a failed write of index state that no deletion relies on.
///
/// A full filesystem must not end the pass that frees it. What is lost is only
/// the resume position and the record of removals already made; the next pass
/// walks again and skips leases whose paths are gone.
fn unless_full(path: &Path, written: Result<()>) -> Result<()> {
    match written {
        Err(error) if error.is_storage_exhausted() => {
            homeboy_core::log_status!(
                "cleanup",
                "controller scratch index not updated, filesystem is full: {}",
                path.display()
            );
            Ok(())
        }
        result => result,
    }
}

fn write_index_at_unlocked(path: &Path, index: &ControllerScratchIndex) -> Result<()> {
    let raw = serde_json::to_vec_pretty(index)
        .map_err(|error| Error::internal_json(error.to_string(), None))?;
    write_atomically(path, &raw)
}

fn write_atomically(path: &Path, raw: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            Error::internal_io(error.to_string(), Some(parent.display().to_string()))
        })?;
    }
    #[cfg(test)]
    tests::fail_exhausted_index_write()?;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&temporary, raw).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        Error::internal_io(error.to_string(), None)
    })?;
    fs::rename(&temporary, path).map_err(|error| Error::internal_io(error.to_string(), None))
}
fn schema() -> String {
    CONTROLLER_SCRATCH_SCHEMA.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allocate_at(
        data_root: &Path,
        run_id: &str,
        plan_id: &str,
        task_id: &str,
        attempt: u32,
    ) -> ControllerScratchAllocation {
        allocate_attempt_at_roots(
            run_id,
            plan_id,
            task_id,
            attempt,
            data_root.join("controller-scratch/attempts"),
            data_root.join("controller-scratch/resources.json"),
        )
        .expect("allocate scratch")
    }

    /// The working-tree half of `git_dirty_or_unpushed`, without the
    /// upstream/reachability half that a bare test repository cannot answer.
    fn git_dirty_or_unpushed_status_only(path: &Path) -> bool {
        let status = git::run_git(
            path,
            &["status", "--porcelain=v1", "--ignored"],
            "git status",
        )
        .expect("status");
        status
            .lines()
            .any(|line| !line.trim().is_empty() && !line.starts_with("!! "))
    }

    fn read_index_at(data_root: &Path) -> ControllerScratchIndex {
        read_index_at_unlocked(&data_root.join("controller-scratch/resources.json"))
            .expect("scratch index")
    }

    fn write_index_at(data_root: &Path, index: &ControllerScratchIndex) {
        write_index_at_unlocked(&data_root.join("controller-scratch/resources.json"), index)
            .expect("write scratch index");
    }

    fn observation_store() -> (tempfile::TempDir, ObservationStore) {
        let root = tempfile::tempdir().expect("observation root");
        let store = ObservationStore::open_initialized_at(root.path().join("homeboy.sqlite"))
            .expect("observation store");
        (root, store)
    }

    fn cleanup_reason(
        observation: &ObservationStore,
        resource: &ControllerScratchResource,
        path: &Path,
        retention_override_seconds: Option<i64>,
    ) -> Option<String> {
        cleanup_block_reason_with_observation(
            observation,
            resource,
            path,
            chrono::Utc::now(),
            retention_override_seconds,
            std::time::Duration::ZERO,
        )
        .expect("cleanup eligibility")
    }

    fn cleanup_at(
        data_root: &Path,
        observation: &ObservationStore,
        options: ControllerScratchCleanupOptions,
    ) -> ControllerScratchCleanupOutput {
        cleanup_at_index(
            &data_root.join("controller-scratch/resources.json"),
            observation,
            &test_recovery_retention(data_root),
            options,
            None,
            None,
        )
        .expect("cleanup")
    }

    /// Recoveries land under `<data_root>/artifacts`, matching the artifact
    /// root `finalize_run_at_roots` is given, with the default 14-day window.
    fn test_recovery_retention(data_root: &Path) -> RecoveryRetention {
        RecoveryRetention {
            artifact_root: data_root.join("artifacts"),
            min_age: std::time::Duration::from_secs(14 * 86_400),
            released_min_age: std::time::Duration::ZERO,
            trees: Default::default(),
        }
    }

    fn resource(path: &Path, root: &Path) -> ControllerScratchResource {
        ControllerScratchResource {
            path: path.display().to_string(),
            run_id: "missing-terminal-run".to_string(),
            plan_id: "test-plan".to_string(),
            task_id: "task-1".to_string(),
            attempt: 0,
            root_bound: root.display().to_string(),
            owner_pid: u32::MAX,
            lifecycle_state: "active".to_string(),
            lease_id: "test-lease".to_string(),
            size_bytes: None,
            reconstructable: true,
            ephemeral: false,
            source_ref: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            finalized_at: Some(chrono::Utc::now().to_rfc3339()),
            terminal_reason: None,
            terminal_evidence: None,
            interrupted_at: None,
            git_worktree: None,
            dependency_trees: None,
            base_sha: None,
        }
    }

    thread_local! {
        pub(super) static SIZE_WALK_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn cleanup_retained_sizes_use_metadata_without_walking() {
        let data_root = tempfile::tempdir().unwrap();
        let (_observation_root, observation) = observation_store();
        let mut resources = Vec::new();
        for (position, size_bytes) in [Some(37), Some(0), None].into_iter().enumerate() {
            let allocation = allocate_attempt_at(
                data_root.path(),
                "retained-size",
                "plan",
                "task",
                position as u32,
            )
            .unwrap();
            fs::write(allocation.path.join("data"), "not the recorded size").unwrap();
            let mut retained = resource(&allocation.path, &allocation.path);
            retained.owner_pid = std::process::id();
            retained.size_bytes = size_bytes;
            resources.push(retained);
        }
        // Old rows must remain readable, with an explicitly unknown size.
        let mut legacy = serde_json::to_value(&resources[0]).unwrap();
        legacy.as_object_mut().unwrap().remove("size_bytes");
        assert_eq!(
            serde_json::from_value::<ControllerScratchResource>(legacy)
                .unwrap()
                .size_bytes,
            None
        );
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                resources,
                ..Default::default()
            },
        );
        for apply in [false, true] {
            SIZE_WALK_CALLS.with(|calls| calls.set(0));
            let output = cleanup_at(
                data_root.path(),
                &observation,
                ControllerScratchCleanupOptions {
                    apply,
                    limit: 10,
                    full: true,
                    retention_override_seconds: None,
                },
            );
            let reason = "owner process is still running";
            assert_eq!(output.retained_bytes_by_reason.get(reason), Some(&37));
            assert_eq!(
                output.retained_unknown_bytes_count_by_reason.get(reason),
                Some(&1)
            );
            assert_eq!(output.skipped_count, 3);
            assert_eq!(output.applied_count, 0);
            SIZE_WALK_CALLS
                .with(|calls| assert_eq!(calls.get(), 0, "retained trees must not be inventoried"));
        }
    }

    /// Owner, run and attempt-workspace guards decide eligibility; the
    /// retention override and harvested evidence never relax a live guard.
    #[test]
    fn cleanup_block_reason_guards_live_owners_runs_and_dirty_attempt_workspaces() {
        let harvested = serde_json::json!({
            "workspace_recovery": { "state": "explicitly_ephemeral" }
        });
        for (case, override_seconds, expected) in [
            ("live_owner", None, Some("owner process is still running")),
            (
                "live_owner_override",
                Some(0),
                Some("owner process is still running"),
            ),
            ("interrupted_dead_harvested", None, None),
            (
                "interrupted_live_harvested",
                None,
                Some("owner process is still running"),
            ),
            (
                "active_run_stale_pid",
                None,
                Some("owning run is still active"),
            ),
            ("nested_generated_dirty_repo", Some(0), None),
            (
                "dirty_attempt_workspace",
                Some(0),
                Some("git checkout has dirty or unpushed state"),
            ),
        ] {
            let (_observation_root, observation) = observation_store();
            let root = tempfile::tempdir().expect("root");
            let scratch = root.path().join("scratch");
            fs::create_dir(&scratch).expect("scratch");
            let mut resource = resource(&scratch, root.path());
            match case {
                "live_owner" => resource.owner_pid = std::process::id(),
                "live_owner_override" => {
                    resource.lifecycle_state = "released".to_string();
                    resource.owner_pid = std::process::id();
                }
                "interrupted_dead_harvested" | "interrupted_live_harvested" => {
                    resource.lifecycle_state = "interrupted".to_string();
                    resource.ephemeral = true;
                    resource.terminal_evidence = Some(harvested.clone());
                    if case == "interrupted_live_harvested" {
                        resource.owner_pid = std::process::id();
                    }
                }
                "active_run_stale_pid" => {
                    resource.run_id = observation
                        .start_run(
                            homeboy_core::observation::NewRunRecordBuilder::new("test").build(),
                        )
                        .expect("running run")
                        .id;
                    resource.finalized_at = None;
                }
                _ => {
                    let nested = scratch.join(if case == "dirty_attempt_workspace" {
                        "workspace"
                    } else {
                        "generated-repo"
                    });
                    fs::create_dir_all(&nested).expect("nested repo");
                    run_git(&nested, &["init", "-b", "main"]);
                    fs::write(nested.join("untracked.txt"), "dirty").expect("dirty file");
                    resource.plan_id = "scheduler-plan".to_string();
                    resource.lifecycle_state = "released".to_string();
                }
            }

            assert_eq!(
                cleanup_reason(&observation, &resource, &scratch, override_seconds).as_deref(),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn terminal_or_missing_run_with_dead_active_lease_is_derived_orphaned_without_a_write() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let scratch = root.path().join("scratch");
        fs::create_dir(&scratch).expect("scratch");
        let mut fixture = resource(&scratch, root.path());
        fixture.finalized_at = Some(chrono::Utc::now().to_rfc3339());
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![fixture],
            },
        );

        // Inside the orphaned window: skipped, and the durable row stays
        // exactly as its owner wrote it — derivation persists nothing.
        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(output.candidate_count, 0);
        assert_eq!(
            output
                .skipped
                .iter()
                .find(|skipped| skipped.path == scratch.display().to_string())
                .expect("scratch skip")
                .reason,
            "terminal or missing run has a dead active lease owner; orphaned retention has started"
        );
        let stored = read_index_at(data_root.path())
            .resources
            .into_iter()
            .next()
            .expect("resource");
        assert_eq!(stored.lifecycle_state, "active");
        assert_eq!(stored.terminal_reason, None);
        assert!(stored.interrupted_at.is_none());

        // Aged past the orphaned window (measured from the recorded
        // finalization): eligible on the very first pass, with no persisted
        // transition required.
        let mut aged = resource(&scratch, root.path());
        aged.finalized_at = Some((chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339());
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![aged],
            },
        );
        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(output.candidate_count, 1);
    }

    /// The derivation contract: an owner-side record wins as written, a
    /// terminal observation proves an interruption aged from the run's own
    /// finish time, and an `active` lease no owner ever claimed is orphaned.
    #[test]
    fn effective_lifecycle_is_derived_without_writes() {
        let root = tempfile::tempdir().expect("root");
        let scratch = root.path().join("scratch");
        fs::create_dir(&scratch).expect("scratch");
        let finished_at = "2026-01-01T00:00:00+00:00";
        let terminal_run = homeboy_core::observation::RunRecord {
            finished_at: Some(finished_at.to_string()),
            status: "pass".to_string(),
            ..Default::default()
        };

        let mut released = resource(&scratch, root.path());
        released.lifecycle_state = "released".to_string();
        assert_eq!(
            effective_lifecycle(&released, None),
            ("released", released.finalized_at.as_deref())
        );

        let mut interrupted = resource(&scratch, root.path());
        interrupted.lifecycle_state = "interrupted".to_string();
        assert_eq!(
            effective_lifecycle(&interrupted, Some(&terminal_run)),
            ("interrupted", interrupted.finalized_at.as_deref())
        );

        let mut unclaimed = resource(&scratch, root.path());
        unclaimed.lifecycle_state = "active".to_string();
        let unclaimed_finalized_at = unclaimed.finalized_at.clone();
        unclaimed.finalized_at = None;
        assert_eq!(effective_lifecycle(&unclaimed, None), ("orphaned", None));
        assert_eq!(
            effective_lifecycle(&unclaimed, Some(&terminal_run)),
            ("interrupted", Some(finished_at))
        );

        let mut stale_active = resource(&scratch, root.path());
        stale_active.finalized_at = unclaimed_finalized_at;
        assert_eq!(
            effective_lifecycle(&stale_active, None),
            ("orphaned", stale_active.finalized_at.as_deref())
        );

        let mut unfinished = resource(&scratch, root.path());
        unfinished.lifecycle_state = "released".to_string();
        unfinished.finalized_at = None;
        assert_eq!(effective_lifecycle(&unfinished, None), ("released", None));
    }

    /// Retention for a derived interruption ages from the owning run's finish
    /// time, not from the inspection: a lease whose run finished past the
    /// interrupted window is eligible on the first pass, with nothing written.
    #[test]
    fn derived_interrupted_retention_ages_from_the_owning_run_finish_time() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        observation
            .upsert_imported_run(&homeboy_core::observation::RunRecord {
                id: "aged-terminal-run".to_string(),
                kind: "test".to_string(),
                started_at: "2026-01-01T00:00:00+00:00".to_string(),
                finished_at: Some((chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339()),
                status: "pass".to_string(),
                metadata_json: serde_json::json!({}),
                ..Default::default()
            })
            .expect("backdated terminal run");
        let root = tempfile::tempdir().expect("root");
        let scratch = root.path().join("scratch");
        fs::create_dir(&scratch).expect("scratch");
        let mut orphan = resource(&scratch, root.path());
        orphan.run_id = "aged-terminal-run".to_string();
        orphan.finalized_at = None;
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![orphan],
            },
        );

        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: None,
            },
        );

        assert_eq!(output.candidate_count, 1);
        let stored = read_index_at(data_root.path())
            .resources
            .into_iter()
            .next()
            .expect("resource");
        assert_eq!(stored.lifecycle_state, "active");
        assert!(stored.finalized_at.is_none());
    }

    #[test]
    fn retention_summary_is_bounded_and_groups_owners_by_reason() {
        let skipped = (0..=RETENTION_OWNER_SUMMARY_LIMIT)
            .map(|index| {
                (
                    "retention has not expired".to_string(),
                    Some(format!("run-{index:02}")),
                )
            })
            .collect::<Vec<_>>();

        let summary = summarize_retention(
            &skipped,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: usize::MAX,
                full: false,
                retention_override_seconds: None,
            },
        );

        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].resource_count, RETENTION_OWNER_SUMMARY_LIMIT + 1);
        assert_eq!(summary[0].owners.len(), RETENTION_OWNER_SUMMARY_LIMIT);
        assert_eq!(summary[0].additional_owner_count, 1);
        assert_eq!(summary[0].owners[0].run_id, "run-00");
    }

    #[test]
    fn allocation_is_unique_contained_and_durably_indexed() {
        let data_root = tempfile::tempdir().expect("data root");
        let first = allocate_at(data_root.path(), "run-1", "plan-1", "task-1", 1);
        let second = allocate_at(data_root.path(), "run-1", "plan-1", "task-1", 2);
        let index = read_index_at(data_root.path());

        assert_ne!(first.path, second.path);
        assert!(first.path.is_dir());
        assert!(second.path.is_dir());
        let resource = index
            .resources
            .iter()
            .find(|resource| resource.lease_id == first.lease_id)
            .expect("first resource");
        assert!(Path::new(&resource.path).starts_with(&resource.root_bound));
        assert_eq!(resource.run_id, "run-1");
        assert_eq!(resource.plan_id, "plan-1");
        assert_eq!(resource.task_id, "task-1");
        assert_eq!(resource.attempt, 1);
        assert_eq!(resource.lifecycle_state, "active");
        assert_eq!(resource.owner_pid, std::process::id());
        assert!(resource.reconstructable);
        assert!(!resource.created_at.is_empty());
    }

    #[test]
    fn interrupted_ephemeral_git_checkout_is_reclaimable() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let allocation = allocate_at(
            data_root.path(),
            "run-candidate",
            "promotion",
            "candidate",
            1,
        );
        mark_attempt_ephemeral(&allocation).expect("mark ephemeral");
        let output =
            homeboy_test_support::git::GitFixture::new(&allocation.path).execute(&["init"]);
        assert!(output.status.success());
        fs::write(allocation.path.join("candidate.txt"), "candidate\n")
            .expect("write candidate state");
        abandon_attempt_for_test(&allocation).expect("simulate interrupted owner");

        let first = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
        );
        assert_eq!(first.candidate_count, 1);

        let second = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
        );
        assert_eq!(second.applied_count, 1);
        assert!(!allocation.path.exists());
    }

    #[test]
    fn allocation_quarantines_a_malformed_index_and_registers_a_fresh_lease() {
        let data_root = tempfile::tempdir().expect("data root");
        let index_path = data_root.path().join("controller-scratch/resources.json");
        fs::create_dir_all(index_path.parent().expect("index parent")).expect("index parent");
        fs::write(&index_path, "{ stale").expect("malformed index");

        let allocation = allocate_at(data_root.path(), "run-1", "plan-1", "task-1", 2);
        let index = read_index_at(data_root.path());

        assert_eq!(index.resources.len(), 1);
        assert_eq!(index.resources[0].lease_id, allocation.lease_id);
        let quarantined = fs::read_dir(index_path.parent().expect("index parent"))
            .expect("index directory")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with("resources.json.corrupt-"))
            .collect::<Vec<_>>();
        assert_eq!(quarantined.len(), 1);
    }

    #[test]
    fn allocation_salvages_valid_leases_from_a_typed_incompatible_resource() {
        let data_root = tempfile::tempdir().expect("data root");
        let index_path = data_root.path().join("controller-scratch/resources.json");
        fs::create_dir_all(index_path.parent().expect("index parent")).expect("index parent");
        let valid = resource(Path::new("/scratch/valid"), Path::new("/scratch"));
        fs::write(
            &index_path,
            serde_json::json!({
                "schema": CONTROLLER_SCRATCH_SCHEMA,
                "resources": [
                    valid,
                    { "path": 42 }
                ]
            })
            .to_string(),
        )
        .expect("typed incompatible index");

        let allocation = allocate_at(data_root.path(), "run-1", "plan-1", "task-1", 2);
        let index = read_index_at(data_root.path());

        assert_eq!(index.resources.len(), 2);
        assert!(index
            .resources
            .iter()
            .any(|resource| resource.lease_id == "test-lease"));
        assert!(index
            .resources
            .iter()
            .any(|resource| resource.lease_id == allocation.lease_id));
        let preserved = fs::read_dir(index_path.parent().expect("index parent"))
            .expect("index directory")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with("resources.json.incompatible-"))
            .collect::<Vec<_>>();
        assert_eq!(preserved.len(), 1);
    }

    #[test]
    fn concurrent_allocation_and_release_preserves_every_lease() {
        const WORKERS: usize = 8;
        const ALLOCATIONS_PER_WORKER: usize = 12;
        let data_root = tempfile::tempdir().expect("data root");
        let data_root = std::sync::Arc::new(data_root.path().to_path_buf());
        let handles: Vec<_> = (0..WORKERS)
            .map(|worker| {
                let data_root = data_root.clone();
                std::thread::spawn(move || {
                    for attempt in 1..=ALLOCATIONS_PER_WORKER {
                        let allocation = allocate_at(
                            &data_root,
                            &format!("run-{worker}"),
                            "parallel-plan",
                            &format!("task-{worker}"),
                            attempt as u32,
                        );
                        release_attempt(&allocation, "completed", serde_json::json!({}))
                            .expect("release");
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("worker");
        }

        let index = read_index_at(&data_root);
        assert_eq!(index.resources.len(), WORKERS * ALLOCATIONS_PER_WORKER);
        assert!(index
            .resources
            .iter()
            .all(|resource| resource.lifecycle_state == "released"));
        assert!(index
            .resources
            .iter()
            .all(|resource| resource.finalized_at.is_some()));
    }

    #[test]
    fn release_is_idempotent_and_preserves_first_terminal_evidence() {
        let data_root = tempfile::tempdir().expect("data root");
        let allocation = allocate_at(data_root.path(), "run-1", "plan-1", "task-1", 1);
        release_attempt(
            &allocation,
            "provider_failure",
            serde_json::json!({ "artifact": "first" }),
        )
        .expect("first release");
        release_attempt(
            &allocation,
            "cancelled",
            serde_json::json!({ "artifact": "second" }),
        )
        .expect("replayed release");

        let resource = read_index_at(data_root.path())
            .resources
            .into_iter()
            .find(|resource| resource.lease_id == allocation.lease_id)
            .expect("resource");
        assert_eq!(resource.lifecycle_state, "released");
        assert_eq!(
            resource.terminal_reason.as_deref(),
            Some("provider_failure")
        );
        assert_eq!(
            resource.terminal_evidence,
            Some(serde_json::json!({ "artifact": "first" }))
        );
        assert!(resource.finalized_at.is_some());
    }

    #[test]
    fn cleanup_ignores_unregistered_system_temp_paths() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let path =
            std::env::temp_dir().join(format!("homeboy-unregistered-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).expect("unregistered scratch");

        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: None,
            },
        );

        assert!(output.candidates.is_empty());
        assert!(output.skipped.is_empty());
        assert!(path.exists());
        fs::remove_dir(&path).expect("remove unregistered scratch");
    }

    #[test]
    fn released_scratch_real_index_respects_safety_guards_without_a_window() {
        for (case, expected) in [
            ("clean", None),
            ("active_run", Some("owning run is still active")),
            ("live_owner", Some("owner process is still running")),
            ("dirty", None),
        ] {
            let data_root = tempfile::tempdir().expect("data root");
            let (_observation_root, observation) = observation_store();
            let root = tempfile::tempdir().expect("root");
            let scratch = root.path().join("scratch");
            fs::create_dir(&scratch).expect("scratch");
            run_git(&scratch, &["init", "-b", "main"]);
            run_git(
                &scratch,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "base",
                ],
            );
            run_git(&scratch, &["remote", "add", "origin", "."]);
            run_git(&scratch, &["fetch", "origin", "main"]);
            run_git(&scratch, &["branch", "--set-upstream-to=origin/main"]);
            let mut resource = resource(&scratch, root.path());
            resource.lifecycle_state = "released".to_string();
            if case == "active_run" {
                resource.run_id = observation
                    .start_run(homeboy_core::observation::NewRunRecordBuilder::new("test").build())
                    .expect("active run")
                    .id;
            }
            if case == "live_owner" {
                resource.owner_pid = std::process::id();
            }
            if case == "dirty" {
                fs::write(scratch.join("untracked.txt"), "dirty").expect("dirty file");
            }
            write_index_at(
                data_root.path(),
                &ControllerScratchIndex {
                    schema: schema(),
                    resources: vec![resource],
                },
            );
            let output = cleanup_at(
                data_root.path(),
                &observation,
                ControllerScratchCleanupOptions {
                    apply: false,
                    limit: 10,
                    full: false,
                    retention_override_seconds: None,
                },
            );
            assert_eq!(
                output.candidate_count,
                usize::from(expected.is_none()),
                "{case}"
            );
            assert_eq!(
                output.skipped.first().map(|row| row.reason.as_str()),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn finalized_workspace_changes_are_recovered_before_nested_fixtures_converge() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let allocation = allocate_at(
            data_root.path(),
            "recovery-run",
            "scheduler-plan",
            "task",
            1,
        );
        let workspace = allocation.path.join("workspace");
        fs::create_dir(&workspace).expect("workspace");
        run_git(&workspace, &["init", "-b", "main"]);
        fs::write(workspace.join("tracked.txt"), "base\n").expect("base file");
        run_git(&workspace, &["add", "."]);
        run_git(
            &workspace,
            &[
                "-c",
                "user.name=Homeboy",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "base",
            ],
        );
        fs::write(workspace.join("tracked.txt"), "candidate\n").expect("candidate change");
        let generated = allocation.path.join("generated-fixture");
        fs::create_dir(&generated).expect("generated fixture");
        run_git(&generated, &["init", "-b", "main"]);
        fs::write(generated.join("untracked.txt"), "fixture").expect("dirty fixture");
        abandon_attempt_for_test(&allocation).expect("dead owner");

        finalize_run_at_roots(
            data_root.path().join("controller-scratch/resources.json"),
            data_root.path().join("artifacts"),
            "recovery-run",
        )
        .expect("recover and finalize");
        let resource = read_index_at(data_root.path())
            .resources
            .into_iter()
            .find(|resource| resource.lease_id == allocation.lease_id)
            .expect("resource");
        let recovery =
            &resource.terminal_evidence.as_ref().expect("evidence")["workspace_recovery"];
        assert_eq!(recovery["state"], "recovered");
        assert!(Path::new(recovery["bundle"]["path"].as_str().expect("bundle path")).is_file());
        assert!(Path::new(recovery["patch"]["path"].as_str().expect("patch path")).is_file());

        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
        );
        assert_eq!(output.candidate_count, 1);
        assert_eq!(
            output.candidates[0].path,
            allocation.path.display().to_string()
        );
    }

    thread_local! {
        static INDEX_WRITES_EXHAUSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Run `operation` as if the filesystem could not hold another index.
    pub(super) fn with_exhausted_index_writes<T>(operation: impl FnOnce() -> T) -> T {
        INDEX_WRITES_EXHAUSTED.set(true);
        let result = operation();
        INDEX_WRITES_EXHAUSTED.set(false);
        result
    }

    pub(super) fn fail_exhausted_index_write() -> std::io::Result<()> {
        if INDEX_WRITES_EXHAUSTED.get() {
            return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
        }
        Ok(())
    }

    /// #20938: only the recovery record is a precondition for deletion. Every
    /// other index write may fail on a full filesystem without ending the pass.
    #[test]
    fn a_full_filesystem_keeps_only_live_and_unrecorded_scratch() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let lease = |name: &str| {
            let path = root.path().join(name);
            fs::create_dir(&path).expect("scratch");
            fs::write(path.join("file"), "bytes").expect("file");
            let mut resource = resource(&path, root.path());
            resource.lease_id = name.to_string();
            resource.lifecycle_state = "released".to_string();
            resource.ephemeral = true;
            (path, resource)
        };
        let (expired, expired_lease) = lease("expired");
        let (live, mut live_lease) = lease("live");
        live_lease.owner_pid = std::process::id();
        let (unrecorded, mut unrecorded_lease) = lease("unrecorded");
        unrecorded_lease.ephemeral = false;
        unrecorded_lease.lifecycle_state = "finalized".to_string();
        let workspace = unrecorded.join("workspace");
        fs::create_dir(&workspace).expect("workspace");
        run_git(&workspace, &["init", "-b", "main"]);
        fs::write(workspace.join("work.txt"), "unpublished").expect("work");
        run_git(&workspace, &["add", "."]);
        run_git(
            &workspace,
            &[
                "-c",
                "user.name=Homeboy",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "base",
            ],
        );
        unrecorded_lease.base_sha = Some(homeboy_test_support::git::output(
            &workspace,
            &["rev-parse", "HEAD"],
        ));
        fs::write(workspace.join("work.txt"), "changed").expect("change");
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![expired_lease, live_lease, unrecorded_lease],
            },
        );

        INDEX_WRITES_EXHAUSTED.set(true);
        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: 10,
                full: true,
                retention_override_seconds: Some(0),
            },
        );
        INDEX_WRITES_EXHAUSTED.set(false);

        assert!(!expired.exists(), "{output:#?}");
        assert!(live.exists());
        assert!(workspace.join("work.txt").exists());
        let reason = |path: &Path| {
            output
                .skipped
                .iter()
                .find(|row| row.path == path.display().to_string())
                .map(|row| row.reason.as_str())
                .expect("skipped row")
        };
        assert_eq!(reason(&live), "owner process is still running");
        assert!(
            reason(&unrecorded).starts_with("workspace recovery could not be recorded"),
            "{}",
            reason(&unrecorded)
        );
    }

    #[test]
    fn workspace_changed_after_recovery_requires_fresh_preservation() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let allocation = allocate_at(data_root.path(), "changed-run", "scheduler-plan", "task", 1);
        let workspace = allocation.path.join("workspace");
        fs::create_dir(&workspace).expect("workspace");
        run_git(&workspace, &["init", "-b", "main"]);
        fs::write(workspace.join("tracked.txt"), "base\n").expect("base file");
        run_git(&workspace, &["add", "."]);
        run_git(
            &workspace,
            &[
                "-c",
                "user.name=Homeboy",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "base",
            ],
        );
        fs::write(workspace.join("tracked.txt"), "first\n").expect("first change");
        abandon_attempt_for_test(&allocation).expect("dead owner");
        finalize_run_at_roots(
            data_root.path().join("controller-scratch/resources.json"),
            data_root.path().join("artifacts"),
            "changed-run",
        )
        .expect("recover and finalize");
        fs::write(workspace.join("tracked.txt"), "second\n").expect("later change");

        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
        );
        assert_eq!(output.candidate_count, 1);
        assert_eq!(
            output.candidates[0].reason,
            "recovery will be re-evaluated on apply"
        );
        assert!(workspace.exists(), "preview must not mutate the workspace");
    }

    #[test]
    fn a_vanished_path_measures_zero_bytes() {
        // Concurrent removal is normal for this store: a vanished path is zero
        // bytes, not an IO failure that aborts the whole pass.
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            ScratchSizing::new(None).measure(&root.path().join("vanished")),
            Some(0)
        );
    }

    /// A scheduler attempt: a pushed source repository with some history and
    /// a linked worktree detached at `main`, recorded on its lease exactly as
    /// the scheduler records it. Returns the lease, worktree, and base.
    fn recorded_attempt(
        data_root: &Path,
        root: &Path,
        run_id: &str,
    ) -> (ControllerScratchAllocation, PathBuf, String) {
        let remote = root.join("remote.git");
        run_git(root, &["init", "--bare", remote.to_str().expect("remote")]);
        let source = clean_checkout(root, &remote, "source");
        for number in 0..3 {
            fs::write(source.join("history.txt"), format!("{number}\n")).expect("history");
            run_git(&source, &["add", "."]);
            run_git(&source, &["commit", "-m", &format!("history {number}")]);
        }
        run_git(&source, &["push", "origin", "main"]);
        let allocation = allocate_at(data_root, run_id, "scheduler-plan", "task", 1);
        let workspace = allocation.path.join("workspace");
        run_git(
            &source,
            &[
                "worktree",
                "add",
                "--detach",
                workspace.to_str().expect("workspace"),
                "main",
            ],
        );
        let base = homeboy_test_support::git::output(&workspace, &["rev-parse", "HEAD"]);
        record_attempt_workspace(&allocation, &workspace, &base).expect("record attempt");
        (allocation, workspace, base)
    }

    #[cfg(unix)]
    #[test]
    fn public_cleanup_reclaims_orphaned_source_checkout_only_with_complete_evidence() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let _home = homeboy_core::test_support::HomeGuard::new();
        let roots = context.path_roots();
        let options = ControllerScratchCleanupOptions {
            apply: true,
            limit: 10,
            full: true,
            retention_override_seconds: None,
        };
        for case in [
            "complete",
            "tampered",
            "missing",
            "no-hash",
            "partial",
            "owner",
            "source",
            "wrong-pointer",
            "registration-symlink",
        ] {
            let repo = tempfile::tempdir().unwrap();
            let (allocation, workspace, _) = recorded_attempt(roots.data(), repo.path(), case);
            // Preserve a real candidate commit, including its bundle, before
            // the Lab source checkout is removed. Keep disposable output too.
            fs::write(workspace.join(".gitignore"), "node_modules/\n").unwrap();
            fs::write(workspace.join("history.txt"), "candidate\n").unwrap();
            run_git(&workspace, &["add", "."]);
            run_git(
                &workspace,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-m",
                    "candidate",
                ],
            );
            fs::create_dir(workspace.join("node_modules")).unwrap();
            fs::write(workspace.join("node_modules/pkg"), "dependency").unwrap();
            let outside = repo.path().join("keep");
            fs::write(&outside, "do not follow").unwrap();
            std::os::unix::fs::symlink(&outside, workspace.join("node_modules/link")).unwrap();

            let mut index = read_index_at(roots.data());
            let row = index
                .resources
                .iter_mut()
                .find(|row| row.lease_id == allocation.lease_id)
                .unwrap();
            row.lifecycle_state = if case == "source" {
                "released"
            } else {
                "interrupted"
            }
            .to_string();
            row.finalized_at = Some(chrono::Utc::now().to_rfc3339());
            row.owner_pid = if case == "owner" {
                std::process::id()
            } else {
                u32::MAX
            };
            let mut evidence =
                recover_authoritative_workspace(row, &paths::artifact_root().unwrap());
            assert_eq!(evidence["state"], "recovered", "{case}: {evidence}");
            assert_eq!(evidence["partial"], false);
            let bundle = PathBuf::from(evidence["bundle"]["path"].as_str().unwrap());
            match case {
                "tampered" => fs::write(&bundle, "corrupted").unwrap(),
                "missing" => fs::remove_file(&bundle).unwrap(),
                "no-hash" => {
                    evidence["bundle"].as_object_mut().unwrap().remove("sha256");
                }
                "partial" => evidence["partial"] = serde_json::json!(true),
                _ => {}
            }
            row.terminal_evidence = Some(serde_json::json!({"workspace_recovery": evidence}));
            let registration = PathBuf::from(&row.git_worktree.as_ref().unwrap().registration);
            write_index_at_unlocked(&index_path().unwrap(), &index).unwrap();
            if case != "source" {
                fs::remove_dir_all(repo.path().join("source")).unwrap();
            }
            if case == "wrong-pointer" {
                fs::write(workspace.join(".git"), "gitdir: /not-this-registration\n").unwrap();
            }
            if case == "registration-symlink" {
                fs::create_dir_all(registration.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(repo.path().join("missing"), registration).unwrap();
            }

            let mut resume = None;
            if case == "complete" {
                use std::os::unix::fs::PermissionsExt;

                let read_only = workspace.join("node_modules/read-only");
                fs::create_dir(&read_only).unwrap();
                fs::write(read_only.join("vendored.php"), "dependency").unwrap();
                fs::set_permissions(&read_only, fs::Permissions::from_mode(0o555)).unwrap();
                let remaining_files = || {
                    [
                        ".gitignore",
                        "history.txt",
                        "node_modules/pkg",
                        "node_modules/link",
                        "node_modules/read-only/vendored.php",
                    ]
                    .iter()
                    .filter(|path| fs::symlink_metadata(workspace.join(path)).is_ok())
                    .count()
                };
                let before = remaining_files();
                let paused = cleanup(options, None, Some(Instant::now())).unwrap();
                assert_eq!(paused.applied_count, 0);
                assert!(paused.next_cursor.is_some(), "the lease must be revisited");
                assert!(allocation.path.is_dir());
                assert!(workspace.join(".git").is_file());
                let remaining = remaining_files();
                assert!(
                    remaining < before,
                    "a spent budget must still unlink a file"
                );
                let mut live = read_index_at_unlocked(&index_path().unwrap()).unwrap();
                live.resources[0].owner_pid = std::process::id();
                write_index_at_unlocked(&index_path().unwrap(), &live).unwrap();
                assert_eq!(
                    cleanup(options, paused.next_cursor.as_deref(), None)
                        .unwrap()
                        .applied_count,
                    0
                );
                assert_eq!(remaining_files(), remaining, "a live lease must not resume");
                assert!(workspace.join(".git").is_file());
                write_index_at_unlocked(&index_path().unwrap(), &index).unwrap();
                resume = paused.next_cursor;
            }
            let output = cleanup(options, resume.as_deref(), None).unwrap();
            assert_eq!(
                output.applied_count,
                usize::from(case == "complete"),
                "{case}: {:?}",
                output.skipped
            );
            assert_eq!(allocation.path.exists(), case != "complete", "{case}");
            assert!(outside.is_file(), "{case}: followed a dependency symlink");
            if case == "complete" {
                assert!(bundle.is_file(), "the evidence must outlive the lease");
            } else if case != "source" {
                assert!(workspace.join("node_modules/pkg").is_file(), "{case}");
                if !matches!(case, "wrong-pointer" | "registration-symlink") {
                    let retained = read_index_at_unlocked(&index_path().unwrap()).unwrap();
                    assert!(
                        retained.resources[0].dependency_trees.is_none(),
                        "{case}: scheduled a tree retry"
                    );
                }
            }
            // Each case is a separate pass with no previous cases to revisit.
            write_index_at_unlocked(
                &index_path().unwrap(),
                &ControllerScratchIndex {
                    schema: schema(),
                    resources: Vec::new(),
                },
            )
            .unwrap();
            write_index_at(
                roots.data(),
                &ControllerScratchIndex {
                    schema: schema(),
                    resources: Vec::new(),
                },
            );
        }
    }

    /// #18395: a terminal attempt with commits, a tracked edit and a large
    /// untracked build tree is reclaimed with a bounded patch that restores the
    /// committed and tracked candidate, reports what it left out, and leaves no
    /// empty attempt directory behind, while live leases are untouched.
    #[test]
    fn public_cleanup_preserves_bounded_candidate_and_removes_reclaimed_attempt_dir() {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let _home = homeboy_core::test_support::HomeGuard::new();
        let roots = context.path_roots();
        let source = tempfile::tempdir().unwrap();
        let observation = ObservationStore::open_initialized().unwrap();
        let running = observation
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("test").build())
            .unwrap();
        let (allocation, workspace, base) =
            recorded_attempt(roots.data(), source.path(), "terminal");
        fs::write(workspace.join("committed.txt"), "committed candidate\n").unwrap();
        run_git(&workspace, &["add", "."]);
        run_git(
            &workspace,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "candidate",
            ],
        );
        fs::write(workspace.join("history.txt"), "uncommitted candidate\n").unwrap();
        fs::write(workspace.join("new.bin"), b"new\0source").unwrap();
        // A build tree whose files each exceed the bound, and in total dwarf
        // the candidate itself.
        let build = workspace.join("build/out");
        fs::create_dir_all(&build).unwrap();
        let artifact_bytes = RECOVERY_UNTRACKED_BYTE_LIMIT as usize + 1024;
        let mut omitted_expected = Vec::new();
        for number in 0..3 {
            let bytes: Vec<u8> = (0..artifact_bytes)
                .map(|offset| (offset.wrapping_mul(2654435761) >> 13) as u8 ^ number)
                .collect();
            fs::write(build.join(format!("bundle-{number}.js")), bytes).unwrap();
            omitted_expected.push(format!("build/out/bundle-{number}.js"));
        }
        // A sibling lease of the same run that is still live, and an active
        // attempt of another run: neither may be touched.
        let sibling = allocate_at(roots.data(), "terminal", "scheduler-plan", "task", 2);
        let active = allocate_at(roots.data(), &running.id, "plan", "task", 1);
        fs::write(active.path.join("live"), "active").unwrap();
        let mut index = read_index_at(roots.data());
        let row = index
            .resources
            .iter_mut()
            .find(|row| row.lease_id == allocation.lease_id)
            .unwrap();
        row.lifecycle_state = "released".to_string();
        row.finalized_at = Some("2020-01-01T00:00:00Z".to_string());
        row.owner_pid = u32::MAX;
        write_index_at_unlocked(&index_path().unwrap(), &index).unwrap();
        let options = ControllerScratchCleanupOptions {
            apply: true,
            limit: 10,
            full: true,
            retention_override_seconds: None,
        };
        let output = cleanup(options, None, None).unwrap();
        assert_eq!(output.applied_count, 1, "{output:?}");
        assert!(!allocation.path.exists());
        assert!(active.path.join("live").exists());
        // The live sibling keeps the run directory; only the reclaimed
        // attempt's own empty shell is gone.
        assert!(sibling.path.is_dir(), "live sibling lease was removed");
        let attempt_shell = allocation.path.parent().unwrap();
        assert!(!attempt_shell.exists(), "reclaimed attempt shell remains");
        let run_dir = attempt_shell.ancestors().nth(3).unwrap().to_path_buf();
        assert!(run_dir.ends_with("terminal"), "{}", run_dir.display());
        assert!(run_dir.is_dir());

        assert_eq!(output.partially_preserved_workspace_count, 1);
        let preserved = &output.preserved_workspaces[0];
        assert_eq!(preserved["partial"], true);
        let reclaimed = preserved["reclaimed_bytes"].as_u64().unwrap();
        assert!(reclaimed >= 3 * artifact_bytes as u64);
        let recovery = &preserved["recovery"];
        assert_eq!(recovery["partial"], true);
        let omitted = &recovery["omitted_untracked"];
        assert_eq!(omitted["count"], 3);
        assert_eq!(omitted["bytes"], 3 * artifact_bytes as u64);
        assert_eq!(
            omitted["paths"],
            serde_json::json!(omitted_expected),
            "{omitted}"
        );
        assert_eq!(
            preserved["omitted_untracked_bytes"],
            3 * artifact_bytes as u64
        );
        let listing = fs::read_to_string(omitted["list"]["path"].as_str().unwrap()).unwrap();
        assert_eq!(listing, format!("{}\n", omitted_expected.join("\n")));

        let patch = recovery["candidate_patch"]["path"].as_str().unwrap();
        let patch_bytes = fs::metadata(patch).unwrap().len();
        assert!(
            patch_bytes * 100 < reclaimed,
            "patch {patch_bytes} bytes for {reclaimed} reclaimed"
        );
        assert!(Path::new(recovery["commits_patch"]["path"].as_str().unwrap()).is_file());
        let restored = source.path().join("restored");
        run_git(
            source.path(),
            &[
                "clone",
                source.path().join("source").to_str().unwrap(),
                restored.to_str().unwrap(),
            ],
        );
        run_git(&restored, &["checkout", "--detach", &base]);
        run_git(&restored, &["apply", "--binary", patch]);
        assert_eq!(
            fs::read_to_string(restored.join("committed.txt")).unwrap(),
            "committed candidate\n"
        );
        assert_eq!(
            fs::read_to_string(restored.join("history.txt")).unwrap(),
            "uncommitted candidate\n"
        );
        assert_eq!(fs::read(restored.join("new.bin")).unwrap(), b"new\0source");
        assert!(!restored.join("build").exists());

        // Once the run's last lease is reclaimed, its directory goes too.
        let mut index = read_index_at(roots.data());
        let row = index
            .resources
            .iter_mut()
            .find(|row| row.lease_id == sibling.lease_id)
            .unwrap();
        row.lifecycle_state = "released".to_string();
        row.finalized_at = Some("2020-01-01T00:00:00Z".to_string());
        row.owner_pid = u32::MAX;
        write_index_at_unlocked(&index_path().unwrap(), &index).unwrap();
        let output = cleanup(options, None, None).unwrap();
        assert_eq!(output.applied_count, 1, "{output:?}");
        assert!(!run_dir.exists(), "empty attempt directory remains");
        assert!(active.path.join("live").exists());
    }

    /// Until terminal replay projects a lease (or its owner recorded a base),
    /// a dead dirty checkout with unpushed commits is not a preservation
    /// candidate: it keeps its ordinary retention reason.
    #[test]
    fn unprojected_dirty_unpushed_lease_without_base_stays_retained() {
        for lifecycle_state in ["active", "released"] {
            let data_root = tempfile::tempdir().expect("data root");
            let (_observation_root, observation) = observation_store();
            let root = tempfile::tempdir().expect("root");
            let scratch = root.path().join("scratch");
            fs::create_dir(&scratch).expect("scratch");
            run_git(&scratch, &["init", "-b", "main"]);
            run_git(
                &scratch,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "unpushed",
                ],
            );
            fs::write(scratch.join("untracked.txt"), "dirty").expect("dirty file");
            let mut resource = resource(&scratch, root.path());
            resource.lifecycle_state = lifecycle_state.to_string();
            write_index_at(
                data_root.path(),
                &ControllerScratchIndex {
                    schema: schema(),
                    resources: vec![resource],
                },
            );
            for apply in [false, true] {
                let output = cleanup_at(
                    data_root.path(),
                    &observation,
                    ControllerScratchCleanupOptions {
                        apply,
                        limit: 10,
                        full: true,
                        retention_override_seconds: Some(0),
                    },
                );
                assert_eq!(output.candidate_count, 0, "{lifecycle_state} {apply}");
                assert_eq!(
                    output.skipped[0].reason, "git checkout has dirty or unpushed state",
                    "{lifecycle_state} {apply}"
                );
            }
            assert!(scratch.join("untracked.txt").exists());
            assert!(read_index_at(data_root.path()).resources[0]
                .terminal_evidence
                .is_none());
        }
    }

    #[test]
    fn cleanup_retains_workspace_when_artifact_preservation_fails() {
        let data_root = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let (_observation_root, observation) = observation_store();
        let (allocation, workspace, _) =
            recorded_attempt(data_root.path(), source.path(), "failed-preservation");
        fs::write(workspace.join("untracked.txt"), "candidate").unwrap();
        let mut index = read_index_at(data_root.path());
        index.resources[0].owner_pid = u32::MAX;
        index.resources[0].lifecycle_state = "released".to_string();
        index.resources[0].finalized_at = Some("2020-01-01T00:00:00Z".to_string());
        write_index_at(data_root.path(), &index);
        // An artifact root that cannot contain directories forces preservation
        // to fail before cleanup has authority to remove the only candidate.
        let blocked = data_root
            .path()
            .join("artifacts")
            .join(RECOVERY_DIR)
            .join("failed-preservation");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(blocked.join(&allocation.lease_id), "not a directory").unwrap();
        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: 10,
                full: true,
                retention_override_seconds: None,
            },
        );
        assert_eq!(output.applied_count, 0);
        assert!(allocation.path.exists());
        assert!(output.skipped[0].reason.contains("recovery_failed"));
        assert!(output.skipped[0]
            .recovery_command
            .as_ref()
            .unwrap()
            .contains("--apply"));
        assert!(output.retained_bytes_by_reason.is_empty());
        assert_eq!(
            output
                .retained_unknown_bytes_count_by_reason
                .values()
                .sum::<usize>(),
            1
        );
    }

    fn finalize_and_read(
        data_root: &Path,
        allocation: &ControllerScratchAllocation,
        run_id: &str,
    ) -> ControllerScratchResource {
        abandon_attempt_for_test(allocation).expect("dead owner");
        finalize_run_at_roots(
            data_root.join("controller-scratch/resources.json"),
            data_root.join("artifacts"),
            run_id,
        )
        .expect("recover and finalize");
        read_index_at(data_root)
            .resources
            .into_iter()
            .find(|resource| resource.lease_id == allocation.lease_id)
            .expect("resource")
    }

    fn workspace_recovery(resource: &ControllerScratchResource) -> &serde_json::Value {
        &resource.terminal_evidence.as_ref().expect("evidence")["workspace_recovery"]
    }

    /// The bundle holds the attempt's commits and nothing of the base's
    /// history, and restores onto a checkout of the base (#15052).
    #[test]
    fn recovery_bundles_only_the_attempt_commits_beyond_its_base() {
        let data_root = tempfile::tempdir().expect("data root");
        let root = tempfile::tempdir().expect("root");
        let (allocation, workspace, base) =
            recorded_attempt(data_root.path(), root.path(), "range-run");
        fs::write(workspace.join("attempt.txt"), "attempt\n").expect("attempt file");
        run_git(&workspace, &["add", "."]);
        run_git(&workspace, &["commit", "-m", "attempt"]);
        fs::write(workspace.join("history.txt"), "uncommitted\n").expect("tracked change");
        let head = homeboy_test_support::git::output(&workspace, &["rev-parse", "HEAD"]);

        let resource = finalize_and_read(data_root.path(), &allocation, "range-run");
        assert_eq!(resource.base_sha.as_deref(), Some(base.as_str()));
        let recovery = workspace_recovery(&resource);
        assert_eq!(recovery["state"], "recovered");
        assert_eq!(recovery["base"], base.as_str());
        assert_eq!(recovery["head"], head.as_str());
        assert!(recovery.get("head_remote_reachable").is_none());
        let bundle = PathBuf::from(recovery["bundle"]["path"].as_str().expect("bundle"));
        assert!(recovered_workspace_matches(&resource, &workspace));

        // Without the base the bundle is unusable: it carries none of the
        // base's history, only the base as a prerequisite.
        let empty = root.path().join("empty");
        run_git(root.path(), &["init", empty.to_str().expect("empty")]);
        assert!(git::run_git(
            &empty,
            &["bundle", "verify", bundle.to_str().expect("bundle")],
            "verify"
        )
        .is_err());

        let restore = root.path().join("restore");
        run_git(
            root.path(),
            &[
                "clone",
                root.path().join("remote.git").to_str().expect("remote"),
                restore.to_str().expect("restore"),
            ],
        );
        run_git(&restore, &["checkout", "--detach", &base]);
        run_git(
            &restore,
            &["fetch", bundle.to_str().expect("bundle"), "HEAD"],
        );
        assert_eq!(
            homeboy_test_support::git::output(&restore, &["rev-parse", "FETCH_HEAD"]),
            head
        );
        assert_eq!(
            homeboy_test_support::git::output(
                &restore,
                &["rev-list", "--count", &format!("{base}..FETCH_HEAD")]
            ),
            "1"
        );
        run_git(&restore, &["checkout", "--detach", "FETCH_HEAD"]);
        let patch = recovery["patch"]["path"].as_str().expect("patch");
        run_git(&restore, &["apply", patch]);
        assert_eq!(
            fs::read_to_string(restore.join("history.txt")).expect("restored"),
            "uncommitted\n"
        );
    }

    /// A HEAD a remote-tracking ref already holds needs no bundle; the
    /// recovery records it and is re-proved before the checkout converges.
    #[test]
    fn remote_reachable_head_is_recorded_without_a_bundle() {
        let data_root = tempfile::tempdir().expect("data root");
        let root = tempfile::tempdir().expect("root");
        let (allocation, workspace, base) =
            recorded_attempt(data_root.path(), root.path(), "remote-run");
        fs::write(workspace.join("history.txt"), "uncommitted\n").expect("tracked change");

        let resource = finalize_and_read(data_root.path(), &allocation, "remote-run");
        let recovery = workspace_recovery(&resource);
        assert_eq!(recovery["state"], "recovered");
        assert_eq!(recovery["head"], base.as_str());
        assert_eq!(recovery["head_remote_reachable"], true);
        assert!(recovery.get("bundle").is_none());
        let patch = PathBuf::from(recovery["patch"]["path"].as_str().expect("patch"));
        assert!(patch.is_file());
        assert!(!patch.with_file_name("workspace.bundle").exists());
        assert!(recovered_workspace_matches(&resource, &workspace));

        // Once no remote-tracking ref holds HEAD, the record no longer proves
        // the commits outlive the checkout.
        run_git(
            &workspace,
            &["update-ref", "-d", "refs/remotes/origin/main"],
        );
        assert!(!recovered_workspace_matches(&resource, &workspace));
    }

    /// An attempt that committed nothing beyond an unpushed base is restored
    /// by its patch onto that base, with no bundle.
    #[test]
    fn head_at_its_recorded_base_is_recovered_by_its_patch_alone() {
        let data_root = tempfile::tempdir().expect("data root");
        let allocation = allocate_at(data_root.path(), "base-run", "scheduler-plan", "task", 1);
        let workspace = allocation.path.join("workspace");
        fs::create_dir(&workspace).expect("workspace");
        run_git(&workspace, &["init", "-b", "main"]);
        fs::write(workspace.join("tracked.txt"), "base\n").expect("base file");
        run_git(&workspace, &["add", "."]);
        run_git(
            &workspace,
            &[
                "-c",
                "user.name=Homeboy",
                "-c",
                "user.email=homeboy@example.test",
                "commit",
                "-m",
                "base",
            ],
        );
        let base = homeboy_test_support::git::output(&workspace, &["rev-parse", "HEAD"]);
        record_attempt_workspace(&allocation, &workspace, &base).expect("record attempt");
        fs::write(workspace.join("tracked.txt"), "candidate\n").expect("tracked change");

        let resource = finalize_and_read(data_root.path(), &allocation, "base-run");
        let recovery = workspace_recovery(&resource);
        assert_eq!(recovery["state"], "recovered");
        assert_eq!(recovery["base"], base.as_str());
        assert!(recovery.get("bundle").is_none());
        assert!(recovery.get("head_remote_reachable").is_none());
        assert!(recovered_workspace_matches(&resource, &workspace));

        fs::write(workspace.join("tracked.txt"), "later\n").expect("later change");
        assert!(!recovered_workspace_matches(&resource, &workspace));
    }

    fn recovery_run_dir(data_root: &Path, run_id: &str, age_days: u64) -> PathBuf {
        let path = data_root.join("artifacts").join(RECOVERY_DIR).join(run_id);
        fs::create_dir_all(path.join("lease")).expect("recovery dir");
        fs::write(path.join("lease/tracked-changes.patch"), "patch").expect("patch");
        let modified =
            std::time::SystemTime::now() - std::time::Duration::from_secs(age_days * 86_400);
        File::open(&path)
            .expect("open recovery dir")
            .set_times(fs::FileTimes::new().set_modified(modified))
            .expect("age recovery dir");
        path
    }

    /// Recovery is owned by controller scratch cleanup: an aged terminal run's
    /// recovery is reclaimed, while a recent one, an active run's, and one
    /// whose lease is still on disk are retained.
    #[test]
    fn aged_terminal_recovery_is_reclaimed_and_live_recovery_retained() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let running = observation
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("test").build())
            .expect("running run");
        let aged = recovery_run_dir(data_root.path(), "aged-run", 20);
        let recent = recovery_run_dir(data_root.path(), "recent-run", 1);
        let active = recovery_run_dir(data_root.path(), &running.id, 20);
        let pinned = recovery_run_dir(data_root.path(), "pinned-run", 20);
        let lease_root = tempfile::tempdir().expect("lease root");
        let lease = lease_root.path().join("lease");
        fs::create_dir(&lease).expect("lease");
        let mut live_lease = resource(&lease, lease_root.path());
        live_lease.run_id = "pinned-run".to_string();
        live_lease.owner_pid = std::process::id();
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![live_lease],
            },
        );

        let states: BTreeMap<String, ControllerScratchRecoveryState> = recovery_inventory(
            &test_recovery_retention(data_root.path()),
            &read_index_at(data_root.path()),
            &observation,
            std::time::SystemTime::now(),
        )
        .expect("inventory")
        .into_iter()
        .map(|recovery| (recovery.run_id, recovery.state))
        .collect();
        assert_eq!(
            states,
            BTreeMap::from([
                (
                    "aged-run".to_string(),
                    ControllerScratchRecoveryState::Reclaimable
                ),
                (
                    "recent-run".to_string(),
                    ControllerScratchRecoveryState::WithinRetention
                ),
                (
                    running.id.clone(),
                    ControllerScratchRecoveryState::RunActive
                ),
                (
                    "pinned-run".to_string(),
                    ControllerScratchRecoveryState::LeaseOnDisk
                ),
            ])
        );

        let options = ControllerScratchCleanupOptions {
            apply: false,
            limit: 10,
            full: false,
            retention_override_seconds: None,
        };
        let plan = cleanup_at(data_root.path(), &observation, options);
        assert_eq!(plan.candidate_count, 1);
        assert_eq!(plan.recovery_candidates.len(), 1);
        assert_eq!(plan.recovery_candidates[0].path, aged.display().to_string());
        assert_eq!(plan.recovery_retained_count, 3);
        let aged_bytes = ScratchSizing::new(None).measure(&aged).expect("aged size");
        assert_eq!(plan.estimated_bytes, aged_bytes);
        assert!(aged.exists());

        let applied = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                ..options
            },
        );
        assert_eq!(applied.applied_count, 1);
        assert_eq!(applied.reclaimed_bytes, aged_bytes);
        assert!(!aged.exists());
        assert!(recent.exists());
        assert!(active.exists());
        assert!(pinned.exists());
    }

    /// Recovery reproduces staged, unstaged, deleted and untracked changes and leaves the real index untouched.
    #[test]
    fn recovery_round_trips_mixed_changes_without_touching_linked_worktree_index() {
        let data_root = tempfile::tempdir().expect("data root");
        let root = tempfile::tempdir().expect("root");
        let (allocation, workspace, base) =
            recorded_attempt(data_root.path(), root.path(), "mixed-recovery");
        fs::write(workspace.join("history.txt"), "staged\n").expect("staged change");
        run_git(&workspace, &["add", "history.txt"]);
        fs::write(workspace.join("history.txt"), "unstaged\n").expect("unstaged change");
        fs::remove_file(workspace.join("generated.txt")).expect("delete tracked file");
        fs::write(workspace.join("untracked.bin"), b"new\0bytes\n").expect("untracked file");
        let status = homeboy_test_support::git::output(&workspace, &["status", "--porcelain=v1"]);
        let staged =
            homeboy_test_support::git::output(&workspace, &["diff", "--cached", "--binary"]);
        let unstaged = homeboy_test_support::git::output(&workspace, &["diff", "--binary"]);
        let index_path = workspace.join(homeboy_test_support::git::output(
            &workspace,
            &["rev-parse", "--git-path", "index"],
        ));
        let original_index = fs::read(&index_path).expect("real index");

        let resource = finalize_and_read(data_root.path(), &allocation, "mixed-recovery");
        let recovery = workspace_recovery(&resource);
        assert_eq!(recovery["state"], "recovered");
        assert_eq!(fs::read(&index_path).unwrap(), original_index);
        assert_eq!(
            homeboy_test_support::git::output(&workspace, &["status", "--porcelain=v1"]),
            status
        );
        assert_eq!(
            homeboy_test_support::git::output(&workspace, &["diff", "--cached", "--binary"]),
            staged
        );
        assert_eq!(
            homeboy_test_support::git::output(&workspace, &["diff", "--binary"]),
            unstaged
        );
        assert_eq!(
            homeboy_test_support::git::output(&workspace, &["show", ":history.txt"]),
            "staged"
        );

        let restored = root.path().join("restored");
        run_git(
            root.path(),
            &[
                "clone",
                workspace.to_str().unwrap(),
                restored.to_str().unwrap(),
            ],
        );
        run_git(&restored, &["checkout", "--detach", &base]);
        run_git(
            &restored,
            &["apply", recovery["patch"]["path"].as_str().unwrap()],
        );
        // The tracked file list plus the untracked file covers the whole fixture.
        for file in homeboy_test_support::git::output(
            &workspace,
            &["ls-files", "--cached", "--others", "--exclude-standard"],
        )
        .lines()
        {
            assert_eq!(
                fs::read(restored.join(file)).ok(),
                fs::read(workspace.join(file)).ok(),
                "{file}"
            );
        }
        assert_eq!(
            homeboy_test_support::git::output(&restored, &["status", "--porcelain=v1"]),
            "D generated.txt\n M history.txt\n?? untracked.bin"
        );
        assert_eq!(fs::read(&index_path).unwrap(), original_index);
    }

    /// Recovery preserves source, not ignored build output, independent of component metadata.
    #[test]
    fn recovery_preserves_worktree_without_changing_real_index() {
        for case in [
            "ignored",
            "untracked",
            "tracked",
            "submodule",
            "stale_tracked",
            "stale_submodule",
            "stale_unpushed",
        ] {
            let data_root = tempfile::tempdir().expect("data root");
            let allocation = allocate_at(data_root.path(), case, "plan", "task", 1);
            let workspace = allocation.path.join("workspace");
            fs::create_dir(&workspace).expect("workspace");
            run_git(&workspace, &["init", "-b", "main"]);
            fs::write(workspace.join(".gitignore"), "build/\n").expect("ignore rule");
            fs::write(workspace.join("tracked.txt"), "base\n").expect("base file");
            run_git(&workspace, &["add", "."]);
            run_git(
                &workspace,
                &[
                    "-c",
                    "user.name=Homeboy",
                    "-c",
                    "user.email=homeboy@example.test",
                    "commit",
                    "-m",
                    "base",
                ],
            );
            let head = git::run_git(&workspace, &["rev-parse", "HEAD"], "head").expect("head");
            // Give the dirty/unpushed guard a real upstream with no local commits.
            run_git(
                &workspace,
                &["update-ref", "refs/remotes/origin/main", head.trim()],
            );
            run_git(&workspace, &["config", "remote.origin.url", "."]);
            run_git(
                &workspace,
                &[
                    "config",
                    "remote.origin.fetch",
                    "+refs/heads/*:refs/remotes/origin/*",
                ],
            );
            run_git(
                &workspace,
                &["branch", "--set-upstream-to=origin/main", "main"],
            );
            fs::create_dir(workspace.join("build")).expect("build directory");
            fs::write(workspace.join("build/output"), "generated\n").expect("build output");
            match case {
                "untracked" => {
                    fs::write(workspace.join("new.rs"), b"source\0bytes\n").expect("new source")
                }
                "tracked" | "stale_tracked" | "stale_unpushed" => {
                    fs::write(workspace.join("tracked.txt"), "staged\n").expect("staged change");
                    run_git(&workspace, &["add", "tracked.txt"]);
                    fs::write(workspace.join("tracked.txt"), "worktree\n")
                        .expect("unstaged change");
                }
                "submodule" | "stale_submodule" => {
                    let source = data_root.path().join("submodule");
                    run_git(
                        data_root.path(),
                        &[
                            "clone",
                            workspace.to_str().unwrap(),
                            source.to_str().unwrap(),
                        ],
                    );
                    run_git(
                        &workspace,
                        &[
                            "-c",
                            "protocol.file.allow=always",
                            "submodule",
                            "add",
                            source.to_str().unwrap(),
                            "vendor/submodule",
                        ],
                    );
                }
                _ => {}
            }
            if case == "stale_unpushed" {
                run_git(&workspace, &["add", "tracked.txt"]);
                run_git(
                    &workspace,
                    &[
                        "-c",
                        "user.name=Homeboy",
                        "-c",
                        "user.email=homeboy@example.test",
                        "commit",
                        "-m",
                        "unpushed work",
                    ],
                );
                fs::write(workspace.join("tracked.txt"), "later work\n").unwrap();
            }
            assert_eq!(
                git_dirty_or_unpushed_status_only(&workspace),
                case != "ignored",
                "{case}"
            );
            assert_eq!(
                git_dirty_or_unpushed(&workspace),
                case != "ignored",
                "{case}"
            );
            let index_path = workspace.join(".git/index");
            let original_index = fs::read(&index_path).expect("real index");
            let mut resource = read_index_at(data_root.path()).resources.remove(0);
            if case.starts_with("stale_") {
                let (_observation_root, observation) = observation_store();
                resource.lifecycle_state = "interrupted".to_string();
                resource.owner_pid = u32::MAX;
                resource.finalized_at = Some("2020-01-01T00:00:00Z".to_string());
                resource.terminal_evidence = Some(serde_json::json!({
                    "workspace_recovery": {"state": "untracked_changes_retained"},
                    "preserved": true,
                }));
                let mut index = read_index_at(data_root.path());
                index.resources[0] = resource;
                write_index_at(data_root.path(), &index);
                let index_file = data_root.path().join("controller-scratch/resources.json");
                let before = fs::read(&index_file).unwrap();
                let options = ControllerScratchCleanupOptions {
                    apply: false,
                    limit: 10,
                    full: true,
                    retention_override_seconds: None,
                };
                let preview = cleanup_at(data_root.path(), &observation, options);
                assert_eq!(fs::read(&index_file).unwrap(), before);
                assert!(!data_root.path().join("artifacts").exists());
                assert_eq!(fs::read(&index_path).unwrap(), original_index);
                let reclaimable = matches!(case, "stale_tracked" | "stale_unpushed");
                assert_eq!(preview.candidate_count, usize::from(reclaimable));
                if reclaimable {
                    assert_eq!(
                        preview.candidates[0].reason,
                        "recovery will be re-evaluated on apply"
                    );
                }
                let applied = cleanup_at(
                    data_root.path(),
                    &observation,
                    ControllerScratchCleanupOptions {
                        apply: true,
                        ..options
                    },
                );
                assert_eq!(applied.applied_count, usize::from(reclaimable));
                assert_eq!(workspace.exists(), !reclaimable);
                let index = read_index_at(data_root.path());
                let evidence = index.resources[0].terminal_evidence.as_ref().unwrap();
                let recovery = &evidence["workspace_recovery"];
                if reclaimable {
                    assert!(evidence.get("preserved").is_none());
                    assert!(recovery.get("state").is_none());
                    let patch = Path::new(recovery["patch"]["path"].as_str().unwrap());
                    let patch = fs::read_to_string(patch).unwrap();
                    assert!(patch.contains(if case == "stale_unpushed" {
                        "+later work"
                    } else {
                        "+worktree"
                    }));
                    assert!(!patch.contains("generated"));
                } else {
                    assert_eq!(evidence["preserved"], true);
                    assert_eq!(
                        recovery["state"],
                        if case == "stale_submodule" {
                            "submodules_retained"
                        } else {
                            "recovered"
                        }
                    );
                    assert_eq!(fs::read(&index_path).unwrap(), original_index);
                }
                continue;
            }
            let recovery = recover_authoritative_workspace_inner(&resource, data_root.path())
                .expect("recover");
            assert_eq!(fs::read(&index_path).unwrap(), original_index, "{case}");
            if case == "submodule" {
                assert_eq!(recovery["state"], "submodules_retained");
                continue;
            }
            assert_eq!(recovery["state"], "recovered", "{case}");
            resource.terminal_evidence = Some(serde_json::json!({"workspace_recovery": recovery}));
            assert!(
                recovered_workspace_matches(&resource, &workspace),
                "{case}: reclaimable"
            );
            fs::remove_dir_all(workspace.join("build")).expect("remove disposable output");
            assert!(
                recovered_workspace_matches(&resource, &workspace),
                "ignored changes stay reclaimable"
            );
            let recovery = &resource.terminal_evidence.as_ref().unwrap()["workspace_recovery"];
            let patch = Path::new(recovery["patch"]["path"].as_str().unwrap());
            let restored = data_root.path().join("restored");
            run_git(
                data_root.path(),
                &[
                    "clone",
                    workspace.to_str().unwrap(),
                    restored.to_str().unwrap(),
                ],
            );
            run_git(&restored, &["checkout", "--detach", head.trim()]);
            if case == "ignored" {
                assert!(fs::read(patch).unwrap().is_empty());
            } else {
                run_git(&restored, &["apply", patch.to_str().unwrap()]);
                let file = if case == "untracked" {
                    "new.rs"
                } else {
                    "tracked.txt"
                };
                assert_eq!(
                    fs::read(restored.join(file)).unwrap(),
                    fs::read(workspace.join(file)).unwrap(),
                    "{case}"
                );
                fs::write(workspace.join(file), "later work\n").expect("later edit");
                assert!(
                    !recovered_workspace_matches(&resource, &workspace),
                    "new work retained"
                );
            }
            assert!(!restored.join("build").exists());
            assert_eq!(fs::read(&index_path).unwrap(), original_index, "{case}");
        }
    }

    #[test]
    fn unknown_legacy_checkout_layout_fails_closed_with_recovery_command() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let scratch = root.path().join("scratch");
        fs::create_dir(&scratch).expect("scratch");
        let mut legacy = resource(&scratch, root.path());
        legacy.plan_id.clear();
        legacy.lifecycle_state = "interrupted".to_string();
        legacy.run_id = "legacy-run".to_string();
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![legacy],
            },
        );

        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
        );

        assert_eq!(output.candidate_count, 0);
        assert_eq!(
            output.skipped[0].reason,
            "resource has no explicit authoritative Git checkout"
        );
        assert_eq!(
            output.skipped[0].recovery_command.as_deref(),
            Some("homeboy cleanup --include controller-scratch --apply --older-than-days 0")
        );
    }

    #[test]
    fn finalizing_a_run_starts_interrupted_scratch_retention() {
        let data_root = tempfile::tempdir().expect("data root");
        let allocation = allocate_at(data_root.path(), "terminal-run", "plan", "task", 1);

        finalize_run_at(data_root.path(), "terminal-run").expect("finalize scratch");

        let resource = read_index_at(data_root.path())
            .resources
            .into_iter()
            .find(|resource| resource.lease_id == allocation.lease_id)
            .expect("resource");
        assert_eq!(resource.lifecycle_state, "interrupted");
        assert!(resource.finalized_at.is_some());
        assert!(resource.interrupted_at.is_some());
        assert_eq!(
            resource.terminal_reason.as_deref(),
            Some("owning_run_terminalized")
        );
    }

    #[test]
    fn cleanup_derives_an_unfinalized_terminal_run_lifecycle_without_persisting_it() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let run = observation
            .start_run(homeboy_core::observation::NewRunRecordBuilder::new("test").build())
            .expect("start run");
        observation
            .finish_run(&run.id, homeboy_core::observation::RunStatus::Pass, None)
            .expect("finish run");
        let allocation = allocate_at(data_root.path(), &run.id, "plan", "task", 1);
        abandon_attempt_for_test(&allocation).expect("dead owner");

        // Inside the interrupted window (aged from the run's own finish time):
        // skipped, with no lifecycle written back.
        let preview = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(preview.candidate_count, 0);
        let resource = read_index_at(data_root.path())
            .resources
            .into_iter()
            .find(|resource| resource.lease_id == allocation.lease_id)
            .expect("registered lease");
        assert_eq!(resource.lifecycle_state, "active");
        assert!(resource.finalized_at.is_none());
        assert!(resource.interrupted_at.is_none());
        assert!(resource.terminal_reason.is_none());
        assert!(resource.terminal_evidence.is_none());

        // The pressure override converges it in the same pass that derived the
        // interruption — still without persisting any lifecycle.
        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: 1,
                full: false,
                retention_override_seconds: Some(0),
            },
        );

        assert_eq!(output.applied_count, 1);
        assert!(output.reclaimed_bytes > 0);
        assert!(!allocation.path.exists());
        let resource = read_index_at(data_root.path())
            .resources
            .into_iter()
            .find(|resource| resource.lease_id == allocation.lease_id)
            .expect("terminal evidence");
        assert_eq!(resource.lifecycle_state, "active");
        assert!(resource.finalized_at.is_none());
        assert!(resource.terminal_reason.is_none());
    }

    #[test]
    fn skipped_rows_have_bounded_default_detail_and_lossless_full_detail() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        // Large retained inventories keep exact aggregates while the default
        // response stays inside the shared item and byte presentation budget.
        let root = tempfile::tempdir().expect("root");
        let total = 3_000;
        let limit = 7;
        let mut resources = Vec::with_capacity(total);
        for index in 0..total {
            let scratch = root.path().join(format!("scratch-{index}"));
            fs::create_dir(&scratch).expect("scratch");
            let mut resource = resource(&scratch, root.path());
            resource.run_id = format!("run-{index}");
            resource.lease_id = format!("lease-{index}");
            // Within interrupted retention, so every resource is skipped.
            resource.lifecycle_state = "interrupted".to_string();
            resource.size_bytes = Some(42);
            resources.push(resource);
        }
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources,
            },
        );

        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit,
                full: false,
                retention_override_seconds: None,
            },
        );

        assert_eq!(output.candidate_count, 0);
        assert_eq!(output.applied_count, 0);
        assert_eq!(output.skipped_count, total);
        assert_eq!(output.skipped.len(), limit);
        assert_eq!(output.retention_reasons[0].owners.len(), limit);
        assert_eq!(
            output.retained_bytes_by_reason.values().sum::<u64>(),
            total as u64 * 42
        );
        let stdout = serde_json::to_vec_pretty(&output).expect("serialize apply evidence");
        assert!(stdout.len() < 16 * 1024);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&stdout).unwrap()["skipped_count"],
            total
        );
        assert!(output.skipped_detail.returned_bytes <= OutputBudget::COLLECTION.max_bytes);
        assert_eq!(output.skipped_detail.total_items, total);
        assert_eq!(
            output.skipped_detail.omitted_items,
            total - output.skipped.len()
        );
        assert!(output.skipped_detail.truncated);
        assert!(!output.skipped_detail.total_bytes_known);
        // The aggregate summary still accounts for every retained resource.
        let summarized: usize = output
            .retention_reasons
            .iter()
            .map(|reason| reason.resource_count)
            .sum();
        assert_eq!(summarized, total);

        let full = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit,
                full: true,
                retention_override_seconds: None,
            },
        );
        assert_eq!(full.skipped.len(), total);
        assert_eq!(full.retention_reasons[0].owners.len(), total);
        assert!(!full.skipped_detail.truncated);
    }

    #[test]
    fn thousands_of_candidates_keep_default_output_bounded_and_apply_exactly_the_limit() {
        let _home = homeboy_core::test_support::HomeGuard::new();
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let total = 1_000;
        let mut resources = Vec::with_capacity(total);
        for index in 0..total {
            let scratch = root.path().join(format!("scratch-{index}"));
            fs::create_dir(&scratch).expect("scratch");
            fs::write(scratch.join("payload"), "x").expect("payload");
            let mut resource = resource(&scratch, root.path());
            resource.run_id = format!("run-{index}");
            resource.lease_id = format!("lease-{index}");
            resource.lifecycle_state = "released".to_string();
            resource.ephemeral = true;
            // This test exercises output and deletion limits, not the separate
            // best-effort walk deadline. Use the recorded-size path in both passes.
            resource.size_bytes = Some(1);
            resources.push(resource);
        }
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources,
            },
        );

        let preview = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: total,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(preview.candidate_count, total);
        assert_eq!(preview.candidates.len(), OutputBudget::COLLECTION.max_items);
        assert!(preview.candidate_detail.returned_bytes <= OutputBudget::COLLECTION.max_bytes);
        assert_eq!(preview.candidate_detail.total_items, total);
        assert_eq!(
            preview.candidate_detail.omitted_items,
            total - preview.candidates.len()
        );
        assert!(preview.candidate_detail.truncated);
        assert_eq!(preview.uninspected_resource_count, 0);

        let applied = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: total,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(applied.candidate_count, total);
        assert_eq!(applied.applied_count, total);
        assert_eq!(applied.reclaimed_bytes, preview.estimated_bytes);
        assert_eq!(applied.candidate_detail.total_items, total);
        assert_eq!(applied.candidates.len(), OutputBudget::COLLECTION.max_items);
        assert!(!root.path().join("scratch-0").exists());
        assert!(!root.path().join(format!("scratch-{}", total - 1)).exists());
    }

    /// A deadline-bounded apply pass resumes where the previous one stopped.
    /// Restarting at the oldest row meant a retained lease at the head used up
    /// every pass and reclaimable leases behind it were never reached.
    #[test]
    fn cursorless_apply_passes_resume_past_a_retained_head() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let created = chrono::Utc::now() - chrono::Duration::days(3);
        let lease = |name: &str, minutes: i64| {
            let path = root.path().join(name);
            fs::create_dir(&path).expect("lease dir");
            fs::write(path.join("bytes"), "generated").expect("lease bytes");
            let mut resource = resource(&path, root.path());
            resource.lifecycle_state = "released".to_string();
            resource.ephemeral = true;
            resource.finalized_at = Some(
                if minutes == 0 {
                    chrono::Utc::now()
                } else {
                    created
                }
                .to_rfc3339(),
            );
            resource.created_at = (created + chrono::Duration::minutes(minutes)).to_rfc3339();
            resource
        };
        let retained = lease("retained", 0);
        let reclaimable = lease("reclaimable", 1);
        let reclaimable_path = PathBuf::from(&reclaimable.path);
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![retained, reclaimable],
            },
        );
        let pass = |deadline| {
            cleanup_at_index(
                &data_root.path().join("controller-scratch/resources.json"),
                &observation,
                &RecoveryRetention {
                    released_min_age: std::time::Duration::from_secs(86_400),
                    trees: Default::default(),
                    ..test_recovery_retention(data_root.path())
                },
                ControllerScratchCleanupOptions {
                    apply: true,
                    limit: 10,
                    full: false,
                    retention_override_seconds: None,
                },
                None,
                deadline,
            )
            .expect("cleanup pass")
        };

        // An exhausted budget admits one row. The next invocation must
        // resume past that row even though the first applied nothing.
        let first = pass(Some(Instant::now()));
        assert_eq!(first.applied_count, 0);
        assert!(first.next_cursor.is_some());
        let second = pass(None);
        assert_eq!(second.inspected_count, 1);
        assert_eq!(second.applied_count, 1);
        assert_eq!(second.reclaimed_inodes, 2);
        assert!(second.next_cursor.is_none());
        assert!(!reclaimable_path.exists());
        assert!(root.path().join("retained").exists());
    }

    #[test]
    fn short_deadline_reclaims_oldest_lease_without_sizing_and_resumes() {
        // Workspace-use guards also consult the environment's Cook store.
        let _home = homeboy_core::test_support::HomeGuard::new();
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("scratch root");
        let lease = |name: &str, created_at: &str| {
            let path = root.path().join(name);
            fs::create_dir(&path).expect("lease directory");
            fs::write(path.join("payload"), "reconstructable data").expect("payload");
            let mut resource = resource(&path, root.path());
            resource.lease_id = name.to_string();
            resource.lifecycle_state = "released".to_string();
            resource.ephemeral = true;
            resource.created_at = created_at.to_string();
            resource
        };
        let newest = lease("a-newest", "2024-01-03T00:00:00Z");
        let oldest = lease("z-oldest", "2024-01-01T00:00:00Z");
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![newest.clone(), oldest.clone()],
            },
        );
        let pass = || {
            cleanup_at_index(
                &data_root.path().join("controller-scratch/resources.json"),
                &observation,
                &test_recovery_retention(data_root.path()),
                ControllerScratchCleanupOptions {
                    apply: true,
                    limit: 10,
                    full: true,
                    retention_override_seconds: None,
                },
                None,
                // Deterministically exhaust the scan budget, without sleeps or
                // assumptions about disk speed. One lease must still converge.
                Some(Instant::now()),
            )
            .expect("cleanup pass")
        };
        SIZE_WALK_CALLS.with(|calls| calls.set(0));
        let first = pass();
        assert_eq!(first.applied_count, 1);
        assert_eq!(first.unknown_candidate_size_count, 1);
        assert_eq!(first.unknown_reclaimed_size_count, 1);
        assert_eq!(first.candidates[0].size_bytes, None);
        assert!(first.next_cursor.is_some());
        assert!(!Path::new(&oldest.path).exists());
        assert!(Path::new(&newest.path).exists());
        SIZE_WALK_CALLS.with(|calls| assert_eq!(calls.get(), 0));
        assert_eq!(pass().applied_count, 1);
        assert!(!Path::new(&newest.path).exists());
    }

    #[test]
    fn override_unlocked_bytes_are_reported_separately_from_default_policy() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        // An interrupted resource still inside its default P1D window:
        // eligible only because of the override. Its bytes must be reported
        // as override-unlocked, not default-policy-eligible.
        let root = tempfile::tempdir().expect("root");
        let scratch = root.path().join("scratch");
        fs::create_dir(&scratch).expect("scratch");
        fs::write(scratch.join("generated.txt"), "some generated bytes").expect("content");
        let mut resource = resource(&scratch, root.path());
        resource.lifecycle_state = "interrupted".to_string();
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![resource],
            },
        );

        // Default policy: retained, nothing eligible, no override-unlocked bytes.
        let default_run = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 10,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(default_run.candidate_count, 0);
        assert_eq!(default_run.estimated_bytes, 0);
        assert_eq!(default_run.default_policy_eligible_bytes, 0);
        assert_eq!(default_run.override_unlocked_bytes, 0);

        // Pressure override: now eligible, and every eligible byte is
        // attributed to the override (default policy would reclaim none).
        let override_run = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 10,
                full: false,
                retention_override_seconds: Some(0),
            },
        );
        assert_eq!(override_run.candidate_count, 1);
        assert!(override_run.estimated_bytes > 0);
        assert_eq!(override_run.default_policy_eligible_bytes, 0);
        assert_eq!(
            override_run.override_unlocked_bytes,
            override_run.estimated_bytes
        );
    }

    #[test]
    fn terminal_reconstructable_resource_is_inventoried_and_removed_with_byte_accounting() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let scratch = root.path().join("scratch");
        let remote = root.path().join("remote.git");
        run_git(
            root.path(),
            &["init", "--bare", remote.to_str().expect("remote path")],
        );
        fs::create_dir(&scratch).expect("scratch");
        fs::write(scratch.join("generated.txt"), "generated bytes").expect("content");
        run_git(&scratch, &["init", "-b", "main"]);
        run_git(&scratch, &["config", "user.email", "homeboy@example.test"]);
        run_git(&scratch, &["config", "user.name", "Homeboy Test"]);
        run_git(&scratch, &["add", "."]);
        run_git(&scratch, &["commit", "-m", "initial"]);
        run_git(
            &scratch,
            &[
                "remote",
                "add",
                "origin",
                remote.to_str().expect("remote path"),
            ],
        );
        run_git(&scratch, &["push", "-u", "origin", "main"]);
        let mut resource = resource(&scratch, root.path());
        resource.lifecycle_state = "released".to_string();
        // Older provider registrations had no lease. Recovery must still
        // reconcile that owned resource after the normal safety gates.
        resource.lease_id.clear();
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![resource],
            },
        );

        let inventory = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(inventory.candidate_count, 1);
        assert!(inventory.estimated_bytes > 0);
        assert_eq!(inventory.reclaimed_bytes, 0);
        assert_eq!(inventory.candidates[0].owner_pid, u32::MAX);
        assert_eq!(inventory.candidates[0].lifecycle_state, "released");
        assert_eq!(
            inventory.candidates[0].reason,
            "recovery will be re-evaluated on apply"
        );

        let applied = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: 1,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(applied.applied_count, 1);
        assert_eq!(applied.reclaimed_bytes, inventory.estimated_bytes);
        assert!(!scratch.exists());
        let lease_rows = || read_index_at(data_root.path()).resources.len();
        assert_eq!(lease_rows(), 1, "the row still leads to its recovery");
        fs::remove_dir_all(data_root.path().join("artifacts")).expect("reclaim recovery");

        let repeated = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: 1,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert_eq!(repeated.applied_count, 0);
        assert_eq!(repeated.candidate_count, 0);
        assert_eq!(lease_rows(), 0, "nothing needs the row any more");
    }

    #[test]
    fn apply_revalidates_a_resource_that_becomes_live() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let scratch = root.path().join("scratch");
        fs::create_dir(&scratch).expect("scratch");
        let mut stored = resource(&scratch, root.path());
        stored.lifecycle_state = "released".to_string();
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![stored],
            },
        );

        let candidate = ControllerScratchCandidate {
            path: scratch.display().to_string(),
            run_id: "missing-terminal-run".to_string(),
            task_id: "task-1".to_string(),
            size_bytes: Some(0),
            inodes: None,
            owner_pid: u32::MAX,
            lease_id: "test-lease".to_string(),
            reason: String::new(),
            lifecycle_state: "released".to_string(),
            source_ref: None,
        };
        let index = read_index_at(data_root.path());
        let resource = &mut index.resources.into_iter().next().expect("resource");
        resource.owner_pid = std::process::id();
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![resource.clone()],
            },
        );

        assert!(matches!(
            remove_candidate_from_index(
                &read_index_at(data_root.path()),
                &observation,
                &WorkspaceUses::read(),
                &candidate,
                chrono::Utc::now(),
                None,
                Duration::ZERO,
                None,
                None,
            )
            .expect("remove"),
            ScratchRemoval::Skipped(reason) if reason == REMOVAL_RACE_REASON
        ));
        assert!(scratch.exists());
    }

    fn released_leases(data_root: &Path, count: usize) -> Vec<PathBuf> {
        let root = data_root.join("controller-scratch/attempts");
        let mut paths = Vec::new();
        let mut resources = Vec::new();
        for number in 0..count {
            let path = root.join(format!("attempt-{number:02}"));
            fs::create_dir_all(&path).unwrap();
            let mut row = resource(&path, &root);
            row.lease_id = format!("lease-{number:02}");
            row.lifecycle_state = "released".to_string();
            row.ephemeral = true;
            row.created_at = format!("2020-01-01T00:00:{number:02}Z");
            paths.push(path);
            resources.push(row);
        }
        write_index_at(
            data_root,
            &ControllerScratchIndex {
                schema: schema(),
                resources,
            },
        );
        paths
    }

    fn clean_released_leases(
        data_root: &Path,
        workspace_use: WorkspaceUseSource<'_>,
    ) -> ControllerScratchCleanupOutput {
        let (_observation_root, observation) = observation_store();
        let index_path = data_root.join("controller-scratch/resources.json");
        with_cleanup_lock(&index_path, true, None, || {
            cleanup_walk(
                &index_path,
                &observation,
                &test_recovery_retention(data_root),
                ControllerScratchCleanupOptions {
                    apply: true,
                    limit: 16,
                    full: true,
                    retention_override_seconds: Some(0),
                },
                None,
                None,
                workspace_use,
            )
        })
        .unwrap()
    }

    #[test]
    fn removals_share_a_recent_workspace_observation() {
        use std::cell::Cell;

        let _home = homeboy_core::test_support::HomeGuard::new();
        let data_root = tempfile::tempdir().unwrap();
        let paths = released_leases(data_root.path(), 9);
        let start = Instant::now();
        let time = Cell::new(start);
        let reads = Cell::new(0);
        let read = || {
            match reads.get() {
                0 | 1 => assert!(paths.iter().all(|path| path.exists())),
                2 => {
                    assert!(paths[..8].iter().all(|path| !path.exists()));
                    assert!(paths[8].exists());
                }
                _ => panic!("unexpected workspace observation"),
            }
            let uses = WorkspaceUses::read();
            reads.set(reads.get() + 1);
            // Simulate a slow read so measuring from its start would expire it
            // before the next candidate, even though it just completed.
            time.set(time.get() + Duration::from_secs(2));
            uses
        };
        let now = || {
            if reads.get() == 2 && !paths[7].exists() {
                time.set(start + Duration::from_secs(6));
            }
            time.get()
        };
        let output = clean_released_leases(
            data_root.path(),
            WorkspaceUseSource {
                read: &read,
                now: &now,
            },
        );
        assert_eq!(reads.get(), 3, "one walk read and two removal reads");
        assert_eq!(output.applied_count, 9);
        assert!(paths.iter().all(|path| !path.exists()));
    }

    #[test]
    fn a_workspace_in_use_is_kept_when_the_observation_is_shared() {
        use homeboy_core::child_reaper::ReapingChild;
        use std::cell::{Cell, RefCell};
        use std::process::{Command, Stdio};

        let _home = homeboy_core::test_support::HomeGuard::new();
        let data_root = tempfile::tempdir().unwrap();
        let paths = released_leases(data_root.path(), 3);
        let reads = Cell::new(0);
        let child = RefCell::new(None);
        let read = || {
            if reads.get() == 1 {
                // Use the middle lease only after the walk has admitted it.
                let mut process = ReapingChild::from(
                    Command::new("sh")
                        .args(["-c", "read -r unused"])
                        .current_dir(&paths[1])
                        .stdin(Stdio::piped())
                        .spawn()
                        .unwrap(),
                );
                let input = process.stdin.take().unwrap();
                child.replace(Some((process, input)));
            }
            reads.set(reads.get() + 1);
            WorkspaceUses::read()
        };
        let now = Instant::now();
        let output = clean_released_leases(
            data_root.path(),
            WorkspaceUseSource {
                read: &read,
                now: &|| now,
            },
        );
        assert_eq!(reads.get(), 2, "one walk read and one shared removal read");
        assert_eq!(output.candidate_count, 3);
        assert_eq!(output.applied_count, 2);
        assert_eq!(output.skipped.len(), 1);
        assert_eq!(output.skipped[0].path, paths[1].to_str().unwrap());
        assert_eq!(
            output.skipped[0].reason,
            "a live process uses this workspace"
        );
        assert!(paths[1].is_dir());
        assert!(!paths[0].exists());
        assert!(!paths[2].exists());
    }

    #[test]
    fn cleanup_commands_preserve_retention_override_and_action() {
        let options = ControllerScratchCleanupOptions {
            apply: true,
            limit: 3,
            full: false,
            retention_override_seconds: Some(2 * 86_400),
        };
        assert_eq!(
            cleanup_command(options),
            "homeboy cleanup --include controller-scratch --limit 3 --apply --older-than-days 2"
        );
        let detail = skipped_detail_metadata(
            &[],
            1,
            0,
            false,
            format!("{} --full", cleanup_command(options)),
        );
        assert_eq!(
            detail.export_command,
            "homeboy cleanup --include controller-scratch --limit 3 --apply --older-than-days 2 --full"
        );
    }

    fn clean_checkout(root: &Path, remote: &Path, name: &str) -> PathBuf {
        let scratch = root.join(name);
        fs::create_dir(&scratch).expect("scratch");
        fs::write(scratch.join("generated.txt"), name).expect("content");
        run_git(&scratch, &["init", "-b", "main"]);
        run_git(&scratch, &["config", "user.email", "homeboy@example.test"]);
        run_git(&scratch, &["config", "user.name", "Homeboy Test"]);
        run_git(&scratch, &["add", "."]);
        run_git(&scratch, &["commit", "-m", "initial"]);
        run_git(
            &scratch,
            &["remote", "add", "origin", remote.to_str().expect("remote")],
        );
        run_git(&scratch, &["push", "-u", "origin", "main"]);
        scratch
    }

    use homeboy_test_support::git::run as run_git;

    /// Build a source repository with one pushed commit on `main` plus a
    /// linked attempt worktree detached at that commit, exactly the shape
    /// `prepare_attempt_workspace` produces.
    fn attempt_worktree(root: &Path, lease: &Path) -> (PathBuf, PathBuf) {
        let remote = root.join("remote.git");
        run_git(root, &["init", "--bare", remote.to_str().expect("remote")]);
        let source = clean_checkout(root, &remote, "source");
        fs::create_dir_all(lease).expect("lease");
        let worktree = lease.join("workspace");
        run_git(
            &source,
            &[
                "worktree",
                "add",
                "--detach",
                worktree.to_str().expect("worktree"),
                "main",
            ],
        );
        (source, worktree)
    }

    /// The `.git` pointer file Git writes in a linked worktree names its exact
    /// registration. A normal checkout has no registration to prune.
    #[test]
    fn linked_worktree_registration_is_read_from_gits_own_pointer_file() {
        let root = tempfile::tempdir().expect("root");
        let lease = root.path().join("lease");
        let (source, worktree) = attempt_worktree(root.path(), &lease);

        let registration =
            linked_worktree_registration(&worktree).expect("linked worktree registration");
        assert_eq!(
            Path::new(&registration.source_root),
            source.canonicalize().expect("source").as_path()
        );
        assert_eq!(
            Path::new(&registration.path)
                .canonicalize()
                .expect("recorded worktree"),
            worktree.canonicalize().expect("worktree")
        );
        assert!(Path::new(&registration.registration).is_dir());
        assert!(
            Path::new(&registration.registration)
                .canonicalize()
                .expect("registration")
                .starts_with(
                    source
                        .join(".git/worktrees")
                        .canonicalize()
                        .expect("registrations")
                ),
            "registration must live under the source repository"
        );

        assert!(
            linked_worktree_registration(&source).is_none(),
            "a normal checkout has no linked registration"
        );
        assert!(
            linked_worktree_registration(&lease).is_none(),
            "a plain directory has no linked registration"
        );
    }

    /// The preservation proof, in both directions. A detached attempt worktree
    /// sitting on a pushed branch tip holds nothing unique; one commit later it
    /// holds the only copy of that commit.
    #[test]
    fn attempt_worktree_preservation_requires_an_anchoring_ref() {
        let root = tempfile::tempdir().expect("root");
        let lease = root.path().join("lease");
        let (source, worktree) = attempt_worktree(root.path(), &lease);

        assert!(
            attempt_worktree_commits_are_preserved(&worktree, &source),
            "a detached checkout at a pushed branch tip holds no unique commit"
        );

        fs::write(worktree.join("candidate.txt"), "candidate\n").expect("candidate");
        run_git(&worktree, &["add", "."]);
        run_git(&worktree, &["commit", "-m", "candidate"]);

        assert!(
            !attempt_worktree_commits_are_preserved(&worktree, &source),
            "a commit reachable only from the attempt HEAD must never be considered preserved"
        );

        // A linked worktree shares its source repository's object store, so a
        // branch created there anchors the same commit and the proof flips back.
        let head =
            homeboy_test_support::git::GitFixture::new(&worktree).execute(&["rev-parse", "HEAD"]);
        let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
        run_git(&source, &["branch", "adopted", &head]);
        assert!(
            attempt_worktree_commits_are_preserved(&worktree, &source),
            "an anchoring branch makes the same commit preserved"
        );
    }

    #[test]
    fn candidate_proof_waits_for_the_linked_index_lock_and_rejects_extra_state() {
        let root = tempfile::tempdir().expect("root");
        let lease = root.path().join("lease");
        let (_source, worktree) = attempt_worktree(root.path(), &lease);
        fs::write(
            worktree.join("generated.rs"),
            "pub const GENERATED: bool = true;\n",
        )
        .expect("candidate");
        run_git(&worktree, &["add", "generated.rs"]);
        run_git(&worktree, &["commit", "-m", "candidate"]);
        let candidate = git::run_git(&worktree, &["rev-parse", "HEAD"], "git rev-parse HEAD")
            .expect("candidate")
            .trim()
            .to_string();

        let index_lock = PathBuf::from(
            git::run_git(
                &worktree,
                &["rev-parse", "--absolute-git-dir"],
                "git rev-parse absolute git dir",
            )
            .expect("linked worktree git dir")
            .trim(),
        )
        .join("index.lock");
        fs::write(&index_lock, b"held by provider").expect("hold linked-worktree index lock");
        assert!(
            !workspace_matches_candidate_commit(&worktree, &candidate),
            "an owned index lock must retain the linked worktree"
        );
        fs::remove_file(&index_lock).expect("release linked-worktree index lock");
        assert!(
            workspace_matches_candidate_commit(&worktree, &candidate),
            "the candidate must converge after its exact lock clears"
        );

        for (path, reason) in [
            ("untracked.txt", "an untracked file"),
            ("vendor/package/index.js", "an untracked dependency tree"),
            ("generated.rs", "a tracked edit"),
        ] {
            let file = worktree.join(path);
            let original = fs::read(&file).ok();
            fs::create_dir_all(file.parent().expect("parent")).expect("parent dir");
            fs::write(&file, "extra\n").expect("extra state");
            assert!(
                !workspace_matches_candidate_commit(&worktree, &candidate),
                "{reason} is outside the candidate commit and must retain the worktree"
            );
            match original {
                Some(bytes) => fs::write(&file, bytes).expect("restore"),
                None => fs::remove_file(&file).expect("remove"),
            }
        }
        fs::remove_dir_all(worktree.join("vendor")).expect("remove vendor tree");

        run_git(
            &worktree,
            &["commit", "--allow-empty", "-m", "provider commit"],
        );
        assert!(
            !workspace_matches_candidate_commit(&worktree, &candidate),
            "a later provider commit must remain recoverable"
        );
    }

    #[test]
    fn terminal_compaction_authorization_converges_after_scheduler_stops() {
        let root = tempfile::tempdir().expect("root");
        let lease = root.path().join("lease");
        let (_source, worktree) = attempt_worktree(root.path(), &lease);
        let base = git::run_git(&worktree, &["rev-parse", "HEAD"], "git rev-parse HEAD")
            .expect("base")
            .trim()
            .to_string();
        fs::write(worktree.join("candidate.txt"), "candidate\n").expect("candidate");
        run_git(&worktree, &["add", "candidate.txt"]);
        let mut resource = resource(&lease, root.path());
        resource.attempt = 1;
        let candidate = crate::agent_task_scheduler::candidate_from_workspace(
            &worktree,
            &base,
            &resource.run_id,
            None,
        )
        .unwrap()
        .unwrap();
        resource.terminal_evidence = Some(serde_json::json!({
            "outcome": { "candidate": candidate },
            "compaction_authorization": {
                "outcome": "authorized", "reason": "provider_rotation", "candidate": candidate,
            },
        }));

        assert!(
            terminal_evidence_attempt_workspace_matches(&resource, &worktree),
            "durable authorization must allow cleanup to converge after an interrupted scheduler"
        );
    }

    /// #10568: cleanup must unregister through Git, not delete the directory
    /// behind it. Before this fix the source repository kept a live
    /// `.git/worktrees/<id>` entry after every reclaimed attempt.
    #[test]
    fn cleanup_unregisters_a_linked_attempt_worktree_instead_of_stranding_it() {
        // Workspace-use guards also consult the environment's Cook store.
        let _home = homeboy_core::test_support::HomeGuard::new();
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let lease = root.path().join("lease");
        let (source, worktree) = attempt_worktree(root.path(), &lease);
        let registration = linked_worktree_registration(&worktree)
            .expect("linked worktree registration")
            .registration;

        let mut stored = resource(&lease, root.path());
        stored.lifecycle_state = "released".to_string();
        stored.git_worktree = linked_worktree_registration(&worktree);
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: vec![stored],
            },
        );

        let preview = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 10,
                full: true,
                retention_override_seconds: None,
            },
        );
        assert_eq!(preview.candidate_count, 1, "{:?}", preview.skipped);
        assert_eq!(preview.registered_worktree_count, 1);

        let applied = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: 10,
                full: true,
                retention_override_seconds: None,
            },
        );
        assert_eq!(applied.applied_count, 1, "{:?}", applied.skipped);
        assert!(!lease.exists());
        assert!(
            !Path::new(&registration).exists(),
            "the Git registration must not outlive the worktree"
        );
        let listed = homeboy_test_support::git::GitFixture::new(&source).execute(&[
            "worktree",
            "list",
            "--porcelain",
        ]);
        assert!(
            !String::from_utf8_lossy(&listed.stdout).contains(worktree.to_str().expect("worktree")),
            "the source repository must no longer list the attempt worktree"
        );
    }

    #[test]
    fn scratch_limit_bounds_inspection_before_candidate_accounting() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let resources = (0..32)
            .map(|number| {
                let path = root.path().join(format!("lease-{number:02}"));
                fs::create_dir(&path).expect("lease");
                fs::write(path.join("evidence"), "retained evidence").expect("evidence");
                let mut stored = resource(&path, root.path());
                stored.lifecycle_state = "released".to_string();
                stored.ephemeral = true;
                stored
            })
            .collect();
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources,
            },
        );
        let output = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 1,
                full: true,
                retention_override_seconds: None,
            },
        );
        assert_eq!(
            output.candidate_count, 1,
            "limit must bound inspection, not only returned rows"
        );
        assert_eq!(output.candidates.len(), 1);
        assert_eq!(output.inspected_count, 1);
        assert_eq!(output.uninspected_resource_count, 31);
        assert!(output.has_more);
        assert!(output
            .next_command
            .as_deref()
            .is_some_and(|command| command.contains("--cursor controller-scratch:")));
        assert_eq!(
            output.drain_command,
            "homeboy cleanup --include controller-scratch --limit 10 --apply"
        );
        assert_eq!(fs::read_dir(root.path()).expect("leases").count(), 32);
    }

    #[test]
    fn scratch_cursor_advances_past_retained_rows_and_survives_apply_deletions() {
        // Whole-lease cleanup also reads live Cook ownership from the environment.
        let _home = homeboy_core::test_support::HomeGuard::new();
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let mut protected = Vec::new();
        let resources = (0..8)
            .map(|number| {
                let path = root.path().join(format!("lease-{number}"));
                fs::create_dir(&path).expect("lease");
                fs::write(path.join("evidence"), "evidence").expect("evidence");
                let mut stored = resource(&path, root.path());
                stored.lifecycle_state = "released".to_string();
                stored.ephemeral = true;
                // Start with a retained prefix and interleave further retained rows.
                if [0, 1, 4, 6].contains(&number) {
                    stored.owner_pid = std::process::id();
                    protected.push(path);
                }
                stored
            })
            .collect();
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources,
            },
        );
        let options = ControllerScratchCleanupOptions {
            apply: true,
            limit: 1,
            full: false,
            retention_override_seconds: Some(0),
        };
        let preview = cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: false,
                limit: 2,
                ..options
            },
        );
        assert_eq!(
            preview.candidate_count, 2,
            "retained prefix starved the page"
        );
        assert_eq!(preview.applied_count, 0);

        let mut cursor = None;
        let mut removed = 0;
        let mut inspected = 0;
        let mut skipped = 0;
        for _ in 0..8 {
            let page = cleanup_at_index(
                &data_root.path().join("controller-scratch/resources.json"),
                &observation,
                &test_recovery_retention(data_root.path()),
                options,
                cursor.as_deref(),
                None,
            )
            .expect("page");
            // `limit` bounds candidates; retained rows are walked past.
            assert!(page.candidate_count <= 1);
            if let Some(cursor) = cursor.as_deref() {
                assert!(page.candidate_detail.export_command.contains(cursor));
                assert!(page.skipped_detail.export_command.contains(cursor));
            }
            removed += page.applied_count;
            inspected += page.inspected_count;
            skipped += page.skipped_count;
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!((inspected, removed, skipped), (8, 4, 4));
        assert!(cursor.is_none());
        assert!(protected.iter().all(|path| path.join("evidence").is_file()));
        assert_eq!(
            fs::read_dir(root.path()).expect("remaining leases").count(),
            4
        );
    }

    /// An exhausted deadline still permits progress, and resumption must
    /// drain both the lease and recovery-evidence phases in bounded pages.
    #[test]
    fn public_cleanup_drains_large_store_with_bounded_evidence() {
        // Keep several pages in each phase without paying for thousands of
        // live-owner checks and index refreshes at the deletion boundary.
        const LEASE_COUNT: usize = 96;
        const PAGE_LIMIT: usize = 8;
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let _home = homeboy_core::test_support::HomeGuard::new();
        let roots = context.path_roots();
        let index_path = index_path().expect("index path");
        let root = roots.data().join("controller-scratch/attempts");
        let recovery = RecoveryRetention::configured().expect("recovery policy");
        let recovery_root = recovery.artifact_root.join(RECOVERY_DIR);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&recovery_root).unwrap();
        let mut resources = Vec::new();
        for number in 0..LEASE_COUNT {
            let path = root.join(format!("attempt-{number:04}"));
            fs::create_dir(&path).unwrap();
            let mut row = resource(&path, &root);
            row.run_id = format!("terminal-{number:04}");
            row.lifecycle_state = "released".to_string();
            row.ephemeral = true;
            row.created_at = format!("2020-01-01T00:{:02}:{:02}Z", number / 60, number % 60);
            let evidence = recovery_root.join(&row.run_id);
            fs::create_dir(&evidence).unwrap();
            fs::write(evidence.join("patch"), "retained patch").unwrap();
            resources.push(row);
        }
        let index = ControllerScratchIndex {
            schema: schema(),
            resources,
        };
        write_index_at_unlocked(&index_path, &index).unwrap();
        let options = ControllerScratchCleanupOptions {
            apply: true,
            limit: PAGE_LIMIT,
            full: false,
            retention_override_seconds: Some(0),
        };
        SIZE_WALK_CALLS.with(|calls| calls.set(0));
        let first = cleanup(options, None, Some(Instant::now())).unwrap();
        SIZE_WALK_CALLS.with(|calls| assert_eq!(calls.get(), 0));
        assert_eq!(first.candidate_count, 1);
        assert_eq!(first.applied_count, 1);
        assert!(first.has_more);
        assert_eq!(first.inspected_count, 1);
        assert_eq!(first.recovery_retained_count, 0);
        assert!(first.candidates[0].path.ends_with("attempt-0000"));
        let mut removed = first.applied_count;
        let mut retained = first.recovery_retained_count;
        let mut cursor = first.next_cursor;
        for _ in 0..2 * LEASE_COUNT.div_ceil(PAGE_LIMIT) + 2 {
            let Some(current) = cursor.as_deref() else {
                break;
            };
            let page = cleanup(options, Some(current), None).unwrap();
            assert!(page.candidate_count + page.recovery_retained_count <= options.limit);
            removed += page.applied_count;
            retained += page.recovery_retained_count;
            cursor = page.next_cursor;
        }
        assert!(cursor.is_none(), "both evidence phases must converge");
        assert_eq!(removed, LEASE_COUNT);
        assert_eq!(retained, LEASE_COUNT);
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
        let evidence_page = cleanup(
            options,
            Some("controller-scratch-recovery:"),
            Some(Instant::now()),
        )
        .unwrap();
        assert!(
            evidence_page.has_more,
            "recovery evidence must also be paged"
        );
        assert_eq!(evidence_page.recovery_retained_count, 1);
    }

    #[test]
    fn scratch_pagination_rejects_zero_limit_and_foreign_cursors() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let index = data_root.path().join("controller-scratch/resources.json");
        let recovery = test_recovery_retention(data_root.path());
        let options = ControllerScratchCleanupOptions {
            apply: false,
            limit: 1,
            full: false,
            retention_override_seconds: None,
        };
        assert!(cleanup_at_index(
            &index,
            &observation,
            &recovery,
            options,
            Some("other-category:cursor"),
            None
        )
        .is_err());
        assert!(cleanup_at_index(
            &index,
            &observation,
            &recovery,
            ControllerScratchCleanupOptions {
                limit: 0,
                ..options
            },
            None,
            None
        )
        .is_err());
    }

    /// A row leaves the index only once nothing needs it, and one pass drops
    /// every such row whatever its walk budget.
    #[test]
    fn apply_drops_converged_rows_and_keeps_every_row_still_needed() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let index_path = data_root.path().join("controller-scratch/resources.json");
        // Ten days old: past the interrupted window, inside a 14-day one.
        let aged = (chrono::Utc::now() - chrono::Duration::days(10)).to_rfc3339();
        let row = |name: &str| {
            let mut row = resource(&root.path().join(name), root.path());
            row.lease_id = name.to_string();
            row.run_id = format!("run-{name}");
            row.lifecycle_state = "interrupted".to_string();
            row.finalized_at = Some(aged.clone());
            row
        };

        let mut unfinalized = row("unfinalized");
        unfinalized.lifecycle_state = "active".to_string();
        unfinalized.finalized_at = None;
        let mut within_retention = row("within-retention");
        within_retention.lifecycle_state = "released".to_string();
        let live = row("live");
        fs::create_dir(&live.path).expect("live lease");

        // A registration Git still holds, locked so the pass cannot prune it.
        let mut stranded = row("stranded");
        let (_source, worktree) = attempt_worktree(root.path(), Path::new(&stranded.path));
        let registration = linked_worktree_registration(&worktree).expect("registration");
        fs::write(Path::new(&registration.registration).join("locked"), "held").expect("lock");
        fs::remove_dir_all(&stranded.path).expect("delete worktree behind git");
        // The same registration id, since reused by another worktree.
        let mut recycled = row("recycled");
        recycled.git_worktree = Some(ControllerScratchGitWorktree {
            path: format!("{}/workspace", recycled.path),
            ..registration.clone()
        });
        stranded.git_worktree = Some(registration);

        // Recovery written under the current artifact root, and recovery only
        // the row's evidence still points at.
        let recovered = row("recovered");
        let recovery_dir = lease_recovery_dir(&recovered, &data_root.path().join("artifacts"));
        fs::create_dir_all(&recovery_dir).expect("recovery");
        let artifact = root.path().join("elsewhere.patch");
        fs::write(&artifact, "patch").expect("artifact");
        let evidence = serde_json::json!({
            "workspace_recovery": { "state": "recovered", "patch": { "path": artifact } },
        });
        let mut recovered_elsewhere = row("recovered-elsewhere");
        recovered_elsewhere.terminal_evidence = Some(evidence);

        let kept = [
            unfinalized,
            within_retention,
            live,
            stranded,
            recovered,
            recovered_elsewhere,
        ];
        let expected: Vec<_> = kept.iter().map(|row| row.lease_id.clone()).collect();
        let mut resources: Vec<_> = (0..500)
            .map(|number| row(&format!("dead-{number}")))
            .collect();
        resources.push(recycled);
        resources.extend(kept);
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources,
            },
        );
        let retention = RecoveryRetention {
            released_min_age: std::time::Duration::from_secs(14 * 86_400),
            ..test_recovery_retention(data_root.path())
        };
        let pass = |apply, deadline| {
            cleanup_at_index(
                &index_path,
                &observation,
                &retention,
                ControllerScratchCleanupOptions {
                    apply,
                    limit: 1,
                    full: false,
                    retention_override_seconds: None,
                },
                None,
                deadline,
            )
            .expect("cleanup pass")
        };
        let rows = || -> Vec<_> {
            read_index_at(data_root.path())
                .resources
                .into_iter()
                .map(|row| row.lease_id)
                .collect()
        };

        pass(false, None);
        assert_eq!(rows().len(), 507, "a dry run drops nothing");
        pass(true, Some(Instant::now()));
        assert_eq!(rows(), expected);
    }

    #[test]
    fn late_release_and_finalize_of_a_dropped_lease_are_harmless() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let allocation = allocate_at(data_root.path(), "late-run", "plan", "task", 1);
        release_aged_attempt_by_exited_owner_for_test(&allocation).expect("release");
        fs::remove_dir_all(&allocation.path).expect("lease directory is gone");
        cleanup_at(
            data_root.path(),
            &observation,
            ControllerScratchCleanupOptions {
                apply: true,
                limit: 10,
                full: false,
                retention_override_seconds: None,
            },
        );
        assert!(read_index_at(data_root.path()).resources.is_empty());

        release_attempt(&allocation, "late", serde_json::Value::Null).expect("late release");
        finalize_run_at(data_root.path(), "late-run").expect("late finalize");
        assert!(read_index_at(data_root.path()).resources.is_empty());

        // An unregistered lease that still has bytes is not a dropped one.
        fs::create_dir_all(&allocation.path).expect("lease directory");
        assert!(release_attempt(&allocation, "late", serde_json::Value::Null).is_err());
    }

    /// The saved position is a place in creation order, so the walk resumes
    /// there after the row it names has left the index.
    #[test]
    fn walk_resumes_in_creation_order_after_its_row_is_dropped() {
        let _home = homeboy_core::test_support::HomeGuard::new();
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let lease = |name: &str, day: u32| {
            let path = root.path().join(name);
            fs::create_dir(&path).expect("lease");
            let mut row = resource(&path, root.path());
            row.lease_id = name.to_string();
            row.lifecycle_state = "released".to_string();
            row.ephemeral = true;
            row.created_at = format!("2024-01-0{day}T00:00:00Z");
            row
        };
        let mut retained = lease("retained", 1);
        retained.owner_pid = std::process::id();
        let rows = vec![
            lease("last", 4),
            lease("named", 2),
            retained,
            lease("next", 3),
        ];
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources: rows,
            },
        );
        let pass = || {
            cleanup_at(
                data_root.path(),
                &observation,
                ControllerScratchCleanupOptions {
                    apply: true,
                    limit: 1,
                    full: true,
                    retention_override_seconds: None,
                },
            )
        };

        let first = pass();
        assert!(first.candidates[0].path.ends_with("named"));
        let second = pass();
        assert!(
            !read_index_at(data_root.path())
                .resources
                .iter()
                .any(|row| row.lease_id == "named"),
            "the row the saved position names was dropped"
        );
        assert_eq!(second.inspected_count, 1, "the retained head was revisited");
        assert!(second.candidates[0].path.ends_with("next"));
    }

    /// Neither an idle pass nor one that only advances the walk rewrites the
    /// index, including one that retries a recovery it still cannot complete.
    #[test]
    fn passes_that_change_no_row_leave_the_index_file_untouched() {
        let data_root = tempfile::tempdir().expect("data root");
        let (_observation_root, observation) = observation_store();
        let root = tempfile::tempdir().expect("root");
        let index_path = data_root.path().join("controller-scratch/resources.json");
        let mut resources = Vec::new();
        for name in ["first", "second"] {
            let path = root.path().join(name);
            fs::create_dir(&path).expect("lease");
            let mut row = resource(&path, root.path());
            row.owner_pid = std::process::id();
            resources.push(row);
        }
        // Submodules are never recovered, so this lease is retried every pass.
        let remote = root.path().join("remote.git");
        run_git(root.path(), &["init", "--bare", remote.to_str().unwrap()]);
        let checkout = clean_checkout(root.path(), &remote, "submodule");
        let gitlink = format!("160000,{},vendor", "1".repeat(40));
        run_git(
            &checkout,
            &["update-index", "--add", "--cacheinfo", &gitlink],
        );
        let mut unrecoverable = resource(&checkout, root.path());
        unrecoverable.lifecycle_state = "released".to_string();
        resources.push(unrecoverable);
        write_index_at(
            data_root.path(),
            &ControllerScratchIndex {
                schema: schema(),
                resources,
            },
        );
        let pass = |deadline| {
            cleanup_at_index(
                &index_path,
                &observation,
                &test_recovery_retention(data_root.path()),
                ControllerScratchCleanupOptions {
                    apply: true,
                    limit: 10,
                    full: false,
                    retention_override_seconds: None,
                },
                None,
                deadline,
            )
            .expect("cleanup pass")
        };
        // The first pass records why the submodule checkout is retained.
        assert_eq!(pass(None).skipped_count, 3);
        // Every write replaces the file, so an unchanged mtime means no write.
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        File::options()
            .write(true)
            .open(&index_path)
            .and_then(|file| file.set_modified(old))
            .expect("age index");

        assert_eq!(pass(None).skipped_count, 3);
        let bounded = pass(Some(Instant::now()));
        assert_eq!((bounded.inspected_count, bounded.has_more), (1, true));
        assert_eq!(pass(None).inspected_count, 2, "the position was saved");
        assert_eq!(
            fs::metadata(&index_path).unwrap().modified().unwrap(),
            old,
            "the index was rewritten"
        );
    }

    /// A registration whose worktree directory is already gone is pruned by
    /// identity, and only when the registration still agrees it is ours.
    #[test]
    fn stranded_registrations_are_pruned_by_identity_only() {
        let root = tempfile::tempdir().expect("root");
        let lease = root.path().join("lease");
        let (_source, worktree) = attempt_worktree(root.path(), &lease);
        let registration =
            linked_worktree_registration(&worktree).expect("linked worktree registration");

        assert!(
            !prune_stranded_worktree_registration(&registration),
            "a live worktree must never have its registration pruned"
        );

        // Reproduce the historical leak: delete the directory behind Git.
        fs::remove_dir_all(&worktree).expect("delete worktree behind git");
        assert!(Path::new(&registration.registration).is_dir());

        let mismatched = ControllerScratchGitWorktree {
            path: worktree.display().to_string(),
            source_root: registration.source_root.clone(),
            registration: Path::new(&registration.registration)
                .parent()
                .expect("registrations")
                .join("some-other-attempt")
                .display()
                .to_string(),
        };
        assert!(
            !prune_stranded_worktree_registration(&mismatched),
            "a registration that does not name this worktree is not ours"
        );

        fs::write(Path::new(&registration.registration).join("locked"), "held")
            .expect("lock registration");
        assert!(
            !prune_stranded_worktree_registration(&registration),
            "a locked registration retains, exactly as `git worktree prune` does"
        );
        fs::remove_file(Path::new(&registration.registration).join("locked")).expect("unlock");

        assert!(prune_stranded_worktree_registration(&registration));
        assert!(!Path::new(&registration.registration).exists());
        assert!(
            !prune_stranded_worktree_registration(&registration),
            "pruning is idempotent"
        );
    }
}
