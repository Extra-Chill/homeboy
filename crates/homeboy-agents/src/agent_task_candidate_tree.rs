use homeboy_core::git::run_git_trimmed;
use homeboy_core::git::run_git_trimmed_with_env;
use std::path::Path;

use crate::agent_task::{AgentTaskCandidate, AgentTaskRequest};
use homeboy_core::{Error, Result};
use serde::Deserialize;

/// Authenticate a continuation against its immutable candidate, never patch evidence.
pub(crate) fn validate_gate_feedback_candidate_baseline(
    root: &Path,
    baseline: Option<&AgentTaskCandidate>,
) -> Result<AgentTaskCandidate> {
    let candidate = baseline.ok_or_else(|| {
        invalid("non-recoverable: baseline has no immutable candidate; run a new Cook")
    })?;
    crate::agent_task_promotion::validate_candidate_commit(root, candidate)?;
    validate_immutable_candidate_tree(root, &candidate.candidate_sha)?;
    Ok(candidate.clone())
}

pub(crate) const GATE_FEEDBACK_KIND: &str = "deterministic-gate-feedback";

/// Whether this follow-up requires a recorded candidate. Gate fixes always
/// require one; operator feedback after publication starts from the PR head.
pub fn continues_from_recorded_candidate(
    metadata: &serde_json::Value,
    inputs: &serde_json::Value,
) -> bool {
    match metadata
        .pointer("/cook_loop/kind")
        .and_then(serde_json::Value::as_str)
    {
        Some(GATE_FEEDBACK_KIND) => true,
        Some(crate::agent_task_cook_loop::OPERATOR_FEEDBACK_KIND) => {
            cook_loop_candidate_value(inputs).is_some()
        }
        _ => false,
    }
}

/// The recorded candidate before validation, also read by Lab plan staging.
pub fn cook_loop_candidate_value(inputs: &serde_json::Value) -> Option<&serde_json::Value> {
    inputs
        .pointer("/cook_loop/candidate_commit")
        .filter(|value| !value.is_null())
}

/// The immutable candidate a feedback request continues from.
pub(crate) fn cook_loop_candidate(request: &AgentTaskRequest) -> Option<AgentTaskCandidate> {
    AgentTaskCandidate::deserialize(cook_loop_candidate_value(&request.inputs)?).ok()
}

pub(crate) fn validate_immutable_candidate_tree(root: &Path, candidate_sha: &str) -> Result<()> {
    if !matches!(candidate_sha.len(), 40 | 64)
        || !candidate_sha.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid("adopted candidate has no valid immutable commit"));
    }
    let expected_tree =
        run_git_trimmed(root, &["rev-parse", &format!("{candidate_sha}^{{tree}}")])?;
    if workspace_tree(root)? != expected_tree {
        return Err(invalid(
            "candidate worktree differs from the adopted immutable commit",
        ));
    }
    Ok(())
}

/// Freeze the readable current workspace without modifying its index or checkout.
/// A published head is used directly; uncommitted adopted changes get a private
/// commit so provider admission still has an immutable baseline.
pub(crate) fn current_workspace_candidate(
    root: &Path,
) -> Result<crate::agent_task::AgentTaskCandidate> {
    let head = run_git_trimmed(root, &["rev-parse", "HEAD"])?;
    let tree = workspace_tree(root)?;
    let head_tree = run_git_trimmed(root, &["rev-parse", "HEAD^{tree}"])?;
    let commit = if tree == head_tree {
        head.clone()
    } else {
        // A merge pending on the checkout stays a merge: as a plain commit the
        // merged commits' content would become the candidate's own change.
        let mut parents = vec![head.clone()];
        parents.extend(homeboy_core::git::pending_merge(root)?);
        commit_with_parents(root, &parents, &tree)?
    };
    Ok(crate::agent_task::AgentTaskCandidate {
        excluded_dependency_paths: 0,
        base_sha: head,
        candidate_sha: commit,
        tree_sha: tree,
    })
}

/// An unreferenced commit of `tree` on `parent`.
pub(crate) fn commit_on(root: &Path, parent: &str, tree: &str) -> Result<String> {
    commit_with_parents(root, &[parent.to_string()], tree)
}

fn commit_with_parents(root: &Path, parents: &[String], tree: &str) -> Result<String> {
    let mut args = vec![
        "-c",
        "user.name=Homeboy",
        "-c",
        "user.email=homeboy@localhost",
        "commit-tree",
        tree,
        "-m",
        "homeboy: current Cook baseline",
    ];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    run_git_trimmed(root, &args)
}

/// The tree `git add --all` would commit in `root`, built in a private index
/// so the checkout's own index is untouched. It starts from that index, not
/// HEAD: a staged file the checkout tracks stays in the tree even when a local
/// exclude (such as `info/exclude`) names it, as it does for Git itself.
pub(crate) fn workspace_tree(root: &Path) -> Result<String> {
    let mut index = homeboy_core::git::private_index(root)?;
    let index_path = index.path().display().to_string();
    let own_index = root.join(run_git_trimmed(
        root,
        &["rev-parse", "--git-path", "index"],
    )?);
    let index_env = [("GIT_INDEX_FILE".into(), index_path)];
    match std::fs::File::open(own_index) {
        Ok(mut source) => {
            // Git uses the index mtime to decide when matching file stats are
            // racily clean and must be checked against the blob. Preserve the
            // timestamp of the exact index we read, even if Git replaces it.
            (|| -> std::io::Result<()> {
                let modified = source.metadata()?.modified()?;
                std::io::copy(&mut source, index.as_file_mut())?;
                index.as_file().set_modified(modified)
            })()
            .map_err(|error| invalid(&error.to_string()))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            run_git_trimmed_with_env(root, &["read-tree", "HEAD"], &index_env)?;
        }
        Err(error) => return Err(invalid(&error.to_string())),
    }
    run_git_trimmed_with_env(root, &["add", "--all"], &index_env)?;
    run_git_trimmed_with_env(root, &["write-tree"], &index_env)
}

