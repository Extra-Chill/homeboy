//! Detection of foreign `git stash` entries landing in an attempt candidate
//! (#14740).
//!
//! `refs/stash` is repository-global: every linked worktree shares one stash
//! stack. When sibling fanout attempts run concurrently and one of them pops
//! the stack, it can apply another attempt's work into its own working tree.
//! The resulting candidate silently carries foreign code.
//!
//! Homeboy snapshots the stack when it prepares an attempt worktree. At
//! harvest it compares that snapshot with the current stack: an entry that
//! existed before the attempt started was, by construction, not created by
//! the attempt. If such an entry has vanished *and* its content is present in
//! the attempt's candidate, the attempt popped foreign work and the candidate
//! must not be promoted.

use std::path::Path;

use serde::{Deserialize, Serialize};

use super::primitives_query::{output_allow_empty, output_optional};
use crate::error::{Error, Result};

/// One entry of the shared stash stack, identified by its immutable commit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StashEntry {
    pub oid: String,
    pub subject: String,
}

/// Evidence that a candidate carries content from a pre-existing stash entry
/// that vanished from the shared stack while the attempt ran.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForeignStashPop {
    pub oid: String,
    pub subject: String,
    /// Branch named by the stash subject (`WIP on <branch>:` / `On <branch>:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stash_branch: Option<String>,
    /// Paths whose stashed content is byte-identical in the candidate.
    pub paths: Vec<String>,
}

/// Read the repository's shared stash stack without modifying it.
pub fn stash_entries(repo: &Path) -> Result<Vec<StashEntry>> {
    let output =
        output_allow_empty(repo, &["stash", "list", "--format=%H%x09%gs"]).ok_or_else(|| {
            Error::git_command_failed(format!("git stash list failed in {}", repo.display()))
        })?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let (oid, subject) = line.split_once('\t').unwrap_or((line, ""));
            let oid = oid.trim();
            (!oid.is_empty()).then(|| StashEntry {
                oid: oid.to_string(),
                subject: subject.to_string(),
            })
        })
        .collect())
}

/// Branch label recorded in a stash subject, if any.
pub fn stash_subject_branch(subject: &str) -> Option<String> {
    let rest = subject
        .strip_prefix("WIP on ")
        .or_else(|| subject.strip_prefix("On "))?;
    let (branch, _) = rest.split_once(':')?;
    let branch = branch.trim();
    (!branch.is_empty()).then(|| branch.to_string())
}

/// Entries present in `before` that vanished from the current stack and whose
/// content landed in `candidate` (relative to `base`).
pub fn foreign_stash_pops(
    repo: &Path,
    before: &[StashEntry],
    base: &str,
    candidate: &str,
) -> Result<Vec<ForeignStashPop>> {
    if before.is_empty() {
        return Ok(Vec::new());
    }
    let current = stash_entries(repo)?;
    let mut pops = Vec::new();
    for entry in before {
        if current.iter().any(|now| now.oid == entry.oid) {
            continue;
        }
        let paths = landed_paths(repo, &entry.oid, base, candidate);
        if paths.is_empty() {
            continue;
        }
        pops.push(ForeignStashPop {
            oid: entry.oid.clone(),
            subject: entry.subject.clone(),
            stash_branch: stash_subject_branch(&entry.subject),
            paths,
        });
    }
    Ok(pops)
}

/// Paths whose stashed blob equals the candidate's blob and differs from base.
fn landed_paths(repo: &Path, stash: &str, base: &str, candidate: &str) -> Vec<String> {
    let mut sources: Vec<(String, String)> = Vec::new();
    let worktree_parent = format!("{stash}^1");
    if let Some(changed) = output_optional(
        repo,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            &worktree_parent,
            stash,
        ],
    ) {
        sources.extend(
            changed
                .lines()
                .map(|path| (stash.to_string(), path.to_string())),
        );
    }
    let untracked = format!("{stash}^3");
    if output_optional(repo, &["rev-parse", "--verify", "--quiet", &untracked]).is_some() {
        if let Some(listed) = output_optional(repo, &["ls-tree", "-r", "--name-only", &untracked]) {
            sources.extend(
                listed
                    .lines()
                    .map(|path| (untracked.clone(), path.to_string())),
            );
        }
    }
    let mut landed: Vec<String> = sources
        .into_iter()
        .filter(|(tree, path)| {
            let stashed = blob(repo, tree, path);
            let in_candidate = blob(repo, candidate, path);
            stashed == in_candidate && in_candidate != blob(repo, base, path)
        })
        .map(|(_, path)| path)
        .collect();
    landed.sort();
    landed.dedup();
    landed
}

fn blob(repo: &Path, rev: &str, path: &str) -> Option<String> {
    output_optional(
        repo,
        &["rev-parse", "--verify", "--quiet", &format!("{rev}:{path}")],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        (dir, base)
    }

    fn candidate(dir: &Path) -> String {
        git(dir, &["add", "-A"]);
        let tree = git(dir, &["write-tree"]);
        git(
            dir,
            &["commit-tree", &tree, "-p", "HEAD", "-m", "candidate"],
        )
    }

    #[test]
    fn sibling_pop_of_a_pre_existing_entry_is_foreign_only_when_it_lands() {
        let (dir, base) = repo();
        let repo = dir.path().join("repo");
        // A sibling worktree stashes its work on the shared stack.
        let sibling = dir.path().join("sibling");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "fix/other",
                sibling.to_str().unwrap(),
            ],
        );
        std::fs::write(sibling.join("a.txt"), "foreign\n").unwrap();
        std::fs::write(sibling.join("new.txt"), "foreign new\n").unwrap();
        git(
            &sibling,
            &["stash", "push", "-q", "-u", "-m", "sibling work"],
        );

        // The attempt worktree is prepared and snapshots the stack.
        let attempt = dir.path().join("attempt");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                attempt.to_str().unwrap(),
            ],
        );
        let before = stash_entries(&attempt).unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(
            stash_subject_branch(&before[0].subject).as_deref(),
            Some("fix/other")
        );

        // Own unrelated work is never foreign.
        std::fs::write(attempt.join("mine.txt"), "mine\n").unwrap();
        let clean = candidate(&attempt);
        assert!(foreign_stash_pops(&attempt, &before, &base, &clean)
            .unwrap()
            .is_empty());

        // Popping the sibling's entry lands its content in the candidate.
        git(&attempt, &["stash", "pop", "-q"]);
        let tainted = candidate(&attempt);
        let pops = foreign_stash_pops(&attempt, &before, &base, &tainted).unwrap();
        assert_eq!(pops.len(), 1);
        assert_eq!(pops[0].oid, before[0].oid);
        assert_eq!(pops[0].stash_branch.as_deref(), Some("fix/other"));
        assert_eq!(
            pops[0].paths,
            vec!["a.txt".to_string(), "new.txt".to_string()]
        );

        // A vanished entry whose content did not land (its owner popped it)
        // is not attributed to this attempt.
        assert!(foreign_stash_pops(&attempt, &before, &base, &clean)
            .unwrap()
            .is_empty());
    }
}
