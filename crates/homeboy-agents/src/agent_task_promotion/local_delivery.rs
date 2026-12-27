//! Branch delivery for a green Cook that is not publishing a PR.

use std::path::Path;

use homeboy_core::git::{
    is_ancestor, merged_parents, pending_merge, record_pending_merge, run_git_trimmed,
};
use homeboy_core::Result;
use serde::Serialize;

use super::AgentTaskPromotionReport;

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "reason")]
pub(crate) enum LocalDelivery {
    Applied,
    Refused(Refusal),
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Refusal {
    DestinationChanged,
    DirtyWorktree,
    DivergedBranch,
    GitError(String),
}

pub(crate) fn advance(report: &AgentTaskPromotionReport, cook: &str) -> Option<LocalDelivery> {
    let path = Path::new(report.target.path.as_deref()?);
    let branch = report
        .target
        .branch
        .as_deref()
        .filter(|branch| *branch != "HEAD")?;
    let branch = format!("refs/heads/{branch}");
    let candidate = report.candidate.as_ref()?;
    Some(
        advance_branch(path, &branch, candidate, cook)
            .unwrap_or_else(|error| LocalDelivery::Refused(Refusal::GitError(error.message))),
    )
}

fn advance_branch(
    path: &Path,
    branch: &str,
    candidate: &crate::agent_task::AgentTaskCandidate,
    cook: &str,
) -> Result<LocalDelivery> {
    use LocalDelivery::{Applied, Refused};
    let git = |args: &[&str]| run_git_trimmed(path, args);
    if homeboy_core::git::output_allow_empty(path, &["symbolic-ref", "-q", "HEAD"]).as_deref()
        != Some(branch)
    {
        return Ok(Refused(Refusal::DestinationChanged));
    }
    super::destination::check_cook_owner(path, cook)?;
    let head = git(&["rev-parse", "HEAD"])?;
    let sha = &candidate.candidate_sha;
    let repo = path.to_string_lossy();
    if is_ancestor(&repo, sha, &head)? {
        return Ok(Applied);
    }
    if !is_ancestor(&repo, &head, sha)? {
        return Ok(Refused(Refusal::DivergedBranch));
    }
    for state in [
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        let state = git(&["rev-parse", "--path-format=absolute", "--git-path", state])?;
        if Path::new(&state).exists() {
            return Ok(Refused(Refusal::DirtyWorktree));
        }
    }
    let status = git(&[
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--ignore-submodules=none",
    ])?;
    let pending = pending_merge(path)?;
    if status.is_empty() && pending.is_empty() {
        git(&["merge", "--ff-only", "--no-overwrite-ignore", sha])?;
    } else {
        // Promotion deliberately leaves HEAD at the base and stages the gated
        // tree. Only that exact index, with no unstaged or untracked edits and
        // no foreign merge state, can be delivered without rewriting files.
        let parents = merged_parents(path, &candidate.base_sha, sha)?;
        if head != candidate.base_sha
            || !(pending.is_empty() || pending == parents)
            || !git(&[
                "diff",
                "--name-only",
                "--no-ext-diff",
                "--ignore-submodules=none",
            ])?
            .is_empty()
            || !git(&["ls-files", "--others", "--exclude-standard"])?.is_empty()
            || !git(&["ls-files", "--unmerged"])?.is_empty()
            || git(&["write-tree"])? != candidate.tree_sha
            || git(&["rev-parse", &format!("{sha}^{{tree}}")])? != candidate.tree_sha
        {
            return Ok(Refused(Refusal::DirtyWorktree));
        }
        git(&[
            "update-ref",
            "-m",
            "homeboy: deliver verified candidate",
            branch,
            sha,
            &head,
        ])?;
        if !pending.is_empty() {
            record_pending_merge(path, &[])?;
        }
    }
    if git(&["symbolic-ref", "-q", "HEAD"])? == branch
        && is_ancestor(&repo, sha, branch)?
        && is_ancestor(&repo, sha, "HEAD")?
    {
        Ok(Applied)
    } else {
        Ok(Refused(Refusal::DestinationChanged))
    }
}
