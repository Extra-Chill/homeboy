use homeboy_core::error::{Error, Result};
use std::path::Path;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct AgentTaskCandidateFingerprint {
    pub schema: String,
    pub target_path: String,
    pub head: String,
    pub changed_files: Vec<String>,
    /// Full workspace content, without changing the real index.
    pub tree: String,
}

/// A provider can promote to a non-Git workspace. That capability is valid for
/// promotion, but deliberately cannot authorize GitHub PR finalization.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentTaskPromotionCandidate {
    Git {
        fingerprint: AgentTaskCandidateFingerprint,
    },
    NonGit {
        disposition: String,
    },
}

/// One field of candidate identity that differs between two observations.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct CandidateIdentityDifference {
    pub field: &'static str,
    pub expected: String,
    pub actual: String,
}

impl std::fmt::Display for CandidateIdentityDifference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} expected {}, actual {}",
            self.field, self.expected, self.actual
        )
    }
}

/// The identity fields that differ between two observations of a candidate.
///
/// A Git candidate is its HEAD and its content tree. How a workspace holds
/// that content (the staged/unstaged split in `changed_files`) and where it
/// lives (`target_path`) are not the candidate: a gate runs on the pinned HEAD
/// and tree, so only those fields can make its verdict stale (#18812).
pub fn candidate_identity_differences(
    expected: &AgentTaskPromotionCandidate,
    actual: &AgentTaskPromotionCandidate,
) -> Vec<CandidateIdentityDifference> {
    let difference = |field, expected: &str, actual: &str| {
        (expected != actual).then(|| CandidateIdentityDifference {
            field,
            expected: expected.to_string(),
            actual: actual.to_string(),
        })
    };
    match (expected, actual) {
        (
            AgentTaskPromotionCandidate::Git {
                fingerprint: expected,
            },
            AgentTaskPromotionCandidate::Git {
                fingerprint: actual,
            },
        ) => [
            difference("head", &expected.head, &actual.head),
            difference("tree", &expected.tree, &actual.tree),
        ]
        .into_iter()
        .flatten()
        .collect(),
        (
            AgentTaskPromotionCandidate::NonGit {
                disposition: expected,
            },
            AgentTaskPromotionCandidate::NonGit {
                disposition: actual,
            },
        ) => difference("disposition", expected, actual)
            .into_iter()
            .collect(),
        (expected, actual) => {
            let kind = |candidate: &AgentTaskPromotionCandidate| match candidate {
                AgentTaskPromotionCandidate::Git { .. } => "git",
                AgentTaskPromotionCandidate::NonGit { .. } => "non_git",
            };
            difference("kind", kind(expected), kind(actual))
                .into_iter()
                .collect()
        }
    }
}

/// The candidate a workspace is when it is not a Git worktree, or `None` when it
/// is one.
fn non_git_candidate(path: &str) -> Result<Option<AgentTaskPromotionCandidate>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        // External providers may return an opaque target path that is not
        // materialized on this host. It remains promotable, but is never PR
        // finalizable because it has no Git candidate proof.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(AgentTaskPromotionCandidate::NonGit {
                disposition: "target_not_materialized".to_string(),
            }));
        }
        Err(error) => {
            return Err(Error::internal_io(
                error.to_string(),
                Some(path.to_string()),
            ));
        }
    };
    if !metadata.is_dir() {
        return Err(Error::validation_invalid_argument(
            "candidate",
            "promotion target must be a directory",
            Some(path.to_string()),
            None,
        ));
    }
    Ok(
        (!is_git_worktree(path)?).then(|| AgentTaskPromotionCandidate::NonGit {
            disposition: "not_a_git_worktree".to_string(),
        }),
    )
}

/// Identify the checkout by the commit it is on, without reading its index or
/// working tree: work that starts from a commit has no uncommitted content.
pub(crate) fn committed_candidate(path: &str) -> Result<AgentTaskPromotionCandidate> {
    if let Some(candidate) = non_git_candidate(path)? {
        return Ok(candidate);
    }
    let head = rev_parse(path, "HEAD")?;
    let tree = rev_parse(path, &format!("{head}^{{tree}}"))?;
    git_candidate(path, head, Vec::new(), tree)
}

