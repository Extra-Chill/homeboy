use std::path::{Component, Path};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::{Error, Result};

use super::{fetch_remote_tracking_refs_until, resolve_default_remote, run_git_output};

const VERBOSE_UNTRACKED_THRESHOLD: usize = 200;

const NOISY_UNTRACKED_DIRS: [&str; 8] = [
    "node_modules",
    "dist",
    "build",
    "coverage",
    ".next",
    "vendor",
    "target",
    ".cache",
];

#[derive(Debug, Clone, Serialize)]

pub struct UncommittedChanges {
    pub has_changes: bool,
    pub staged: Vec<String>,
    pub unstaged: Vec<String>,
    pub untracked: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Parse git status output into structured uncommitted changes.
///
/// Disable optional index writes: status is also used by read-only planners.
pub fn get_uncommitted_changes(path: &str) -> Result<UncommittedChanges> {
    let output = run_git_output(
        std::path::Path::new(path),
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
        ],
        "git operation",
    )?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::git_command_failed(format!(
            "git status failed: {}",
            stderr
        )));
    }

    let (staged, unstaged, untracked) = parse_porcelain(&output.stdout);
    let has_changes = !staged.is_empty() || !unstaged.is_empty() || !untracked.is_empty();
    let hint = build_untracked_hint(path, untracked.len());

    Ok(UncommittedChanges {
        has_changes,
        staged,
        unstaged,
        untracked,
        hint,
    })
}

fn parse_porcelain(output: &[u8]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();
    let mut entries = output.split(|byte| *byte == b'\0');
    while let Some(entry) = entries.next() {
        if entry.len() < 3 {
            continue;
        }
        let index_status = entry[0] as char;
        let worktree_status = entry[1] as char;
        let file_path = String::from_utf8_lossy(&entry[3..]).to_string();
        let renamed_or_copied =
            matches!(index_status, 'R' | 'C') || matches!(worktree_status, 'R' | 'C');
        let original_path = renamed_or_copied
            .then(|| entries.next())
            .flatten()
            .map(|path| String::from_utf8_lossy(path).to_string());

        match (index_status, worktree_status) {
            ('?', '?') => untracked.push(file_path),
            (idx, wt) => {
                if idx != ' ' && idx != '?' {
                    staged.push(file_path.clone());
                    if let Some(original) = original_path.as_ref() {
                        staged.push(original.clone());
                    }
                }
                if wt != ' ' && wt != '?' {
                    unstaged.push(file_path);
                    if let Some(original) = original_path {
                        unstaged.push(original);
                    }
                }
            }
        }
    }

    (staged, unstaged, untracked)
}

fn build_untracked_hint(path: &str, untracked_count: usize) -> Option<String> {
    if untracked_count < VERBOSE_UNTRACKED_THRESHOLD {
        return None;
    }

    let ignored_output = run_git_output(
        std::path::Path::new(path),
        &[
            "--no-optional-locks",
            "status",
            "--ignored",
            "--porcelain=v1",
        ],
        "git operation",
    )
    .ok()?;
    if !ignored_output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&ignored_output.stdout);
    let ignored_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("!!"))
        .collect();
    if ignored_lines.is_empty() {
        return None;
    }

    let mut noisy_ignored = Vec::new();
    for line in ignored_lines {
        let path = line[3..].trim();
        for dir in NOISY_UNTRACKED_DIRS {
            if path == dir || path.starts_with(&format!("{}/", dir)) {
                noisy_ignored.push(dir.to_string());
                break;
            }
        }
    }

    noisy_ignored.sort();
    noisy_ignored.dedup();

    if noisy_ignored.is_empty() {
        return None;
    }

    Some(format!(
        "Large untracked list detected ({}). Common noisy directories ignored by git: {}. If output feels too big, add them to .gitignore.",
        untracked_count,
        noisy_ignored.join(", ")
    ))
}

/// Get file paths changed between a ref and HEAD, including working-tree edits.
///
/// This core-owned entrypoint serializes shallow-clone deepening for linked
/// worktrees. Engine primitives retain their standalone implementation for
/// isolated callers that cannot depend on core.
pub fn get_files_changed_since(path: &str, git_ref: &str) -> Result<Vec<String>> {
    let mut files: std::collections::BTreeSet<String> =
        get_committed_files_changed_between(path, git_ref, "HEAD")?
            .into_iter()
            .collect();
    files.extend(get_working_tree_files_for_changed_since(path)?);
    // A file the branch added but the working tree deleted is no longer part
    // of the change set: scoping a gate to it selects a path that cannot run
    // (#16242). Symlinks count by their own entry, not their target.
    // Git reports paths from the repository root, which a nested component
    // path is not.
    let root = super::get_git_root(path)?;
    let root = Path::new(&root);
    files.retain(|file| root.join(file).symlink_metadata().is_ok());
    Ok(files.into_iter().collect())
}

