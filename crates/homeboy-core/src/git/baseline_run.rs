//! Run a command against an unmodified base commit without touching the
//! caller's working tree, index, or the repository-global stash (#14740).
//!
//! Agents comparing behaviour against the baseline used to reach for
//! `git stash && <test> ; git stash pop`. In a linked worktree that pushes
//! onto, and pops from, the stash stack every sibling worktree shares. This
//! primitive instead checks the base out into a throwaway detached worktree,
//! runs the command there, and removes the worktree afterwards.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use super::primitives::run_git;
use crate::error::{Error, Result};

const BASELINE_RUN_SCHEMA: &str = "homeboy/git-baseline-run/v1";
/// Captured stream bytes kept per stream; the tail is what diagnoses a run.
const STREAM_TAIL_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BaselineRunOutput {
    pub schema: String,
    /// Worktree whose base was exercised. It is never modified.
    pub worktree: String,
    pub base_ref: String,
    pub base_sha: String,
    /// Relative directory inside the baseline checkout the command ran in.
    pub cwd: String,
    pub command: Vec<String>,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Run `command` in a temporary detached checkout of `base_ref` (default
/// `HEAD`, which is the unmodified base of a Cook attempt worktree).
///
/// The command runs in the same repository-relative directory as `path`, so
/// `--path crates/foo` runs from `crates/foo` inside the baseline checkout.
pub fn run_against_base(
    path: &Path,
    base_ref: Option<&str>,
    command: &[String],
) -> Result<BaselineRunOutput> {
    let Some((program, args)) = command.split_first() else {
        return Err(Error::validation_invalid_argument(
            "command",
            "a command to run against the base is required after `--`",
            None,
            None,
        ));
    };
    let toplevel = PathBuf::from(
        run_git(
            path,
            &["rev-parse", "--show-toplevel"],
            "resolve worktree root",
        )?
        .trim(),
    );
    let prefix = run_git(
        path,
        &["rev-parse", "--show-prefix"],
        "resolve worktree prefix",
    )?
    .trim()
    .trim_end_matches('/')
    .to_string();
    let base_ref = base_ref.unwrap_or("HEAD").to_string();
    let base_sha = run_git(
        &toplevel,
        &["rev-parse", "--verify", &format!("{base_ref}^{{commit}}")],
        "resolve baseline commit",
    )?
    .trim()
    .to_string();

    let scratch = tempfile::Builder::new()
        .prefix("homeboy-baseline-")
        .tempdir()
        .map_err(|error| Error::internal_io(error.to_string(), None))?;
    let checkout = scratch.path().join("base");
    let checkout_arg = checkout.display().to_string();
    run_git(
        &toplevel,
        &[
            "worktree",
            "add",
            "--detach",
            "--quiet",
            &checkout_arg,
            &base_sha,
        ],
        "create baseline worktree",
    )?;
    let cwd = if prefix.is_empty() {
        checkout.clone()
    } else {
        checkout.join(&prefix)
    };
    let result = Command::new(program).args(args).current_dir(&cwd).output();
    // Always unregister the throwaway worktree, even when the command failed.
    let cleanup = run_git(
        &toplevel,
        &["worktree", "remove", "--force", &checkout_arg],
        "remove baseline worktree",
    );
    let output = result.map_err(|error| {
        Error::internal_io(
            format!("failed to run `{program}` against base {base_sha}: {error}"),
            None,
        )
    })?;
    cleanup?;
    let (stdout, stdout_truncated) = tail(&output.stdout);
    let (stderr, stderr_truncated) = tail(&output.stderr);
    Ok(BaselineRunOutput {
        schema: BASELINE_RUN_SCHEMA.to_string(),
        worktree: toplevel.display().to_string(),
        base_ref,
        base_sha,
        cwd: prefix,
        command: command.to_vec(),
        exit_code: output.status.code().unwrap_or(1),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

fn tail(bytes: &[u8]) -> (String, bool) {
    if bytes.len() <= STREAM_TAIL_BYTES {
        return (String::from_utf8_lossy(bytes).into_owned(), false);
    }
    let start = bytes.len() - STREAM_TAIL_BYTES;
    (String::from_utf8_lossy(&bytes[start..]).into_owned(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_against_base_without_touching_worktree_index_or_stash() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        homeboy_test_support::git::GitFixture::with_identity(repo, "t", "t@example.com")
            .output(&["init", "-q", "-b", "main"]);
        std::fs::create_dir(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/a.txt"), "base\n").unwrap();
        homeboy_test_support::git::GitFixture::with_identity(repo, "t", "t@example.com")
            .output(&["add", "."]);
        homeboy_test_support::git::GitFixture::with_identity(repo, "t", "t@example.com")
            .output(&["commit", "-qm", "base"]);
        std::fs::write(repo.join("sub/a.txt"), "candidate\n").unwrap();
        std::fs::write(repo.join("sub/new.txt"), "untracked\n").unwrap();
        homeboy_test_support::git::GitFixture::with_identity(repo, "t", "t@example.com")
            .output(&["add", "sub/a.txt"]);
        let status_before =
            homeboy_test_support::git::GitFixture::with_identity(repo, "t", "t@example.com")
                .output(&["status", "--porcelain"]);

        let output = run_against_base(
            &repo.join("sub"),
            None,
            &[
                "sh".into(),
                "-c".into(),
                "cat a.txt; test ! -e new.txt".into(),
            ],
        )
        .unwrap();

        assert_eq!(output.exit_code, 0, "{output:?}");
        assert_eq!(output.stdout, "base\n");
        assert_eq!(output.cwd, "sub");
        assert_eq!(
            homeboy_test_support::git::GitFixture::with_identity(repo, "t", "t@example.com")
                .output(&["status", "--porcelain"]),
            status_before
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("sub/a.txt")).unwrap(),
            "candidate\n"
        );
        assert!(
            homeboy_test_support::git::GitFixture::with_identity(repo, "t", "t@example.com")
                .output(&["stash", "list"])
                .is_empty()
        );
        assert_eq!(
            homeboy_test_support::git::GitFixture::with_identity(repo, "t", "t@example.com")
                .output(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );

        let failed = run_against_base(repo, None, &["false".into()]).unwrap();
        assert_ne!(failed.exit_code, 0);
        assert!(run_against_base(repo, None, &[]).is_err());
    }
}
