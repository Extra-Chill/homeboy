//! Per-worktree Cook authority and lossless reset admission.

use homeboy_core::git::run_git_trimmed;
use std::path::{Path, PathBuf};

use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct Owner {
    cook: String,
    branch: String,
}

fn marker(repo: &Path) -> Result<PathBuf> {
    Ok(
        PathBuf::from(run_git_trimmed(repo, &["rev-parse", "--absolute-git-dir"])?)
            .join("homeboy-cook-owner.json"),
    )
}

#[derive(Debug)]
pub struct DestinationOwnerMismatch(pub String);
impl std::fmt::Display for DestinationOwnerMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for DestinationOwnerMismatch {}

pub(crate) fn owner_mismatch(message: impl Into<String>) -> Error {
    let source = DestinationOwnerMismatch(message.into());
    Error::validation_invalid_argument("destination_owner", source.to_string(), None, None)
        .with_source(source)
        .with_retryable(false)
}

/// Called only at durable destination creation, never at mutation admission.
pub(crate) fn record(repo: &Path, cook: &str) -> Result<()> {
    let owner = Owner {
        cook: cook.to_string(),
        branch: run_git_trimmed(repo, &["symbolic-ref", "--short", "HEAD"])?,
    };
    let path = marker(repo)?;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(
                &serde_json::to_vec(&owner).map_err(|e| Error::internal_io(e.to_string(), None))?,
            )
            .map_err(|e| Error::internal_io(e.to_string(), None))?;
            file.sync_all()
                .map_err(|e| Error::internal_io(e.to_string(), None))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => check(repo, Some(cook)),
        Err(e) => Err(Error::internal_io(e.to_string(), None)),
    }
}

fn read_owner(repo: &Path) -> Result<Option<Owner>> {
    match std::fs::read(marker(repo)?) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| owner_mismatch(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(owner_mismatch(e.to_string())),
    }
}

/// Admission uses the marker, never the run that provisioned the worktree.
/// The marked Cook owns the destination only while it still owns live work
/// ([`crate::agent_task_service::cook_live_run_in_store`]): a cancelled or
/// settled owner never supersedes a new Cook (#19810).
pub(crate) fn live_owner(
    store: &crate::agent_task_lifecycle::AgentTaskLifecycleStore,
    repo: &Path,
    cook: &str,
) -> Result<Option<String>> {
    let Some(owner) = read_owner(repo)? else {
        return Ok(None);
    };
    Ok((!acts_for(&owner.cook, cook)
        && crate::agent_task_service::cook_live_run_in_store(store, &owner.cook).is_some())
    .then_some(owner.cook))
}

/// Unmanaged Git checkouts remain caller-owned. A recorded destination admits
/// its owner, a retry of the owner's lineage, and a Cook succeeding a terminal
/// owner (which first preserves the owner's staged candidate).
pub(crate) fn check(repo: &Path, cook: Option<&str>) -> Result<()> {
    admit(repo, cook, true)
}

/// A run claims through its Cook: an attempt by its id prefix, a retry by its
/// `retry_of` lineage. A run never takes over another Cook's destination.
pub(crate) fn check_run(repo: &Path, run: Option<&str>) -> Result<()> {
    admit(repo, run, false)
}

/// Attempt ids are `<cook>-attempt-<n>-<suffix>` (`cook_attempt_run_id`), so
/// an attempt maps to its Cook without reading lifecycle state.
fn acts_for(owner: &str, run: &str) -> bool {
    run == owner
        || run
            .strip_prefix(owner)
            .is_some_and(|rest| rest.starts_with("-attempt-"))
}

/// What the durable lifecycle says about `claimant` against `owner`. An
/// unreadable record proves nothing, so it admits nothing.
fn lifecycle_admits(owner: &str, claimant: &str, succeed: bool) -> Option<bool> {
    let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok()?;
    if let Ok(record) = store.read_record(claimant) {
        let root = crate::agent_task_lifecycle::retry_root_run_id_in_store(&store, &record).ok()?;
        if acts_for(owner, &root) {
            return Some(false);
        }
    }
    (succeed && cook_can_be_succeeded(owner)).then_some(true)
}

