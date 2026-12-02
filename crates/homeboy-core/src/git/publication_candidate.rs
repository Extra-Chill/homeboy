use crate::{Error, Result};

/// Re-author a candidate tree for handoff without changing its parents, index,
/// or worktree. Internal candidate commits are evidence, not publication commits.
pub fn publication_candidate(path: &str, revision: &str, title: &str) -> Result<String> {
    if title.trim().is_empty() || title.contains('\n') {
        return Err(Error::validation_invalid_argument(
            "title",
            "candidate requires a nonempty single-line publication title",
            None,
            None,
        ));
    }
    let identity = super::validate_publication_identity(path)?;
    let git = |args: &[&str]| -> Result<String> {
        let output = crate::git::run_git_output(path.as_ref(), args, "git")
            .map_err(|e| Error::internal_io(e.to_string(), None))?;
        if !output.status.success() {
            return Err(Error::validation_invalid_argument(
                "candidate",
                String::from_utf8_lossy(&output.stderr).trim(),
                None,
                None,
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let tree = git(&["rev-parse", &format!("{revision}^{{tree}}")])?;
    let lineage = git(&["rev-list", "--parents", "-n", "1", revision])?;
    let mut args = vec!["commit-tree", &tree];
    for parent in lineage.split_whitespace().skip(1) {
        args.extend(["-p", parent]);
    }
    args.extend(["-m", title]);
    let output = crate::git::run_git_output_with_env(
        path.as_ref(),
        &args,
        "git",
        &[
            ("GIT_AUTHOR_NAME".to_string(), identity.name.to_string()),
            ("GIT_AUTHOR_EMAIL".to_string(), identity.email.to_string()),
            (
                "GIT_COMMITTER_NAME".to_string(),
                identity.committer_name.to_string(),
            ),
            (
                "GIT_COMMITTER_EMAIL".to_string(),
                identity.committer_email.to_string(),
            ),
        ],
    )
    .map_err(|e| Error::internal_io(e.to_string(), None))?;
    if !output.status.success() {
        return Err(Error::validation_invalid_argument(
            "candidate",
            String::from_utf8_lossy(&output.stderr).trim(),
            None,
            None,
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
