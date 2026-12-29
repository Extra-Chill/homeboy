use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::error::{Error, Result};

use super::{run_git_output_with_env_timeout, DEFAULT_GIT_READ_PROBE_TIMEOUT};

/// Resolve the canonical Git directory shared by a repository and its worktrees.
/// Use the caller's deadline when provided, otherwise the local Git probe budget.
pub fn git_common_dir(repository: &Path, deadline: Option<Instant>) -> Result<PathBuf> {
    resolve_common_dir(repository, deadline, false)?.ok_or_else(|| {
        Error::git_command_failed(format!("Not a Git checkout: {}", repository.display()))
    })
}

/// During inventory matching, an absent checkout is not an error or a Git probe.
pub(crate) fn checkout_common_dir(repository: &Path) -> Option<PathBuf> {
    resolve_common_dir(repository, None, true).ok().flatten()
}

fn resolve_common_dir(
    repository: &Path,
    deadline: Option<Instant>,
    skip_missing: bool,
) -> Result<Option<PathBuf>> {
    let context = "resolve Git common directory";
    let timeout = match deadline {
        Some(deadline) => deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| Error::git_command_failed(format!("{context}: deadline exhausted")))?,
        None => DEFAULT_GIT_READ_PROBE_TIMEOUT,
    };
    if !super::discovery_overridden() {
        match super::checkout_files(repository) {
            Ok(Some(checkout)) => return Ok(Some(checkout.common_dir)),
            Ok(None) if skip_missing => return Ok(None),
            _ => {}
        }
    }
    git_common_dir_via_git(repository, timeout).map(Some)
}

fn git_common_dir_via_git(repository: &Path, timeout: std::time::Duration) -> Result<PathBuf> {
    let context = "resolve Git common directory";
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
    fn common_dir_from_files_matches_git() {
        use homeboy_test_support::git::run as git;
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let source = temp.path().join("source");
        for name in ["repo", "source"] {
            git(temp.path(), &["init", "-q", name]);
            git(
                &temp.path().join(name),
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-qm",
                    "Initial",
                    "--allow-empty",
                ],
            );
        }
        git(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                "submodule",
            ],
        );
        git(&repo, &["worktree", "add", "--detach", "../linked"]);
        let linked = temp.path().join("linked");
        let subdir = linked.join("nested");
        std::fs::create_dir(&subdir).unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&linked, &alias).unwrap();

        for path in [repo.clone(), linked, subdir, repo.join("submodule"), alias] {
            let expected = git_common_dir_via_git(&path, DEFAULT_GIT_READ_PROBE_TIMEOUT).unwrap();
            let files = super::super::checkout_files(&path)
                .unwrap()
                .expect("file layout");
            assert_eq!(files.common_dir, expected, "{}", path.display());
            assert_eq!(git_common_dir(&path, None).unwrap(), expected);
        }
    }
}