fn invalid(message: &str) -> Error {
    Error::validation_invalid_argument(
        "gate_feedback_candidate_baseline",
        message.to_string(),
        None,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate_repo() -> (tempfile::TempDir, AgentTaskCandidate) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        homeboy_test_support::git::output(root, &["init", "-b", "main"]);
        homeboy_test_support::git::output(root, &["config", "user.name", "Homeboy Test"]);
        homeboy_test_support::git::output(root, &["config", "user.email", "test@example.test"]);
        std::fs::write(root.join("tracked.txt"), "base\n").unwrap();
        homeboy_test_support::git::output(root, &["add", "."]);
        homeboy_test_support::git::output(root, &["commit", "-m", "base"]);
        let base = homeboy_test_support::git::output(root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("tracked.txt"), "candidate\n").unwrap();
        std::fs::write(root.join("new.txt"), "new\n").unwrap();
        homeboy_test_support::git::output(root, &["add", "."]);
        homeboy_test_support::git::output(root, &["commit", "-m", "candidate"]);
        let sha = homeboy_test_support::git::output(root, &["rev-parse", "HEAD"]);
        let tree = homeboy_test_support::git::output(root, &["rev-parse", "HEAD^{tree}"]);
        (
            temp,
            AgentTaskCandidate {
                excluded_dependency_paths: 0,
                base_sha: base,
                candidate_sha: sha,
                tree_sha: tree,
            },
        )
    }

    #[test]
    fn immutable_candidate_tree_accepts_exact_commit_and_rejects_dirty_state() {
        let (temp, baseline) = candidate_repo();
        let sha = baseline.candidate_sha.as_str();
        validate_immutable_candidate_tree(temp.path(), sha).unwrap();
        std::fs::write(temp.path().join("tracked.txt"), "drift\n").unwrap();
        assert!(validate_immutable_candidate_tree(temp.path(), sha).is_err());
    }

    #[test]
    fn layered_remediation_uses_complete_candidate_commit() {
        let (temp, baseline) = candidate_repo();
        let candidate =
            validate_gate_feedback_candidate_baseline(temp.path(), Some(&baseline)).unwrap();
        assert_eq!(
            candidate.candidate_sha,
            homeboy_test_support::git::output(temp.path(), &["rev-parse", "HEAD"])
        );
        std::fs::write(temp.path().join("unrelated.txt"), "drift\n").unwrap();
        assert!(validate_gate_feedback_candidate_baseline(temp.path(), Some(&baseline)).is_err());
    }

    #[test]
    fn workspace_tree_keeps_a_staged_file_a_local_exclude_names() {
        // A candidate staged on an older HEAD tracks a file the checkout's
        // `info/exclude` lists; the tree is still the candidate's tree.
        let (temp, _) = candidate_repo();
        let root = temp.path();
        let exclude = root.join(homeboy_test_support::git::output(
            root,
            &["rev-parse", "--git-path", "info/exclude"],
        ));
        std::fs::write(exclude, "AGENTS.md\n").unwrap();
        std::fs::write(root.join("AGENTS.md"), "context\n").unwrap();
        homeboy_test_support::git::output(root, &["add", "--force", "AGENTS.md"]);

        assert_eq!(
            workspace_tree(root).unwrap(),
            homeboy_test_support::git::output(root, &["write-tree"])
        );
    }

    #[test]
    fn workspace_tree_checks_files_racy_with_the_source_index() {
        for (contents, changed) in [("candidate\n", false), ("different\n", true)] {
            let (temp, _) = candidate_repo();
            let root = temp.path();
            let git = |args: &[&str]| homeboy_test_support::git::output(root, args);
            git(&["config", "core.trustctime", "false"]);
            let tracked = root.join("tracked.txt");
            let index = root.join(git(&["rev-parse", "--git-path", "index"]));
            // Recreate a same-size edit in the index's timestamp tick,
            // without depending on the actual filesystem clock resolution.
            let tick = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
            std::fs::File::open(&tracked)
                .unwrap()
                .set_modified(tick)
                .unwrap();
            git(&["update-index", "--really-refresh"]);
            std::fs::File::open(&index)
                .unwrap()
                .set_modified(tick)
                .unwrap();
            std::fs::write(&tracked, contents).unwrap();
            std::fs::File::open(&tracked)
                .unwrap()
                .set_modified(tick)
                .unwrap();
            assert_eq!(
                workspace_tree(root).unwrap() != git(&["rev-parse", "HEAD^{tree}"]),
                changed,
                "contents: {contents:?}"
            );
        }
    }

    #[test]
    fn patch_carried_baselines_are_non_recoverable() {
        let (temp, _) = candidate_repo();
        let error = validate_gate_feedback_candidate_baseline(temp.path(), None).unwrap_err();
        assert!(error.message.contains("non-recoverable"));
    }
}