/// Get the committed, lintable paths in `base...head`, without consulting the worktree.
pub fn get_committed_files_changed_between(
    path: &str,
    base: &str,
    head: &str,
) -> Result<Vec<String>> {
    ensure_ancestry_for_ref(path, base, head)?;
    let range = format!("{base}...{head}");
    let output = run_git_output(
        std::path::Path::new(path),
        &[
            "diff",
            "--name-status",
            "-z",
            "-M",
            "--diff-filter=ACMR",
            "--end-of-options",
            &range,
            "--",
        ],
        "git operation",
    )?;
    if !output.status.success() {
        return Err(Error::git_command_failed(format!(
            "git diff {range} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    Ok(parse_changed_name_status(&output.stdout))
}

/// Parse `git diff --name-status -z` output into the changed paths in scope.
///
/// A pure rename (`R100`) moves a file without touching its content, so it
/// is not a change to that file and stays out of scope. Renames with edits,
/// copies, additions, and modifications report their destination path.
fn parse_changed_name_status(stdout: &[u8]) -> Vec<String> {
    let output = String::from_utf8_lossy(stdout);
    let mut fields = output.split_terminator('\0');
    let mut files = Vec::new();
    while let Some(status) = fields.next() {
        let path = if status.starts_with('R') || status.starts_with('C') {
            fields.next();
            fields.next()
        } else {
            fields.next()
        };
        let Some(path) = path else { break };
        if status != "R100" {
            files.push(path.to_owned());
        }
    }
    files
}

/// Ensure a ref's merge base with HEAD is reachable, then return it.
///
/// Handles shallow CI clones by progressively deepening the repository
/// (the same strategy as [`get_files_changed_since`]). Returns the resolved
/// merge-base SHA on success, or an error if the ancestry cannot be made
/// reachable. Callers that want a deterministic "fall back to full scope"
/// behavior should treat the error as a signal to skip changed-since scoping
/// rather than aborting.
pub fn resolve_merge_base(path: &str, git_ref: &str) -> Result<String> {
    ensure_ancestry_for_ref(path, git_ref, "HEAD")?;

    let output = run_git_output(
        std::path::Path::new(path),
        &["merge-base", git_ref, "HEAD"],
        "git operation",
    )?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::git_command_failed(format!(
            "git merge-base {git_ref} HEAD failed: {}",
            stderr.trim()
        )));
    }

    let merge_base = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if merge_base.is_empty() {
        return Err(Error::git_command_failed(format!(
            "git merge-base {git_ref} HEAD returned no commit"
        )));
    }

    Ok(merge_base)
}

/// Error detail key naming a comparison ref (`--changed-since`, a lint base)
/// that this checkout could not resolve against HEAD. The failure describes
/// the checkout's refs and remote, not the code under review, so gate
/// classification reads it as an environment failure (#19797).
pub const CHANGED_SINCE_REF_UNRESOLVED: &str = "changed_since_ref_unresolved";

fn ensure_ancestry_for_ref(path: &str, git_ref: &str, head: &str) -> Result<()> {
    fetch_ancestry_for_ref(path, git_ref, head).map_err(|mut error| {
        if !error.details.is_object() {
            error.details = serde_json::Value::Object(serde_json::Map::new());
        }
        error.details[CHANGED_SINCE_REF_UNRESOLVED] = serde_json::json!({ "ref": git_ref });
        error
    })
}

fn fetch_ancestry_for_ref(path: &str, git_ref: &str, head: &str) -> Result<()> {
    if has_merge_base(path, git_ref, head) {
        return Ok(());
    }

    let repository = Path::new(path);
    let (remote, reference) = remote_and_ref(path, git_ref);
    let tracking_ref = reference.strip_prefix("refs/heads/").unwrap_or(&reference);
    let refspec = format!("{reference}:refs/remotes/{remote}/{tracking_ref}");
    let deadline = Instant::now() + Duration::from_secs(30);

    if !is_shallow_repo(path) {
        // A full checkout can simply be missing the remote-tracking ref (for
        // example a gate candidate checkout materialized without
        // `refs/remotes/origin/<base>`). Fetch the ref from its configured
        // remote and re-check before failing.
        if remote_exists(path, &remote) {
            eprintln!("Ref {git_ref} is not reachable locally — fetching it from {remote}");
            let fetched = fetch_remote_tracking_refs_until(
                repository,
                &["fetch", &remote, &refspec],
                "git fetch changed-since ref",
                &[],
                deadline,
            );
            if fetched.is_ok() && has_merge_base(path, git_ref, head) {
                return Ok(());
            }
        }
        return Err(Error::git_command_failed(format!(
            "Cannot resolve merge base for {git_ref}: ref is not reachable and repository is not shallow (is the ref valid?)"
        )));
    }

    eprintln!("Shallow clone detected — deepening to resolve merge base for {git_ref}");
    fetch_remote_tracking_refs_until(
        repository,
        &["fetch", &remote, &refspec, "--depth=50"],
        "git fetch changed-since ref",
        &[],
        deadline,
    )?;
    for depth in ["50", "200"] {
        fetch_remote_tracking_refs_until(
            repository,
            &["fetch", &remote, "--deepen", depth],
            "git deepen changed-since history",
            &[],
            deadline,
        )?;
        if has_merge_base(path, git_ref, head) {
            eprintln!("Merge base found after deepening by {depth} commits");
            return Ok(());
        }
    }
    eprintln!("Merge base not found with depth 200, unshallowing repository");
    fetch_remote_tracking_refs_until(
        repository,
        &["fetch", &remote, "--unshallow"],
        "git unshallow changed-since history",
        &[],
        deadline,
    )?;
    if has_merge_base(path, git_ref, head) {
        eprintln!("Merge base found after full unshallow");
        Ok(())
    } else {
        Err(Error::git_command_failed(format!(
            "Cannot resolve merge base for {git_ref} even after full unshallow — the ref may not exist in the remote"
        )))
    }
}

fn remote_and_ref(path: &str, git_ref: &str) -> (String, String) {
    let remote_ref = git_ref.strip_prefix("refs/remotes/").unwrap_or(git_ref);
    if let Some((remote, reference)) = remote_ref.split_once('/') {
        let remotes = run_git_output(std::path::Path::new(path), &["remote"], "git operation")
            .ok()
            .filter(|output| output.status.success())
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .map(str::trim)
                    .any(|name| name == remote)
            })
            .unwrap_or(false);
        if !reference.is_empty() && remotes {
            return (remote.to_string(), reference.to_string());
        }
    }

    (resolve_default_remote(Path::new(path)), git_ref.to_string())
}

