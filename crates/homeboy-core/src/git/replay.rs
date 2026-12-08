//! Replaying a change onto a newer commit without touching any checkout.
//!
//! The one owner of "does this change apply onto that commit, and what does a
//! conflict mean": every caller that replays a candidate onto a moved base
//! reads [`Replay`] instead of interpreting `merge-tree` exit codes itself.

use std::path::Path;

use crate::error::{Error, Result};

/// The result of replaying a change onto a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replay {
    /// The change applies cleanly; `tree` is `onto` plus the change.
    Clean { tree: String },
    /// The change conflicts with `onto` at `paths`.
    Conflict { paths: Vec<String> },
}

impl Replay {
    /// Whether `onto` already holds the change: a clean replay writes `onto`'s
    /// own tree.
    pub fn is_contained_in(&self, root: &Path, onto: &str) -> Result<bool> {
        match self {
            Self::Clean { tree } => {
                let onto_tree =
                    crate::git::run_git_trimmed(root, &["rev-parse", &format!("{onto}^{{tree}}")])?;
                Ok(*tree == onto_tree)
            }
            Self::Conflict { .. } => Ok(false),
        }
    }
}

/// Replay `change` onto `onto`, measuring the change from `merge_base` when
/// given (only the commits above it are replayed) and from the merge base of
/// the two commits otherwise.
///
/// Cook workspaces are blobless partial clones: the merge reads blobs the
/// clone never fetched, which Git fetches from the promisor remote on demand.
pub fn replay_onto(
    root: &Path,
    merge_base: Option<&str>,
    onto: &str,
    change: &str,
) -> Result<Replay> {
    let merge_base = merge_base.map(|base| format!("--merge-base={base}"));
    let mut args = vec!["merge-tree", "--write-tree", "--name-only", "--no-messages"];
    args.extend(merge_base.as_deref());
    args.extend([onto, change]);
    let output = crate::git::run_git_output(root, &args, "replay change")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    match output.status.code() {
        Some(0) => Ok(Replay::Clean {
            tree: lines.next().unwrap_or_default().to_string(),
        }),
        Some(1) => {
            let mut paths: Vec<String> = Vec::new();
            for path in lines.skip(1) {
                if !paths.iter().any(|seen| seen == path) {
                    paths.push(path.to_string());
                }
            }
            Ok(Replay::Conflict { paths })
        }
        _ => Err(Error::git_command_failed(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        crate::test_support::run_git_fixture_command(cwd, args);
    }

    fn sha(cwd: &Path, rev: &str) -> String {
        crate::git::run_git_trimmed(cwd, &["rev-parse", rev]).unwrap()
    }

    fn commit(cwd: &Path, path: &str, contents: &str) -> String {
        std::fs::write(cwd.join(path), contents).unwrap();
        git(cwd, &["add", "."]);
        git(cwd, &["commit", "-qm", path]);
        sha(cwd, "HEAD")
    }

    /// One primitive answers clean, contained and conflicting replays, and a
    /// conflict names its paths.
    #[test]
    fn replay_reports_clean_contained_and_conflicting_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Fixture"],
            &["config", "user.email", "fixture@example.invalid"],
        ] {
            git(root, args);
        }
        let base = commit(root, "shared.txt", "base\n");
        let change = commit(root, "change.txt", "change\n");
        git(root, &["checkout", "-q", &base]);
        let moved = commit(root, "other.txt", "other\n");

        let clean = replay_onto(root, None, &moved, &change).unwrap();
        assert!(matches!(clean, Replay::Clean { .. }), "{clean:?}");
        assert!(!clean.is_contained_in(root, &moved).unwrap());

        // A target that already merged the change contains it.
        git(root, &["merge", "-q", "--no-edit", &change]);
        let merged = sha(root, "HEAD");
        let contained = replay_onto(root, None, &merged, &change).unwrap();
        assert!(contained.is_contained_in(root, &merged).unwrap());

        // Only the delta above `merge_base` is replayed.
        git(root, &["checkout", "-q", &base]);
        let conflicting = commit(root, "shared.txt", "target\n");
        git(root, &["checkout", "-q", &change]);
        let edit = commit(root, "shared.txt", "agent\n");
        assert_eq!(
            replay_onto(root, Some(&change), &conflicting, &edit).unwrap(),
            Replay::Conflict {
                paths: vec!["shared.txt".to_string()]
            }
        );
        let delta_only = replay_onto(root, Some(&change), &moved, &edit).unwrap();
        let Replay::Clean { tree } = delta_only else {
            panic!("{delta_only:?}");
        };
        let listed = crate::git::run_git_trimmed(root, &["ls-tree", "--name-only", &tree]).unwrap();
        assert_eq!(listed, "other.txt\nshared.txt");
    }
}
