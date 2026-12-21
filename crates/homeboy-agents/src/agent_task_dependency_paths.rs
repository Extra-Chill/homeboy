//! Dependency setup runs before the provider in an owned attempt worktree.
//! Compare Git-visible content (including mode and symlink target), not file
//! timestamps or dependency directory names.
use std::path::{Path, PathBuf};

use homeboy_core::git::{private_index, run_git_trimmed, run_git_trimmed_with_env};
use homeboy_core::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::agent_task_candidate_tree::workspace_tree;
use crate::agent_task_generated_paths::{changed_paths, paths, restore};

#[derive(Serialize, Deserialize)]
pub(crate) struct DependencyPaths {
    before: String,
    after: String,
}

impl DependencyPaths {
    fn location(root: &Path) -> Result<PathBuf> {
        Ok(root.join(run_git_trimmed(
            root,
            &["rev-parse", "--git-path", "homeboy-dependency-paths.json"],
        )?))
    }

    pub(crate) fn capture(root: &Path, before: String) -> Result<Option<Self>> {
        let after = workspace_tree(root)?;
        Ok((before != after).then_some(Self { before, after }))
    }

    pub(crate) fn record(root: &Path, before: String) -> Result<()> {
        if let Some(manifest) = Self::capture(root, before)? {
            let location = Self::location(root)?;
            let bytes = serde_json::to_vec(&manifest)
                .map_err(|err| Error::internal_json(err.to_string(), None))?;
            std::fs::write(&location, bytes).map_err(|err| {
                Error::internal_io(err.to_string(), Some(location.display().to_string()))
            })?;
        }
        Ok(())
    }

    pub(crate) fn load(root: &Path) -> Result<Option<Self>> {
        let location = Self::location(root)?;
        match std::fs::read(&location) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|err| {
                Error::internal_json(err.to_string(), Some(location.display().to_string()))
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(Error::internal_io(
                err.to_string(),
                Some(location.display().to_string()),
            )),
        }
    }

    /// Restore only setup-written paths that still match the post-setup tree.
    /// Check the result before handing its immutable tree to promotion: path
    /// restoration must not silently discard a provider's file/dir replacement.
    pub(crate) fn filter(&self, root: &Path, tree: &str) -> Result<(String, usize)> {
        let setup = changed_paths(root, &self.before, &self.after, "--diff-filter=AMDT")?;
        let edited = changed_paths(root, &self.after, tree, "--diff-filter=AMDT")?;
        let edited: std::collections::BTreeSet<_> = paths(&edited).collect();
        let excluded: Vec<_> = paths(&setup)
            .filter(|path| !edited.contains(path))
            .map(<[u8]>::to_vec)
            .collect();
        if excluded.is_empty() {
            return Ok((tree.to_string(), 0));
        }
        let index = private_index(root)?;
        let env = [("GIT_INDEX_FILE".into(), index.path().display().to_string())];
        run_git_trimmed_with_env(root, &["read-tree", tree], &env)?;
        restore(root, &self.before, Some(index.path()), &excluded)?;
        let filtered = run_git_trimmed_with_env(root, &["write-tree"], &env)?;
        let rewritten = changed_paths(root, tree, &filtered, "--diff-filter=AMDT")?;
        let remaining = changed_paths(root, &self.before, &filtered, "--diff-filter=AMDT")?;
        let excluded: std::collections::BTreeSet<_> = excluded.iter().map(Vec::as_slice).collect();
        if paths(&rewritten).any(|path| !excluded.contains(path))
            || paths(&remaining).any(|path| excluded.contains(path))
        {
            return Err(Error::invalid_argument(
                "candidate",
                "Cannot exclude dependency setup paths without changing other candidate paths",
            ));
        }
        Ok((filtered, excluded.len()))
    }
}
