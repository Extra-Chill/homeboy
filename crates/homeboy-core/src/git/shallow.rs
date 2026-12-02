//! Read-only source preflight, separate from admission's explicit network mutation.
use crate::{Error, Result};
use std::path::Path;

pub fn is_shallow_repository(path: &Path) -> Result<bool> {
    Ok(crate::git::run_git_trimmed(
        path,
        &["rev-parse", "--is-shallow-repository"],
        "inspect shallow source",
    )? == "true")
}

/// Returns a fetchable remote only when history needs deepening. Never fetches.
pub fn shallow_source_remote(path: &Path) -> Result<Option<String>> {
    if !is_shallow_repository(path)? {
        return Ok(None);
    }
    let remotes = crate::git::run_git_trimmed(path, &["remote"], "inspect shallow source")?;
    let branch = crate::git::run_git_trimmed(
        path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        "inspect shallow source",
    )
    .ok();
    let preferred = branch.and_then(|branch| {
        crate::git::run_git_trimmed(
            path,
            &["config", "--get", &format!("branch.{branch}.remote")],
            "inspect shallow source",
        )
        .ok()
    });
    let remote = preferred
        .filter(|remote| remote != "." && remotes.lines().any(|name| name == remote))
        .or_else(|| {
            remotes
                .lines()
                .find(|name| *name == "origin")
                .map(str::to_string)
        })
        .or_else(|| remotes.lines().next().map(str::to_string));
    let Some(remote) = remote else {
        return Err(Error::validation_invalid_argument(
            "source",
            "source checkout is shallow and has no fetchable remote; configure a remote before admission",
            Some(path.display().to_string()),
            None,
        ));
    };
    crate::git::run_git_trimmed(
        path,
        &["remote", "get-url", &remote],
        "inspect shallow source",
    )?;
    Ok(Some(remote))
}

/// Admission only: fetch objects without updating branch/tag refs or the worktree.
pub fn deepen_shallow_source(path: &Path) -> Result<()> {
    if let Some(remote) = shallow_source_remote(path)? {
        crate::git::run_git_trimmed(
            path,
            &[
                "fetch",
                "--unshallow",
                "--no-tags",
                "--no-write-fetch-head",
                &remote,
                "HEAD",
            ],
            "inspect shallow source",
        )?;
        if is_shallow_repository(path)? {
            return Err(Error::validation_invalid_argument(
                "source",
                "source checkout remains shallow after fetch --unshallow",
                Some(path.display().to_string()),
                None,
            ));
        }
    }
    Ok(())
}