/// Identify the Git workspace by HEAD and its final content tree.
pub fn candidate_fingerprint(path: &str) -> Result<AgentTaskPromotionCandidate> {
    observe_candidate(path, None)
}

/// Build the checkpoint from the applied immutable tree. Gate admission
/// independently hashes the destination after the checkpoint callback.
pub(super) fn applied_candidate(path: &str, tree: &str) -> Result<AgentTaskPromotionCandidate> {
    observe_candidate(path, Some(tree))
}

fn observe_candidate(
    path: &str,
    applied_tree: Option<&str>,
) -> Result<AgentTaskPromotionCandidate> {
    if let Some(candidate) = non_git_candidate(path)? {
        return Ok(candidate);
    }
    let git = |args: &[&str]| {
        homeboy_core::git::run_git_bytes_with_env(
            Path::new(path),
            args,
            "fingerprint candidate workspace",
            &[],
        )
    };
    let head = rev_parse(path, "HEAD")?;
    reject_gitlinks(&git)?;
    let untracked = paths(git(&["ls-files", "--others", "--exclude-standard", "-z"])?);
    let mut changed_files = changed_paths(&git, &untracked)?;
    for relative in &untracked {
        validate_untracked(path, relative)?;
    }
    let tree = match applied_tree {
        Some(tree) => tree.to_owned(),
        None => candidate_tree(path)?,
    };
    changed_files.sort();
    changed_files.dedup();
    git_candidate(path, head, changed_files, tree)
}

fn rev_parse(path: &str, revision: &str) -> Result<String> {
    homeboy_core::git::run_git_bytes_with_env(
        Path::new(path),
        &["rev-parse", revision],
        "fingerprint candidate workspace",
        &[],
    )
    .map(|bytes| text(bytes).trim().to_string())
}

pub(super) fn git_candidate(
    path: &str,
    head: String,
    changed_files: Vec<String>,
    tree: String,
) -> Result<AgentTaskPromotionCandidate> {
    Ok(AgentTaskPromotionCandidate::Git {
        fingerprint: AgentTaskCandidateFingerprint {
            schema: "homeboy/agent-task-candidate-fingerprint/v2".to_string(),
            target_path: std::fs::canonicalize(path)
                .map_err(|error| Error::internal_io(error.to_string(), Some(path.to_string())))?
                .display()
                .to_string(),
            head,
            changed_files,
            tree,
        },
    })
}

/// The candidate tree overlays the working tree on the real index's content. It
/// authenticates a candidate across time: a promotion records it, and
/// moving-base recovery re-derives it to prove the destination still holds the
/// exact promoted content.
///
/// The scratch index is seeded from the real index's tree, not from `HEAD`, so
/// force-added ignored paths absent from `HEAD` stay in the tree. That tree is
/// written from a copy of the real index: `git write-tree` rewrites the index
/// it reads and needs its lock, and a fingerprint must neither mutate the
/// workspace nor fail while another Git process holds `index.lock`.
///
/// Only the tree crosses into the scratch index, never the copied stat cache.
/// `git add` skips any file whose stat still matches a cached entry, so a file
/// modified without a stat change would keep its stale blob and the tree would
/// describe content that is not on disk. `read-tree` writes entries with no
/// stat data, so every working-tree file is re-hashed.
fn candidate_tree(path: &str) -> Result<String> {
    let scratch = || homeboy_core::git::private_index(Path::new(path));
    let real_index = text(homeboy_core::git::run_git_bytes_with_env(
        Path::new(path),
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        "fingerprint candidate workspace",
        &[],
    )?);
    let real_index = Path::new(real_index.trim());
    let candidate = scratch()?;
    let git = |index: &tempfile::NamedTempFile, args: &[&str], context: &str| {
        homeboy_core::git::run_git_bytes_with_env(
            Path::new(path),
            args,
            context,
            &[(
                "GIT_INDEX_FILE".to_string(),
                index.path().display().to_string(),
            )],
        )
    };
    // A checkout without an index (for example `worktree add --no-checkout`)
    // has staged nothing beyond `HEAD`.
    let staged_tree = if real_index.exists() {
        let staged = scratch()?;
        std::fs::copy(real_index, staged.path()).map_err(|error| {
            Error::internal_io(error.to_string(), Some(real_index.display().to_string()))
        })?;
        text(git(&staged, &["write-tree"], "write real index tree")?)
    } else {
        "HEAD".to_string()
    };
    git(
        &candidate,
        &["read-tree", staged_tree.trim()],
        "seed candidate tree index from real index tree",
    )?;
    stage_with_stat_retry(|| git(&candidate, &["add", "-A"], "stage candidate tree").map(|_| ()))?;
    Ok(
        text(git(&candidate, &["write-tree"], "write candidate tree")?)
            .trim()
            .to_string(),
    )
}

