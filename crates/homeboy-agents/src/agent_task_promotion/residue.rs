//! Homeboy-owned destination residue (#18888).
//!
//! A promotion that stopped before its gates finished leaves its candidate
//! staged on the destination base, and a superseded attempt's alignment can
//! leave an earlier candidate staged too.
//! Before a newer candidate is materialized, any non-clean destination state
//! is snapshotted to `refs/homeboy/superseded-worktree/<run>`. State Homeboy
//! can attribute to itself (an index that is exactly a recorded Homeboy
//! candidate tree, with no unstaged or untracked edits) is then reset away.
//! Anything else stops promotion, and the error names the snapshot ref.

use homeboy_core::git::run_git_trimmed;
use homeboy_core::git::run_git_trimmed_with_env;
use std::path::Path;

use homeboy_core::{Error, Result};
use serde_json::{json, Value};

pub(crate) const SUPERSEDED_WORKTREE_REF_PREFIX: &str = "refs/homeboy/superseded-worktree";

/// A Cook's own pinned candidate: `refs/homeboy/candidates/<cook>`.
const COOK_CANDIDATE_REF_PREFIX: &str = "refs/homeboy/candidates/";

/// Ref namespaces whose commits are candidates Homeboy itself produced or
/// preserved. Their trees identify staged state as Homeboy's own.
const HOMEBOY_CANDIDATE_REF_PREFIXES: &[&str] = &[
    COOK_CANDIDATE_REF_PREFIX,
    "refs/homeboy/preserved-candidates/",
    "refs/homeboy/superseded/",
    "refs/homeboy/superseded-worktree/",
];

/// Snapshot and release non-clean destination state before a candidate is
/// materialized. Returns `None` for a clean destination, the snapshot
/// evidence after Homeboy-owned residue was reset to `HEAD`, and an error
/// naming the snapshot ref for edits Homeboy cannot attribute to itself.
/// A dry run reports what it would do and mutates nothing.
pub(crate) fn release_homeboy_residue(
    repo: &Path,
    run_id: &str,
    dry_run: bool,
) -> Result<Option<Value>> {
    let dirty_paths = run_git_trimmed(repo, &["status", "--porcelain", "--untracked-files=all"])?;
    if dirty_paths.is_empty() {
        return Ok(None);
    }
    let head = run_git_trimmed(repo, &["rev-parse", "HEAD"])?;
    let index_tree = run_git_trimmed(repo, &["write-tree"])?;
    let attributed = homeboy_owned_index(repo, &index_tree)?;
    let base_reference = format!(
        "{SUPERSEDED_WORKTREE_REF_PREFIX}/{}",
        homeboy_core::paths::sanitize_path_segment(run_id)
    );
    if dry_run {
        if attributed.is_none() {
            return Err(unattributed_error(&base_reference, &dirty_paths, true));
        }
        return Ok(Some(json!({
            "schema": "homeboy/promotion-destination-residue/v1",
            "head": head,
            "index_tree": index_tree,
            "attributed_to": attributed,
            "ref": base_reference,
            "dry_run": true,
        })));
    }
    let (reference, snapshot) = snapshot(repo, &head, &base_reference)?;
    let Some(attributed) = attributed else {
        return Err(unattributed_error(&reference, &dirty_paths, false));
    };
    run_git_trimmed(repo, &["reset", "--hard", "HEAD"])?;
    Ok(Some(json!({
        "schema": "homeboy/promotion-destination-residue/v1",
        "head": head,
        "index_tree": index_tree,
        "attributed_to": attributed,
        "ref": reference,
        "snapshot": snapshot,
    })))
}

/// The Homeboy ref whose tree the index exactly is, provided the working tree
/// holds nothing beyond the index (no unstaged or untracked edits).
fn homeboy_owned_index(repo: &Path, index_tree: &str) -> Result<Option<String>> {
    if !index_only(repo)? {
        return Ok(None);
    }
    homeboy_ref_with_tree(repo, index_tree)
}

/// Whether every change in the destination is staged: no unstaged or
/// untracked edits sit beside the index.
fn index_only(repo: &Path) -> Result<bool> {
    let unstaged = run_git_trimmed(repo, &["diff", "--name-only"])?;
    let untracked = run_git_trimmed(repo, &["ls-files", "--others", "--exclude-standard"])?;
    Ok(unstaged.is_empty() && untracked.is_empty())
}

