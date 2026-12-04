use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::error::{Error, Result};

use super::{run_git_output_with_env_timeout, DEFAULT_GIT_READ_PROBE_TIMEOUT};

/// Resolve the canonical Git directory shared by a repository and its worktrees.
/// Use the caller's deadline when provided, otherwise the local Git probe budget.
pub fn git_common_dir(repository: &Path, deadline: Option<Instant>) -> Result<PathBuf> {
    let context = "resolve Git common directory";
    let timeout = match deadline {
        Some(deadline) => deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| Error::git_command_failed(format!("{context}: deadline exhausted")))?,
        None => DEFAULT_GIT_READ_PROBE_TIMEOUT,
    };
    let args = ["rev-parse", "--git-common-dir"];
    let output = run_git_output_with_env_timeout(repository, &args, context, &[], timeout)?;
    super::primitives::ensure_git_success(repository, &args, context, &output)?;
    let raw = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    #[cfg(unix)]
    let path: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(raw);
    #[cfg(not(unix))]
    let text = String::from_utf8_lossy(raw);
    #[cfg(not(unix))]
    let path = std::ffi::OsStr::new(text.trim_end_matches('\r'));
    if path.is_empty() {
        return Err(Error::git_command_failed(format!(
            "{context}: empty Git output"
        )));
    }
    repository.join(path).canonicalize().map_err(|error| {
        Error::git_command_failed(format!("{context} for {}: {error}", repository.display()))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn common_dir_is_identical_through_a_symlink() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        homeboy_test_support::git::run(temp.path(), &["init", "-q", "repo"]);
        let canonical = repo.canonicalize().expect("canonical repo");
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&repo, &alias).expect("symlink to repo");
        let expected = canonical.join(".git");
        assert_eq!(git_common_dir(&canonical, None).unwrap(), expected);
        assert_eq!(git_common_dir(&alias, None).unwrap(), expected);
    }
}