fn remote_exists(path: &str, remote: &str) -> bool {
    super::output_optional(std::path::Path::new(path), &["remote"])
        .is_some_and(|names| names.lines().any(|name| name.trim() == remote))
}

fn is_shallow_repo(path: &str) -> bool {
    super::is_shallow_repository(std::path::Path::new(path)).unwrap_or(false)
}

fn has_merge_base(path: &str, git_ref: &str, head: &str) -> bool {
    run_git_output(
        std::path::Path::new(path),
        &["merge-base", "--end-of-options", git_ref, head],
        "git operation",
    )
    .ok()
    .is_some_and(|output| output.status.success())
}

fn get_working_tree_files_for_changed_since(path: &str) -> Result<Vec<String>> {
    let _ = run_git_output(
        std::path::Path::new(path),
        &["update-index", "--refresh"],
        "git operation",
    );
    let mut files = std::collections::BTreeSet::new();
    for args in [
        vec!["diff", "--name-status", "-z", "-M", "--diff-filter=ACMR"],
        vec![
            "diff",
            "--cached",
            "--name-status",
            "-z",
            "-M",
            "--diff-filter=ACMR",
        ],
        // Match the repository-relative paths emitted by git diff.
        vec!["ls-files", "--others", "--exclude-standard", "--full-name"],
    ] {
        let output = run_git_output(std::path::Path::new(path), &args, "git operation")?;
        if !output.status.success() {
            return Err(Error::git_command_failed(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        if args[0] == "diff" {
            files.extend(parse_changed_name_status(&output.stdout));
        } else {
            files.extend(parse_changed_since_output(&output.stdout));
        }
    }
    Ok(files.into_iter().collect())
}

fn parse_changed_since_output(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Get all dirty files in the working tree (modified, new, deleted).
/// Returns repo-relative paths. Useful for detecting what changed between
/// operations on the working tree.
pub fn get_dirty_files(path: &str) -> Result<Vec<String>> {
    let changes = get_uncommitted_changes(path)?;
    let mut files: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    files.extend(changes.staged);
    files.extend(changes.unstaged);
    files.extend(changes.untracked);
    Ok(files.into_iter().collect())
}

/// Discard worktree changes for repo-relative files.
///
/// Tracked files are restored from `HEAD`; untracked files created by the
/// operation are removed. Callers should only pass files they just dirtied.
pub fn discard_worktree_changes(path: &str, files: &[String]) -> Result<()> {
    for file in files {
        validate_repo_relative_path(file)?;

        if is_tracked_file(path, file)? {
            let output = run_git_output(
                std::path::Path::new(path),
                &["checkout", "--", file],
                "git operation",
            )?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(Error::git_command_failed(format!(
                    "git checkout -- {} failed: {}",
                    file,
                    stderr.trim()
                )));
            }
        } else {
            let target = Path::new(path).join(file);
            if target.is_dir() {
                std::fs::remove_dir_all(&target).map_err(|error| {
                    Error::internal_io(
                        error.to_string(),
                        Some(format!(
                            "Failed to remove untracked directory {}",
                            target.display()
                        )),
                    )
                })?;
            } else if target.exists() {
                std::fs::remove_file(&target).map_err(|error| {
                    Error::internal_io(
                        error.to_string(),
                        Some(format!(
                            "Failed to remove untracked file {}",
                            target.display()
                        )),
                    )
                })?;
            }
        }
    }

    Ok(())
}

fn is_tracked_file(path: &str, file: &str) -> Result<bool> {
    let output = run_git_output(
        std::path::Path::new(path),
        &["ls-files", "--error-unmatch", "--", file],
        "git operation",
    )?;
    Ok(output.status.success())
}

fn validate_repo_relative_path(file: &str) -> Result<()> {
    let path = Path::new(file);
    let safe = !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));

    if safe {
        Ok(())
    } else {
        Err(Error::validation_invalid_argument(
            "file",
            format!("Expected repo-relative path, got {}", file),
            None,
            None,
        ))
    }
}

/// Parse `git diff --name-only` output into a list of file paths.
/// Get diff of uncommitted changes.
pub fn get_diff(path: &str) -> Result<String> {
    // Get both staged and unstaged diff
    let staged = run_git_output(
        std::path::Path::new(path),
        &["diff", "--cached"],
        "git operation",
    )?;
    let unstaged = run_git_output(std::path::Path::new(path), &["diff"], "git operation")?;

    let staged_diff = String::from_utf8_lossy(&staged.stdout);
    let unstaged_diff = String::from_utf8_lossy(&unstaged.stdout);

    let mut result = String::new();
    if !staged_diff.is_empty() {
        result.push_str("=== Staged Changes ===\n");
        result.push_str(&staged_diff);
    }
    if !unstaged_diff.is_empty() {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str("=== Unstaged Changes ===\n");
        result.push_str(&unstaged_diff);
    }

    Ok(result)
}

/// Get diff between baseline ref and HEAD (commit range diff).
///
/// Diffs against the merge-base of `baseline_ref` and `HEAD`, not the
/// literal tip of `baseline_ref`. `baseline_ref` is frequently a branch
/// (e.g. `origin/main`) rather than an immutable tag, and long-running
/// work can easily outlive it: if the branch has advanced since the
/// current work diverged, a literal `baseline_ref..HEAD` diff would
/// include every commit that landed on `baseline_ref` afterward,
/// misrepresenting unrelated upstream changes as part of this diff. See
/// [`base_advance_warning`] for surfacing how far the base has moved.
pub fn get_range_diff(path: &str, baseline_ref: &str) -> Result<String> {
    let merge_base = resolve_merge_base(path, baseline_ref)?;
    let output = run_git_output(
        std::path::Path::new(path),
        &["diff", &format!("{}..HEAD", merge_base), "--", "."],
        "git operation",
    )?;

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Report how far `baseline_ref` has advanced beyond its merge-base with
/// `HEAD`, i.e. how many commits landed on the base branch after the
/// current work diverged from it.
///
/// Returns `None` when the ref can't be resolved, a merge-base can't be
/// found, or the ref hasn't moved past the merge-base (it's still an
/// ancestor of `HEAD`, e.g. an immutable release tag). Returns `Some`
/// with an operator-facing message when it has, so a reviewer knows a
/// rebase may be needed before merging — diffs and commit lists computed
/// against the merge-base reflect only the state at divergence, not
/// whatever landed on the base branch since.
pub fn base_advance_warning(path: &str, baseline_ref: &str) -> Option<String> {
    let merge_base = resolve_merge_base(path, baseline_ref).ok()?;
    let tip_output = run_git_output(
        std::path::Path::new(path),
        &[
            "rev-parse",
            "--verify",
            &format!("{baseline_ref}^{{commit}}"),
        ],
        "git operation",
    )
    .ok()?;
    if !tip_output.status.success() {
        return None;
    }
    let tip = String::from_utf8_lossy(&tip_output.stdout)
        .trim()
        .to_string();
    if tip == merge_base {
        return None;
    }

    let count_output = run_git_output(
        std::path::Path::new(path),
        &["rev-list", "--count", &format!("{merge_base}..{tip}")],
        "git operation",
    )
    .ok()?;
    if !count_output.status.success() {
        return None;
    }
    let count: u64 = String::from_utf8_lossy(&count_output.stdout)
        .trim()
        .parse()
        .ok()?;
    if count == 0 {
        return None;
    }

    Some(format!(
        "'{baseline_ref}' has advanced {count} commit{} beyond the merge-base with HEAD; the commits and diff above reflect only the merge-base, not the moving tip. A rebase may be needed before merging.",
        if count == 1 { "" } else { "s" }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Regression: get_uncommitted_changes runs `git update-index --refresh`
    /// before reading status so stale stat info from upstream tooling
    /// (build steps, git pull, extension setup) doesn't surface as
    /// false-positive "modified" entries. After a touch that doesn't
    /// change content, status must report a clean tree.
    #[test]
    fn get_uncommitted_changes_treats_stat_only_touches_as_clean() {
        use std::fs;

        use tempfile::TempDir;

        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().to_str().unwrap();

        // Init repo, commit a file, then touch it without changing content.
        let init =
            homeboy_test_support::git::GitFixture::new(path.as_ref()).try_execute(&["init", "-q"]);
        if init.is_err() || !init.unwrap().status.success() {
            // Test environment lacks git — skip rather than fail.
            return;
        }
        let _ = homeboy_test_support::git::GitFixture::new(path.as_ref()).try_execute(&[
            "config",
            "user.email",
            "test@example.com",
        ]);
        let _ = homeboy_test_support::git::GitFixture::new(path.as_ref()).try_execute(&[
            "config",
            "user.name",
            "test",
        ]);

        let file = dir.path().join("hello.txt");
        fs::write(&file, "content\n").expect("write");
        let _ = homeboy_test_support::git::GitFixture::new(path.as_ref())
            .try_execute(&["add", "hello.txt"]);
        let _ = homeboy_test_support::git::GitFixture::new(path.as_ref())
            .try_execute(&["commit", "-q", "-m", "init"]);

        // Rewrite the file with identical content via `touch`-then-rewrite
        // to bump mtime/size cache state without changing the bytes. On
        // platforms with `touch`, this is the simplest way to simulate the
        // stale-index condition that `git pull` + prior tooling can leave
        // behind in CI. Without the index refresh, `git status --porcelain`
        // would report it as modified.
        let touch = std::process::Command::new("touch")
            .args(["-c", "-m", "-t", "203012010101"])
            .arg(&file)
            .output();
        if touch.is_err() || !touch.unwrap().status.success() {
            // No `touch` available — skip rather than fail. The Linux/macOS
            // CI runners we care about all have it.
            return;
        }

        let result = get_uncommitted_changes(path).expect("status read");
        assert!(
            !result.has_changes,
            "stat-only touch must not surface as a real change after index refresh, got: {:?}",
            result
        );
    }

    #[test]
    fn get_uncommitted_changes_reports_both_rename_paths_without_porcelain_quoting() {
        use std::fs;

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().to_str().unwrap();
        for args in [
            ["init", "-q"].as_slice(),
            ["config", "user.email", "test@example.com"].as_slice(),
            ["config", "user.name", "test"].as_slice(),
        ] {
            assert!(homeboy_test_support::git::GitFixture::new(path.as_ref())
                .try_execute(args)
                .map(|output| output.status)
                .unwrap()
                .success());
        }
        fs::write(dir.path().join("old name.txt"), "one\n").unwrap();
        fs::write(dir.path().join("delete.txt"), "delete\n").unwrap();
        homeboy_test_support::git::GitFixture::new(path.as_ref())
            .try_execute(&["add", "."])
            .map(|output| output.status)
            .unwrap();
        homeboy_test_support::git::GitFixture::new(path.as_ref())
            .try_execute(&["commit", "-qm", "base"])
            .map(|output| output.status)
            .unwrap();

        homeboy_test_support::git::GitFixture::new(path.as_ref())
            .try_execute(&["mv", "old name.txt", "new name.txt"])
            .map(|output| output.status)
            .unwrap();
        homeboy_test_support::git::GitFixture::new(path.as_ref())
            .try_execute(&["add", "-A"])
            .map(|output| output.status)
            .unwrap();
        let staged = get_uncommitted_changes(path).unwrap();
        assert!(staged.staged.contains(&"old name.txt".to_string()));
        assert!(staged.staged.contains(&"new name.txt".to_string()));
        fs::rename(
            dir.path().join("new name.txt"),
            dir.path().join("worktree name.txt"),
        )
        .unwrap();
        fs::remove_file(dir.path().join("delete.txt")).unwrap();
        fs::write(dir.path().join("untracked name.txt"), "new\n").unwrap();

        let changes = get_uncommitted_changes(path).unwrap();
        assert!(changes.staged.contains(&"old name.txt".to_string()));
        assert!(changes.staged.contains(&"new name.txt".to_string()));
        assert!(changes.unstaged.contains(&"delete.txt".to_string()));
        assert!(changes
            .untracked
            .contains(&"untracked name.txt".to_string()));
        assert!(changes.untracked.contains(&"worktree name.txt".to_string()));
        assert!(changes.staged.iter().all(|path| !path.contains(" -> ")));
    }

    #[test]
    fn get_files_changed_since_excludes_files_deleted_in_the_working_tree() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().to_str().unwrap();
        init_repo_with_initial_commit(path);
        git(path, &["checkout", "-qb", "candidate"]);
        fs::create_dir(dir.path().join("tests")).unwrap();
        fs::write(dir.path().join("tests/smoke.php"), "<?php\n").unwrap();
        fs::write(dir.path().join("tests/kept.php"), "<?php\n").unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "branch tests"]);
        fs::remove_file(dir.path().join("tests/smoke.php")).unwrap();
        fs::write(dir.path().join("tests/NewTest.php"), "<?php\n").unwrap();

        let files = get_files_changed_since(path, "main").expect("changed files");

        assert_eq!(files, vec!["tests/NewTest.php", "tests/kept.php"]);
    }

    #[test]
    fn get_files_changed_since_excludes_pure_renames() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().to_str().unwrap();
        init_repo_with_initial_commit(path);
        let body: String = (0..40).map(|line| format!("line {line}\n")).collect();
        for name in ["moved.php", "edited.php", "staged.php"] {
            fs::write(dir.path().join(name), &body).unwrap();
        }
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "base files"]);
        git(path, &["checkout", "-qb", "candidate"]);
        fs::create_dir(dir.path().join("lib")).unwrap();

        git(path, &["mv", "moved.php", "lib/moved.php"]);
        git(path, &["mv", "edited.php", "lib/edited.php"]);
        fs::write(
            dir.path().join("lib/edited.php"),
            format!("{body}line edited\n"),
        )
        .unwrap();
        fs::write(dir.path().join("lib/new.php"), "<?php\n").unwrap();
        git(path, &["add", "-A"]);
        git(path, &["commit", "-qm", "move files"]);
        // A pure rename that is only staged is out of scope too.
        git(path, &["mv", "staged.php", "lib/staged.php"]);

        let files = get_files_changed_since(path, "main").expect("changed files");

        assert_eq!(files, vec!["lib/edited.php", "lib/new.php"]);
    }

    #[test]
    fn get_files_changed_since_includes_nested_untracked_and_modified_files() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().to_str().unwrap();
        init_repo_with_initial_commit(path);
        let component = dir.path().join("sub");
        fs::create_dir(&component).unwrap();
        fs::write(component.join("tracked.php"), "<?php\n").unwrap();
        git(path, &["add", "sub/tracked.php"]);
        git(path, &["commit", "-qm", "base component"]);

        fs::write(component.join("tracked.php"), "<?php\n// modified\n").unwrap();
        fs::write(component.join("new.php"), "<?php\n").unwrap();

        let files =
            get_files_changed_since(component.to_str().unwrap(), "HEAD").expect("changed files");

        assert_eq!(files, vec!["sub/new.php", "sub/tracked.php"]);
    }

    #[test]
    fn resolve_merge_base_deepens_remote_qualified_ref_through_named_remote() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let source = dir.path().join("source");
        let remote = dir.path().join("remote.git");
        let checkout = dir.path().join("checkout");
        fs::create_dir(&source).expect("create source");
        let source_path = source.to_str().expect("utf-8 source path");
        init_repo_with_initial_commit(source_path);
        git(source_path, &["checkout", "-qb", "feature"]);
        fs::write(source.join("feature.txt"), "feature\n").expect("write feature commit");
        git(source_path, &["add", "."]);
        git(source_path, &["commit", "-qm", "feature"]);
        git(
            source_path,
            &[
                "init",
                "--bare",
                "-q",
                remote.to_str().expect("utf-8 remote path"),
            ],
        );
        git(
            source_path,
            &[
                "remote",
                "add",
                "upstream",
                remote.to_str().expect("utf-8 remote path"),
            ],
        );
        git(source_path, &["push", "-q", "upstream", "main", "feature"]);

        let clone = homeboy_test_support::git::GitFixture::new(std::path::Path::new("."))
            .try_execute(&[
                "clone",
                "--depth=1",
                "--branch",
                "feature",
                &format!("file://{}", remote.display()),
                checkout.to_str().expect("utf-8 checkout path"),
            ])
            .expect("clone shallow checkout");
        assert!(clone.status.success(), "shallow clone must succeed");
        let checkout_path = checkout.to_str().expect("utf-8 checkout path");
        git(checkout_path, &["remote", "rename", "origin", "upstream"]);
        git(
            checkout_path,
            &["remote", "add", "origin", "file:///missing/origin.git"],
        );
        git(
            checkout_path,
            &["config", "branch.feature.remote", "origin"],
        );
        git(
            checkout_path,
            &["config", "branch.feature.merge", "refs/heads/feature"],
        );

        let merge_base = resolve_merge_base(checkout_path, "upstream/main")
            .expect("resolve through upstream rather than branch origin");
        assert!(!merge_base.is_empty());
    }

    /// Regression: a full (non-shallow) clone that is merely missing its
    /// `refs/remotes/origin/main` tracking ref — the Lab gate candidate
    /// checkout shape — must fetch the ref from its configured remote and
    /// resolve the merge base instead of failing immediately.
    #[test]
    fn resolve_merge_base_fetches_missing_remote_tracking_ref_in_full_clone() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let source = dir.path().join("source");
        let remote = dir.path().join("remote.git");
        let checkout = dir.path().join("checkout");
        fs::create_dir(&source).expect("create source");
        let source_path = source.to_str().expect("utf-8 source path");
        init_repo_with_initial_commit(source_path);
        git(source_path, &["checkout", "-qb", "feature"]);
        fs::write(source.join("feature.txt"), "feature\n").expect("write feature commit");
        git(source_path, &["add", "."]);
        git(source_path, &["commit", "-qm", "feature"]);
        git(
            source_path,
            &[
                "init",
                "--bare",
                "-q",
                remote.to_str().expect("utf-8 remote path"),
            ],
        );
        git(
            source_path,
            &[
                "remote",
                "add",
                "origin",
                remote.to_str().expect("utf-8 remote path"),
            ],
        );
        git(source_path, &["push", "-q", "origin", "main", "feature"]);

        let clone = homeboy_test_support::git::GitFixture::new(std::path::Path::new("."))
            .try_execute(&[
                "clone",
                "-q",
                "--branch",
                "feature",
                &format!("file://{}", remote.display()),
                checkout.to_str().expect("utf-8 checkout path"),
            ])
            .expect("clone full checkout");
        assert!(clone.status.success(), "full clone must succeed");
        let checkout_path = checkout.to_str().expect("utf-8 checkout path");
        // Simulate a checkout materialized without the base tracking ref.
        git(
            checkout_path,
            &["update-ref", "-d", "refs/remotes/origin/main"],
        );

        let merge_base = resolve_merge_base(checkout_path, "origin/main")
            .expect("fetch origin/main into the full clone and resolve the merge base");
        assert!(!merge_base.is_empty());
    }

    /// A non-shallow repository with no configured remote has nowhere to
    /// fetch the missing ref from and must keep the existing error.
    #[test]
    fn resolve_merge_base_errors_without_configured_remote_for_unreachable_ref() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().to_str().unwrap();
        init_repo_with_initial_commit(path);

        let error = resolve_merge_base(path, "origin/main")
            .expect_err("no remote means the missing ref cannot be fetched");
        assert!(
            error
                .to_string()
                .contains("ref is not reachable and repository is not shallow"),
            "unexpected error: {error}"
        );
        assert_eq!(
            error.details[CHANGED_SINCE_REF_UNRESOLVED]["ref"], "origin/main",
            "an unresolvable comparison ref is typed for gate classification"
        );
    }

    fn init_repo_with_initial_commit(path: &str) {
        for args in [
            ["init", "-q", "-b", "main"].as_slice(),
            ["config", "user.email", "test@example.com"].as_slice(),
            ["config", "user.name", "Test"].as_slice(),
        ] {
            assert!(homeboy_test_support::git::GitFixture::new(path.as_ref())
                .try_execute(args)
                .map(|output| output.status)
                .unwrap()
                .success());
        }
        fs::write(Path::new(path).join("shared.txt"), "shared\n").unwrap();
        for args in [
            ["add", "."].as_slice(),
            ["commit", "-q", "-m", "initial"].as_slice(),
        ] {
            assert!(homeboy_test_support::git::GitFixture::new(path.as_ref())
                .try_execute(args)
                .map(|output| output.status)
                .unwrap()
                .success());
        }
    }

    use homeboy_test_support::git::run as git;

    /// Regression for the "moving base branch" bug: a long-running worktree
    /// diverges from `main`, then `main` advances with unrelated commits
    /// while the candidate branch keeps working. Diffing the candidate
    /// against `main`'s literal tip would (incorrectly) include those
    /// unrelated upstream commits, making the candidate look like it
    /// deleted/changed things it never touched. Diffing against the
    /// merge-base must show only the candidate's own change.
    #[test]
    fn get_range_diff_ignores_commits_added_to_base_after_divergence() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().to_str().unwrap().to_string();
        init_repo_with_initial_commit(&path);

        // Branch the candidate off main before main advances.
        git(&path, &["checkout", "-q", "-b", "candidate"]);

        // main advances with unrelated commits after the candidate diverged
        // (simulating other work landing on origin/main during a long cook).
        git(&path, &["checkout", "-q", "main"]);
        fs::write(dir.path().join("unrelated.txt"), "unrelated\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "unrelated upstream change"]);
        fs::remove_file(dir.path().join("shared.txt")).unwrap();
        git(&path, &["add", "."]);
        git(
            &path,
            &["commit", "-q", "-m", "unrelated upstream deletion"],
        );

        // The candidate makes its own, unrelated, intended change.
        git(&path, &["checkout", "-q", "candidate"]);
        fs::write(dir.path().join("feature.txt"), "feature\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "candidate feature"]);

        let diff = get_range_diff(&path, "main").expect("range diff");

        assert!(
            diff.contains("feature.txt"),
            "diff must include the candidate's own change: {diff}"
        );
        assert!(
            !diff.contains("unrelated.txt"),
            "diff must not include files only added to the moving base after divergence: {diff}"
        );
        assert!(
            !diff.contains("shared.txt"),
            "diff must not include files only deleted on the moving base after divergence: {diff}"
        );
    }

    #[test]
    fn base_advance_warning_reports_only_a_moved_base() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().to_str().unwrap().to_string();
        init_repo_with_initial_commit(&path);

        git(&path, &["checkout", "-q", "-b", "candidate"]);
        fs::write(dir.path().join("feature.txt"), "feature\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "candidate feature"]);
        assert_eq!(base_advance_warning(&path, "main"), None);

        git(&path, &["checkout", "-q", "main"]);
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "advance 1"]);
        fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", "advance 2"]);
        git(&path, &["checkout", "-q", "candidate"]);

        let warning = base_advance_warning(&path, "main").expect("warning when base has advanced");
        assert!(
            warning.contains("2 commits"),
            "expected the warning to report the exact advance count: {warning}"
        );
        assert!(
            warning.contains("rebase"),
            "expected the warning to hint that a rebase may be needed: {warning}"
        );
    }

    #[test]
    fn porcelain_rename_and_copy_entries_preserve_old_and_new_paths() {
        for status in [b"R ".as_slice(), b" C".as_slice()] {
            let mut entry = status.to_vec();
            entry.extend_from_slice(b" new name.txt\0old name.txt\0");
            let (staged, unstaged, untracked) = parse_porcelain(&entry);
            let changed = if status[0] == b'R' { staged } else { unstaged };
            assert_eq!(changed, vec!["new name.txt", "old name.txt"]);
            assert!(untracked.is_empty());
        }
    }
}
