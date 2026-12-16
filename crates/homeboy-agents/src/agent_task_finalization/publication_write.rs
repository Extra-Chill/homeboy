//! What a publication writes: a commit carrying only the candidate's own
//! change, and a destination branch moved only where no checkout loses state.

use std::collections::BTreeSet;
use std::path::Path;

use homeboy_core::git::{run_git_output, run_git_trimmed};
use homeboy_core::{Error, Result};

use crate::agent_task::AgentTaskCandidate;
use crate::agent_task_scheduler::HarvestError;
use crate::agent_task_service::CookDeliveryBlockerCode;

/// The one check that `published` carries exactly the candidate's own change
/// (#19861): the paths in `diff(published^, published)` must equal the paths
/// the candidate itself changed. Upstream commits the candidate's history sat
/// on above its base are not its change; publishing its tree on the base
/// would carry them into the pull request, so that is refused as
/// [`CookDeliveryBlockerCode::ForeignCommits`]. Commits already pushed to
/// `own_remote_ref` (`refs/remotes/<push_remote>/<head>`) are the
/// candidate's own, not upstream (#20406).
pub(super) fn ensure_delta_equivalent(
    root: &Path,
    candidate: &AgentTaskCandidate,
    published: &str,
    own_remote_ref: Option<&str>,
) -> Result<()> {
    let own_base = candidate_delta_base(root, candidate, own_remote_ref)?;
    let paths = |from: &str, to: &str| -> Result<BTreeSet<String>> {
        Ok(
            run_git_trimmed(root, &["diff", "--no-renames", "--name-only", from, to])?
                .lines()
                .map(str::to_string)
                .collect(),
        )
    };
    let published_paths = paths(&format!("{published}^1"), published)?;
    let own_paths = paths(&own_base, &candidate.tree_sha)?;
    if published_paths == own_paths {
        return Ok(());
    }
    let foreign: Vec<&String> = published_paths.symmetric_difference(&own_paths).collect();
    let mut error = Error::validation_invalid_argument(
        "candidate",
        format!(
            "the publication commit would not carry exactly the candidate's own change (from {own_base}); it differs on: {}",
            foreign
                .iter()
                .map(|path| path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None,
        None,
    );
    error.details["foreign_paths"] = serde_json::json!(foreign);
    Err(CookDeliveryBlockerCode::ForeignCommits.mark(error))
}

/// The commit the candidate's own change starts from: its base, unless its
/// history sits on upstream commits above the base, in which case the
/// upstream tip below the candidate's own commits (decided by the harvest
/// owner of "which commits are not the agent's"). The destination pushes, so
/// its own publication branch `own_remote_ref` is never upstream.
fn candidate_delta_base(
    root: &Path,
    candidate: &AgentTaskCandidate,
    own_remote_ref: Option<&str>,
) -> Result<String> {
    let base = &candidate.base_sha;
    let built_on_base = run_git_output(
        root,
        &[
            "merge-base",
            "--is-ancestor",
            base,
            &candidate.candidate_sha,
        ],
        "observe publication candidate ancestry",
    )?
    .status
    .success();
    if !built_on_base {
        // A replay onto a moved target: its tree is built on the base itself.
        return Ok(base.clone());
    }
    match crate::agent_task_scheduler::upstream_advance(
        root,
        base,
        &candidate.candidate_sha,
        own_remote_ref,
    ) {
        Ok(Some(advance)) if advance.tip != candidate.candidate_sha => Ok(advance.tip),
        // No upstream commits, the candidate merged upstream itself (#17346),
        // or the candidate is itself published history.
        Ok(_) => Ok(base.clone()),
        Err(HarvestError::CandidateBaseAdvanced { reason, .. }) => {
            Err(CookDeliveryBlockerCode::ForeignCommits.mark(Error::validation_invalid_argument(
                "candidate",
                format!("cannot isolate the candidate's own change from upstream commits above {base}: {reason}"),
                None,
                None,
            )))
        }
        Err(error) => Err(Error::git_command_failed(format!("{error:?}"))),
    }
}

/// Advance the local branch `head` to the published `commit` without moving
/// any checkout's HEAD under its index (#20291, #20360).
///
/// A branch another worktree has checked out is left behind its upstream. The
/// destination's own checked-out branch moves only when every local change is
/// already in `commit` byte for byte, so the move loses nothing and leaves no
/// phantom staged changes; otherwise it too stays behind its upstream.
pub(super) fn advance_publication_branch(root: &Path, head: &str, commit: &str) -> Result<()> {
    if homeboy_core::worktree::branch_checked_out_elsewhere(root, head)?.is_some() {
        return Ok(());
    }
    let checked_out = run_git_trimmed(root, &["symbolic-ref", "-q", "HEAD"]).ok();
    if checked_out.as_deref() != Some(format!("refs/heads/{head}").as_str()) {
        run_git_trimmed(root, &["branch", "--force", head, commit])?;
        return Ok(());
    }
    let quiet = |args: &[&str]| -> Result<bool> {
        Ok(run_git_output(root, args, "observe publication checkout")?
            .status
            .success())
    };
    if !quiet(&["diff", "--quiet"])? {
        return Ok(());
    }
    let staged = run_git_trimmed(root, &["diff", "--cached", "--no-renames", "--name-only"])?;
    let mut contained = vec!["diff", "--cached", "--quiet", commit, "--"];
    contained.extend(staged.lines());
    if staged.is_empty() || quiet(&contained)? {
        // A refusal (an untracked file in the way, a held index lock) leaves
        // the branch behind its upstream; say why instead of swallowing it.
        let reset = run_git_output(
            root,
            &["reset", "--quiet", "--merge", commit],
            "advance publication checkout",
        )?;
        if !reset.status.success() {
            homeboy_core::log_status!(
                "publish",
                "left {head} behind its published commit {commit}: git reset --merge failed: {}",
                String::from_utf8_lossy(&reset.stderr).trim()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_test_support::git::{output, run as git};

    fn repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q", "-b", "main"]);
        git(repo.path(), &["config", "user.email", "t@t"]);
        git(repo.path(), &["config", "user.name", "t"]);
        commit(repo.path(), "root.txt", "root");
        repo
    }

    fn commit(repo: &Path, name: &str, contents: &str) -> String {
        std::fs::write(repo.join(name), contents).unwrap();
        git(repo, &["add", name]);
        git(repo, &["commit", "-qm", name]);
        output(repo, &["rev-parse", "HEAD"])
    }

    fn publish(repo: &Path, candidate: &AgentTaskCandidate, parent: &str) -> Result<String> {
        use crate::agent_task_finalization::AgentTaskPrFinalizationBackend;
        let path = repo.to_str().unwrap();
        let mut backend = super::super::RealAgentTaskPrFinalizationBackend;
        let dates = backend.candidate_dates(path, &candidate.candidate_sha)?;
        backend.publish_tree(path, candidate, parent, Some("feature"), "publish", &dates)
    }

    /// #19861: a gated candidate whose parent is a descendant of the base,
    /// through upstream commits the provider fetched, never publishes as the
    /// base plus its full tree; it is refused as foreign commits. The
    /// candidate's own commits (several of them) on the base still publish.
    #[test]
    fn publication_commit_carries_only_the_candidates_own_change() {
        let repo = repo();
        let root = repo.path();
        let base = output(root, &["rev-parse", "HEAD"]);
        commit(root, "upstream.txt", "upstream");
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let gated = commit(root, "feature.txt", "feature");
        let candidate = AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: base.clone(),
            candidate_sha: gated.clone(),
            tree_sha: output(root, &["rev-parse", &format!("{gated}^{{tree}}")]),
        };

        let error = publish(root, &candidate, &base).unwrap_err();
        assert_eq!(
            CookDeliveryBlockerCode::of_error(&error),
            Some(CookDeliveryBlockerCode::ForeignCommits)
        );
        assert_eq!(
            error.details["foreign_paths"],
            serde_json::json!(["upstream.txt"])
        );

        git(root, &["reset", "-q", "--hard", &base]);
        git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
        commit(root, "first.txt", "first");
        let gated = commit(root, "second.txt", "second");
        let candidate = AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: base.clone(),
            candidate_sha: gated.clone(),
            tree_sha: output(root, &["rev-parse", &format!("{gated}^{{tree}}")]),
        };
        let published = publish(root, &candidate, &base).unwrap();
        assert_eq!(output(root, &["rev-parse", &format!("{published}^")]), base);
        assert_eq!(
            output(root, &["diff", "--name-only", &base, &published]),
            "first.txt\nsecond.txt"
        );
    }

    /// #20406: the destination pushes, so commits it already pushed to its
    /// own publication branch are the candidate's, not upstream. Base B, C1
    /// pushed to `origin/feature`, then a local C2: the candidate on B
    /// publishes both commits' change instead of refusing C1 as foreign.
    #[test]
    fn partly_pushed_publication_branch_is_the_candidates_own_change() {
        let repo = repo();
        let root = repo.path();
        let base = output(root, &["rev-parse", "HEAD"]);
        git(root, &["checkout", "-q", "-b", "feature"]);
        let pushed = commit(root, "c1.txt", "c1");
        git(
            root,
            &["update-ref", "refs/remotes/origin/feature", &pushed],
        );
        let gated = commit(root, "c2.txt", "c2");
        let candidate = AgentTaskCandidate {
            excluded_dependency_paths: 0,
            base_sha: base.clone(),
            candidate_sha: gated.clone(),
            tree_sha: output(root, &["rev-parse", &format!("{gated}^{{tree}}")]),
        };

        let published = publish(root, &candidate, &base).unwrap();

        assert_eq!(output(root, &["rev-parse", &format!("{published}^")]), base);
        assert_eq!(
            output(root, &["diff", "--name-only", &base, &published]),
            "c1.txt\nc2.txt"
        );
    }

    /// A destination on a detached HEAD, or on another branch, has the
    /// publication branch forced to the published commit while its own HEAD
    /// and index stay where they were.
    #[test]
    fn publication_branch_not_checked_out_is_forced_to_the_published_commit() {
        for detached in [true, false] {
            let repo = repo();
            let root = repo.path();
            let base = output(root, &["rev-parse", "HEAD"]);
            git(root, &["branch", "feature"]);
            git(root, &["checkout", "-q", "-b", "other"]);
            let published = commit(root, "published.txt", "published");
            git(root, &["reset", "-q", "--hard", &base]);
            if detached {
                git(root, &["checkout", "-q", "--detach", &base]);
            }

            advance_publication_branch(root, "feature", &published).unwrap();

            assert_eq!(output(root, &["rev-parse", "feature"]), published);
            assert_eq!(output(root, &["rev-parse", "HEAD"]), base);
            let symbolic = homeboy_test_support::git::GitFixture::new(root).execute(&[
                "symbolic-ref",
                "-q",
                "HEAD",
            ]);
            assert_eq!(symbolic.status.success(), !detached);
            assert_eq!(output(root, &["status", "--porcelain"]), "");
        }
    }

    /// #20406: when `git reset --merge` refuses to move the destination's own
    /// checked-out branch (an untracked file in the way), the publication is
    /// not failed; the branch stays behind and the untracked file survives.
    #[test]
    fn refused_checkout_reset_leaves_the_branch_behind() {
        let repo = repo();
        let root = repo.path();
        let base = output(root, &["rev-parse", "HEAD"]);
        git(root, &["checkout", "-q", "-b", "feature"]);
        let published = commit(root, "published.txt", "published");
        git(root, &["reset", "-q", "--hard", &base]);
        std::fs::write(root.join("published.txt"), "operator file").unwrap();

        advance_publication_branch(root, "feature", &published).unwrap();

        assert_eq!(output(root, &["rev-parse", "feature"]), base);
        assert_eq!(
            std::fs::read_to_string(root.join("published.txt")).unwrap(),
            "operator file"
        );
    }
}