/// The Homeboy candidate ref whose commit tree is `tree`, preferring a Cook's
/// own `refs/homeboy/candidates/<cook>` over preservation snapshots.
fn homeboy_ref_with_tree(repo: &Path, tree: &str) -> Result<Option<String>> {
    for prefix in HOMEBOY_CANDIDATE_REF_PREFIXES {
        let refs = run_git_trimmed(
            repo,
            &["for-each-ref", "--format=%(refname) %(objectname)", prefix],
        )?;
        for line in refs.lines() {
            let Some((name, object)) = line.split_once(' ') else {
                continue;
            };
            if run_git_trimmed(repo, &["rev-parse", &format!("{object}^{{tree}}")])
                .ok()
                .as_deref()
                == Some(tree)
            {
                return Ok(Some(name.to_string()));
            }
        }
    }
    Ok(None)
}

/// The Homeboy candidate a dirty destination holds: the ref whose tree is the
/// destination tree, and the Cook that ref belongs to when it is a Cook's own
/// candidate ref. Recovery names it instead of a bare tree mismatch (#20458).
pub(crate) fn destination_left_by(
    repo: &Path,
    destination_tree: &str,
) -> Option<super::promote::CandidateLeftBy> {
    let candidate_ref = homeboy_ref_with_tree(repo, destination_tree).ok()??;
    Some(super::promote::CandidateLeftBy {
        cook_id: candidate_ref
            .strip_prefix(COOK_CANDIDATE_REF_PREFIX)
            .map(str::to_string),
        candidate_ref,
    })
}

/// A Cook that ends without publishing leaves its candidate staged on the
/// branch head, while its candidate ref already keeps that work. Restore the
/// destination to the branch head so the leftovers cannot block another
/// Cook on the same branch (#20458). Only a destination whose changes are all
/// staged and exactly this Cook's pinned candidate tree is reset; anything
/// else is left untouched. Returns whether the destination was restored.
pub(crate) fn restore_unpublished_cook_destination(repo: &Path, cook: &str) -> Result<bool> {
    let dirty = run_git_trimmed(repo, &["status", "--porcelain", "--untracked-files=all"])?;
    if dirty.is_empty() || !index_only(repo)? {
        return Ok(false);
    }
    let reference = format!("{}{cook}", COOK_CANDIDATE_REF_PREFIX);
    let Ok(candidate_tree) = run_git_trimmed(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{reference}^{{tree}}"),
        ],
    ) else {
        return Ok(false);
    };
    if run_git_trimmed(repo, &["write-tree"])? != candidate_tree {
        return Ok(false);
    }
    run_git_trimmed(repo, &["reset", "--hard", "--quiet", "HEAD"])?;
    Ok(true)
}

/// Record index, working tree and untracked files as one commit on `head`,
/// through a private index so the destination index is untouched. Never
/// overwrites an earlier snapshot: a taken ref gets a numbered sibling.
fn snapshot(repo: &Path, head: &str, base_reference: &str) -> Result<(String, String)> {
    let index_file = homeboy_core::git::private_index(repo)?;
    let index = index_file.path();
    let index_env = [(
        "GIT_INDEX_FILE".into(),
        index.to_string_lossy().into_owned(),
    )];
    run_git_trimmed_with_env(repo, &["read-tree", head], &index_env)?;
    run_git_trimmed_with_env(repo, &["add", "--all"], &index_env)?;
    let tree = run_git_trimmed_with_env(repo, &["write-tree"], &index_env)?;
    let commit = run_git_trimmed(
        repo,
        &[
            "-c",
            "user.name=Homeboy",
            "-c",
            "user.email=homeboy@localhost",
            "commit-tree",
            &tree,
            "-p",
            head,
            "-m",
            "homeboy: destination state before candidate promotion",
        ],
    )?;
    for suffix in 1.. {
        let reference = if suffix == 1 {
            base_reference.to_string()
        } else {
            format!("{base_reference}-{suffix}")
        };
        match run_git_trimmed(repo, &["rev-parse", "--verify", "--quiet", &reference]) {
            Ok(existing) if existing == commit => return Ok((reference, commit)),
            Ok(_) => continue,
            Err(_) => {
                run_git_trimmed(repo, &["update-ref", &reference, &commit, ""])?;
                return Ok((reference, commit));
            }
        }
    }
    unreachable!("an unbounded suffix search always returns")
}

fn unattributed_error(reference: &str, dirty_paths: &str, dry_run: bool) -> Error {
    let preserved = if dry_run {
        format!("promotion would preserve them at {reference}")
    } else {
        format!("preserved at {reference}")
    };
    let mut error = Error::validation_invalid_argument(
        "to_worktree",
        format!(
            "candidate destination must be clean: edits Homeboy cannot attribute to its own candidates are {preserved}"
        ),
        None,
        None,
    );
    error.details["destination_snapshot_ref"] = json!(reference);
    error.details["destination_paths"] = json!(dirty_paths.lines().collect::<Vec<_>>());
    error
}