/// A new Cook may take over `owner`'s destination and publication once the
/// owner is durably terminal and no driver is live. An unreadable record
/// proves nothing, so it admits nothing.
pub fn cook_can_be_succeeded(owner: &str) -> bool {
    let succeedable = || -> Option<bool> {
        let store =
            crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().ok()?;
        Some(
            !crate::agent_task_service::cook_driver_is_live(owner).ok()?
                && store.read_record(owner).ok()?.state().is_terminal(),
        )
    };
    succeedable().unwrap_or(false)
}

fn admit(repo: &Path, claimant: Option<&str>, succeed: bool) -> Result<()> {
    let path = marker(repo)?;
    let Some(owner) = read_owner(repo)? else {
        return Ok(());
    };
    let branch = run_git_trimmed(repo, &["symbolic-ref", "--short", "HEAD"])?;
    let admitted = match claimant {
        _ if branch != owner.branch => None,
        Some(run) if acts_for(&owner.cook, run) => Some(false),
        Some(run) => lifecycle_admits(&owner.cook, run, succeed),
        None => None,
    };
    match (admitted, claimant) {
        (Some(true), Some(cook)) => {
            preserve_candidate(repo, &owner.cook)?;
            write_owner(
                &path,
                &Owner {
                    cook: cook.to_string(),
                    branch,
                },
            )
        }
        (Some(_), _) => Ok(()),
        (None, _) => Err(owner_mismatch(format!(
            "destination belongs to Cook {} on {}, not {:?} on {}",
            owner.cook, owner.branch, claimant, branch
        ))),
    }
}

fn write_owner(path: &Path, owner: &Owner) -> Result<()> {
    let staged = path.with_extension("json.next");
    std::fs::write(
        &staged,
        serde_json::to_vec(owner).map_err(|e| Error::internal_io(e.to_string(), None))?,
    )
    .and_then(|()| std::fs::rename(&staged, path))
    .map_err(|e| Error::internal_io(e.to_string(), None))
}

/// Must succeed before any destructive recovery operation. The index is the
/// candidate, not HEAD; commit-tree leaves both index and working tree intact.
pub(crate) fn before_reset(repo: &Path, cook: &str) -> Result<()> {
    check(repo, Some(cook))?;
    preserve_candidate(repo, cook)
}

/// Keep a staged candidate reachable at `refs/homeboy/candidates/<cook>`.
fn preserve_candidate(repo: &Path, cook: &str) -> Result<()> {
    let tree = run_git_trimmed(repo, &["write-tree"])?;
    let head_tree = run_git_trimmed(repo, &["rev-parse", "HEAD^{tree}"])?;
    if tree != head_tree {
        let reference = format!("refs/homeboy/candidates/{cook}");
        run_git_trimmed(repo, &["check-ref-format", &reference])?;
        let head = run_git_trimmed(repo, &["rev-parse", "HEAD"])?;
        let recipe = crate::agent_task_service::load_recipe(cook).ok();
        // Before a publication title exists, keep the destination's own subject.
        // This ref only makes the staged tree reachable, even without a recipe.
        let title = match recipe
            .as_ref()
            .and_then(|recipe| recipe.finalization["title"].as_str())
            .filter(|title| !title.trim().is_empty())
        {
            Some(title) => title.to_owned(),
            None => run_git_trimmed(repo, &["log", "-1", "--format=%s", &head])?,
        };
        homeboy_core::git::validate_publication_identity(&repo.to_string_lossy())?;
        let commit = run_git_trimmed(repo, &["commit-tree", &tree, "-p", &head, "-m", &title])?;
        run_git_trimmed(repo, &["update-ref", &reference, &commit])?;
    }
    Ok(())
}