/// A disappearing file can race Git's directory scan. Retry only that failure,
/// once; other failures (including permissions and index locks) remain fatal.
fn stage_with_stat_retry(mut stage: impl FnMut() -> Result<()>) -> Result<()> {
    match stage() {
        Err(error)
            if error.details["stderr"]
                .as_str()
                .is_some_and(|stderr| stderr.contains("unable to stat")) =>
        {
            stage()
        }
        result => result,
    }
}

fn is_git_worktree(path: &str) -> Result<bool> {
    let args = ["rev-parse", "--is-inside-work-tree"];
    let context = "check candidate is a Git worktree";
    let output = homeboy_core::git::run_git_output(Path::new(path), &args, context)?;
    if output.status.success() {
        return Ok(text(output.stdout).trim() == "true");
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A .git entry means this was intended as Git. Its failure is malformed or
    // inaccessible state, not a portable non-Git provider target.
    if stderr.contains("not a git repository") && !Path::new(path).join(".git").exists() {
        return Ok(false);
    }
    // Re-run through the checked path so the failure carries its full evidence.
    homeboy_core::git::run_git_bytes_with_env(Path::new(path), &args, context, &[]).map(|_| false)
}

fn reject_gitlinks(git: &impl Fn(&[&str]) -> Result<Vec<u8>>) -> Result<()> {
    for args in [
        ["diff", "--raw", "-z", "--cached"].as_slice(),
        ["diff", "--raw", "-z"].as_slice(),
    ] {
        if text(git(args)?)
            .split('\0')
            .any(|entry| entry.starts_with(":160000 ") || entry.get(8..15) == Some("160000 "))
        {
            return Err(Error::validation_invalid_argument(
                "candidate",
                "gitlink/submodule changes are unsupported for candidate finalization",
                None,
                None,
            ));
        }
    }
    Ok(())
}

fn changed_paths(
    git: &impl Fn(&[&str]) -> Result<Vec<u8>>,
    untracked: &[String],
) -> Result<Vec<String>> {
    let mut changed = paths(git(&[
        "diff",
        "--name-only",
        "--no-renames",
        "-z",
        "--cached",
    ])?);
    changed.extend(paths(git(&["diff", "--name-only", "--no-renames", "-z"])?));
    changed.extend(untracked.iter().cloned());
    Ok(changed)
}

fn paths(bytes: Vec<u8>) -> Vec<String> {
    bytes
        .split(|byte| *byte == b'\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).to_string())
        .collect()
}

fn validate_untracked(root: &str, relative: &str) -> Result<()> {
    let file = Path::new(root).join(relative);
    let metadata = std::fs::symlink_metadata(&file)
        .map_err(|error| Error::internal_io(error.to_string(), Some(file.display().to_string())))?;
    let kind = metadata.file_type();
    if kind.is_file() {
        return Ok(());
    }
    // Git lists a nested checkout as one entry instead of its files.
    let kind = if kind.is_symlink() {
        "symlink"
    } else if !kind.is_dir() {
        "special file"
    } else if file.join(".git").is_file() {
        "nested worktree"
    } else if file.join(".git").is_dir() {
        "nested repository"
    } else {
        "directory"
    };
    // Kind and path come first: status and notifications bound this message.
    Err(Error::validation_invalid_argument(
        "candidate",
        format!("untracked {kind} `{relative}` cannot be part of a candidate; untracked entries must be regular files"),
        Some(relative.to_string()),
        None,
    ))
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).to_string()
}
#[cfg(test)]
mod tests {
    use super::*;
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            ["init"].as_slice(),
            ["config", "user.email", "test@example.com"].as_slice(),
            ["config", "user.name", "Test"].as_slice(),
        ] {
            homeboy_test_support::git::GitFixture::new(dir.path())
                .execute(args)
                .status;
        }
        dir
    }
    fn commit(dir: &tempfile::TempDir, name: &str) {
        std::fs::write(dir.path().join(name), "one").unwrap();
        homeboy_test_support::git::GitFixture::new(dir.path())
            .execute(&["add", name])
            .status;
        homeboy_test_support::git::GitFixture::new(dir.path())
            .execute(&["commit", "-m", name])
            .status;
    }
    fn fingerprint(dir: &tempfile::TempDir) -> AgentTaskCandidateFingerprint {
        let AgentTaskPromotionCandidate::Git { fingerprint } =
            candidate_fingerprint(dir.path().to_str().unwrap()).unwrap()
        else {
            panic!("git candidate")
        };
        fingerprint
    }
    #[test]
    fn a_silent_git_failure_still_names_its_command_and_exit() {
        // A dirty tree makes `git diff --quiet` exit 1 without printing anything.
        let dir = repo();
        commit(&dir, "a");
        std::fs::write(dir.path().join("a"), "two").unwrap();

        let error = homeboy_core::git::run_git_bytes_with_env(
            Path::new(dir.path().to_str().unwrap()),
            &["diff", "--quiet"],
            "fingerprint candidate workspace",
            &[],
        )
        .expect_err("dirty tree makes diff --quiet fail");

        assert!(!error.message.trim().is_empty());
        assert_eq!(error.details["command"], "git diff --quiet");
        assert_eq!(error.details["exit_code"], 1);
    }

    #[test]
    fn vanished_untracked_tree_is_absent_after_staging_retry() {
        let dir = repo();
        commit(&dir, "base");
        let build = dir.path().join("target-x");
        std::fs::create_dir(&build).unwrap();
        std::fs::write(build.join("artifact"), "temporary").unwrap();
        let mut calls = 0;
        let mut tree = None;
        stage_with_stat_retry(|| {
            calls += 1;
            if calls == 1 {
                // Deterministically model deletion between Git's scan and stat.
                std::fs::remove_dir_all(&build).unwrap();
                let mut error = Error::internal_unexpected("staging stat race");
                error.details = serde_json::json!({
                    "stderr": "fatal: unable to stat 'target-x/artifact': No such file or directory"
                });
                return Err(error);
            }
            tree = Some(candidate_tree(dir.path().to_str().unwrap())?);
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 2);
        let entries = text(
            homeboy_core::git::run_git_bytes_with_env(
                Path::new(dir.path().to_str().unwrap()),
                &["ls-tree", "-r", "--name-only", tree.as_deref().unwrap()],
                "fingerprint candidate workspace",
                &[],
            )
            .unwrap(),
        );
        assert_eq!(entries.trim(), "base");
        assert_eq!(fingerprint(&dir).tree, tree.unwrap());
    }

    #[test]
    fn staging_retries_only_one_stat_failure() {
        for (message, succeeds, expected_calls) in [
            (
                "fatal: unable to stat 'vanished': No such file or directory",
                true,
                2,
            ),
            (
                "fatal: unable to stat 'vanished': No such file or directory",
                false,
                2,
            ),
            ("fatal: index.lock exists", true, 1),
        ] {
            let mut calls = 0;
            let result = stage_with_stat_retry(|| {
                calls += 1;
                if calls == 2 && succeeds {
                    return Ok(());
                }
                let mut error = Error::internal_unexpected(message);
                error.details = serde_json::json!({"stderr": message});
                Err(error)
            });
            assert_eq!(calls, expected_calls);
            assert_eq!(result.is_ok(), succeeds && expected_calls == 2);
        }
    }

    #[test]
    fn non_git_target_is_an_explicit_capability() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            candidate_fingerprint(dir.path().to_str().unwrap()).unwrap(),
            AgentTaskPromotionCandidate::NonGit {
                disposition: "not_a_git_worktree".to_string()
            }
        );
    }
    #[test]
    fn fingerprint_leaves_a_locked_real_index_untouched() {
        let dir = repo();
        commit(&dir, "base");
        std::fs::write(dir.path().join("base"), "edited").unwrap();
        let index = dir.path().join(".git/index");
        let before = std::fs::read(&index).unwrap();
        std::fs::write(dir.path().join(".git/index.lock"), "").unwrap();
        let locked = fingerprint(&dir);
        assert_eq!(before, std::fs::read(&index).unwrap());
        std::fs::remove_file(dir.path().join(".git/index.lock")).unwrap();
        assert_eq!(locked, fingerprint(&dir));
    }

    #[test]
    fn added_content_changes_tree() {
        for (name, ignored, staged) in [
            ("staged", false, true),
            ("untracked", false, false),
            ("ignored", true, true),
        ] {
            let dir = repo();
            commit(&dir, "base");
            if ignored {
                std::fs::write(dir.path().join(".git/info/exclude"), name).unwrap();
            }
            let clean = fingerprint(&dir);
            std::fs::write(dir.path().join(name), "one").unwrap();
            if staged {
                homeboy_test_support::git::run(dir.path(), &["add", "-f", name]);
            }
            let added = fingerprint(&dir);
            assert_ne!(clean.tree, added.tree, "{name}");
            std::fs::write(dir.path().join(name), "two").unwrap();
            assert_ne!(added.tree, fingerprint(&dir).tree, "{name} edited");
        }
    }

    #[cfg(unix)]
    #[test]
    fn untracked_executable_mode_changes_fingerprint() {
        use std::os::unix::fs::PermissionsExt;
        let dir = repo();
        commit(&dir, "base");
        let path = dir.path().join("script");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        let first = fingerprint(&dir);
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
        assert_ne!(first.tree, fingerprint(&dir).tree);
    }

    #[test]
    fn nested_untracked_directory_is_enumerated_to_regular_files() {
        let dir = repo();
        commit(&dir, "base");
        std::fs::create_dir_all(dir.path().join("nested/deeper")).unwrap();
        std::fs::write(dir.path().join("nested/deeper/file"), "new").unwrap();
        assert_eq!(fingerprint(&dir).changed_files, vec!["nested/deeper/file"]);
    }

    #[test]
    fn tracked_gitlink_is_rejected() {
        let dir = repo();
        commit(&dir, "base");
        let hash = homeboy_test_support::git::GitFixture::new(dir.path()).execute(&[
            "hash-object",
            "-w",
            "--stdin",
        ]);
        // `hash-object` without input deterministically creates the empty blob.
        let hash = String::from_utf8(hash.stdout).unwrap();
        homeboy_test_support::git::GitFixture::new(dir.path())
            .execute(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},module", hash.trim()),
            ])
            .status;
        assert!(candidate_fingerprint(dir.path().to_str().unwrap()).is_err());
    }

    #[test]
    fn removing_or_renaming_paths_changes_the_fingerprint() {
        for (replacement, changed_files) in [(None, vec!["old"]), (Some("new"), vec!["new", "old"])]
        {
            let dir = repo();
            commit(&dir, "old");
            let clean = fingerprint(&dir);
            let old = dir.path().join("old");
            match replacement {
                Some(name) => std::fs::rename(old, dir.path().join(name)).unwrap(),
                None => std::fs::remove_file(old).unwrap(),
            }
            let edited = fingerprint(&dir);
            assert_ne!(clean.tree, edited.tree, "{changed_files:?}");
            assert_eq!(edited.changed_files, changed_files);
        }
    }

    #[test]
    fn malformed_git_repository_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".git"), "not a gitdir").unwrap();
        assert!(candidate_fingerprint(dir.path().to_str().unwrap()).is_err());
    }
}
