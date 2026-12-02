use std::collections::BTreeSet;
use std::path::Path;

use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_core::git;

#[derive(Debug, Clone)]
pub(super) struct CheckoutRestoreEvidence {
    pub(super) original_head: String,
    pub(super) temporary_head: String,
    pub(super) final_head: Option<String>,
    pub(super) restored: bool,
    pub(super) error: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct ReleaseCheckoutGuard {
    path: String,
    original_ref: OriginalRef,
    original_head: String,
    original_untracked: BTreeSet<String>,
}

#[derive(Debug, Clone)]
enum OriginalRef {
    Branch(String),
    Detached,
}

impl ReleaseCheckoutGuard {
    pub(super) fn capture(component: &Component) -> Result<Option<Self>> {
        if !git::is_git_repo(&component.local_path) {
            return Ok(None);
        }

        let changes = git::get_uncommitted_changes(&component.local_path)?;
        if !changes.staged.is_empty() || !changes.unstaged.is_empty() {
            return Err(dirty_checkout_error(
                changes
                    .staged
                    .iter()
                    .chain(changes.unstaged.iter())
                    .cloned()
                    .collect(),
            ));
        }

        let original_ref = current_ref(&component.local_path)?;
        let original_head = git::get_head_commit(&component.local_path)?;
        let original_untracked = changes.untracked.into_iter().collect();

        Ok(Some(Self {
            path: component.local_path.clone(),
            original_ref,
            original_head,
            original_untracked,
        }))
    }

    /// The checkout this guard restores, so rollback can undo non-checkout
    /// state (a created tag) against the same repository.
    pub(super) fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn restore_after_failure(&self) -> Result<CheckoutRestoreEvidence> {
        self.restore_after_failure_with_hook(|| {})
    }

    fn restore_after_failure_with_hook(
        &self,
        after_capture: impl FnOnce(),
    ) -> Result<CheckoutRestoreEvidence> {
        let temporary_head = git::get_head_commit(&self.path)?;
        after_capture();
        let mut errors = Vec::new();
        abort_in_progress_operations(&self.path);
        record_cleanup_error(
            &mut errors,
            git::run_git(
                Path::new(&self.path),
                &["reset", "--hard"],
                "restore release checkout",
            ),
        );
        record_cleanup_error(
            &mut errors,
            remove_new_untracked(&self.path, &self.original_untracked),
        );

        let original_target = match &self.original_ref {
            OriginalRef::Branch(branch) => branch,
            OriginalRef::Detached => &self.original_head,
        };
        record_cleanup_error(
            &mut errors,
            git::run_git(
                Path::new(&self.path),
                &["checkout", "-q", original_target],
                "restore release checkout",
            ),
        );

        let before_restore = git::get_head_commit(&self.path);
        match before_restore {
            Ok(head) if head == self.original_head => {}
            Ok(head) if head == temporary_head => record_cleanup_error(
                &mut errors,
                git::run_git(Path::new(&self.path), &["reset", "--hard", &self.original_head], "restore release checkout"),
            ),
            Ok(head) => errors.push(format!(
                "checkout HEAD moved concurrently to {head}; expected release commit {temporary_head} or original HEAD {}",
                self.original_head
            )),
            Err(error) => errors.push(format!("failed to inspect HEAD before restore: {error}")),
        }

        record_cleanup_error(
            &mut errors,
            remove_new_untracked(&self.path, &self.original_untracked),
        );
        // This read is deliberately independent of the cleanup commands above.
        // Rollback evidence must describe the checkout that actually remains.
        let final_head = match git::get_head_commit(&self.path) {
            Ok(head) => Some(head),
            Err(error) => {
                errors.push(format!("failed to verify final HEAD: {error}"));
                None
            }
        };
        let restored = errors.is_empty() && final_head.as_deref() == Some(&self.original_head);
        if errors.is_empty() && !restored {
            errors.push(format!(
                "rollback verification mismatch: expected {}, observed {}",
                self.original_head,
                final_head.as_deref().unwrap_or("unavailable")
            ));
        }
        Ok(CheckoutRestoreEvidence {
            original_head: self.original_head.clone(),
            temporary_head,
            final_head,
            restored,
            error: (!errors.is_empty()).then(|| errors.join("; ")),
        })
    }
}

fn record_cleanup_error<T>(errors: &mut Vec<String>, result: Result<T>) {
    if let Err(error) = result {
        errors.push(error.to_string());
    }
}

fn current_ref(path: &str) -> Result<OriginalRef> {
    let output = git::run_git_output(
        Path::new(path),
        &["symbolic-ref", "--short", "HEAD"],
        "read checkout ref",
    )?;
    if output.status.success() {
        return Ok(OriginalRef::Branch(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        ));
    }
    Ok(OriginalRef::Detached)
}

fn abort_in_progress_operations(path: &str) {
    for args in [
        &["merge", "--abort"][..],
        &["rebase", "--abort"][..],
        &["cherry-pick", "--abort"][..],
    ] {
        let _ = git::run_git(
            Path::new(path),
            args,
            "abort in-progress checkout operation",
        );
    }
}

fn remove_new_untracked(path: &str, original_untracked: &BTreeSet<String>) -> Result<()> {
    let changes = git::get_uncommitted_changes(path)?;
    for file in changes.untracked {
        if original_untracked.contains(&file) {
            continue;
        }
        git::run_git(
            Path::new(path),
            &["clean", "-fd", "--", &file],
            "restore release checkout",
        )?;
    }
    Ok(())
}

fn dirty_checkout_error(files: Vec<String>) -> Error {
    Error::validation_invalid_argument(
        "working_tree",
        "Uncommitted tracked changes detected before release checkout guard captured state",
        None,
        Some(vec![
            "Commit, stash, or discard tracked changes before releasing".to_string(),
            format!(
                "Dirty tracked files ({}): {}{}",
                files.len(),
                files
                    .iter()
                    .take(10)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
                if files.len() > 10 { ", ..." } else { "" }
            ),
        ]),
    )
}

#[cfg(test)]
mod tests {
    use super::ReleaseCheckoutGuard;
    use homeboy_core::component::Component;

    use homeboy_test_support::git::run as run_git;

    fn component(dir: &std::path::Path) -> Component {
        Component {
            id: "fixture".to_string(),
            local_path: dir.to_string_lossy().to_string(),
            ..Default::default()
        }
    }

    fn init_repo() -> tempfile::TempDir {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        run_git(dir, &["init", "-q", "--initial-branch", "main"]);
        run_git(dir, &["config", "user.email", "homeboy@example.com"]);
        run_git(dir, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(dir.join("file.txt"), "main\n").expect("write file");
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "Initial commit"]);
        temp
    }

    #[test]
    fn package_failure_restores_release_commit_and_generated_files() {
        let temp = init_repo();
        let dir = temp.path();
        run_git(dir, &["checkout", "-q", "-b", "release-local"]);
        let original_head = homeboy_test_support::git::output(dir, &["rev-parse", "HEAD"]);
        let guard = ReleaseCheckoutGuard::capture(&component(dir))
            .expect("capture")
            .expect("git repo");

        std::fs::write(dir.join("generated.txt"), "release output\n").expect("write generated");
        std::fs::write(dir.join("file.txt"), "mutated\n").expect("mutate tracked");
        run_git(dir, &["add", "file.txt"]);
        run_git(dir, &["commit", "-q", "-m", "release: v1.0.0"]);

        let rollback = guard.restore_after_failure().expect("restore");

        assert_eq!(
            homeboy_test_support::git::output(dir, &["branch", "--show-current"]),
            "release-local"
        );
        assert_eq!(
            homeboy_test_support::git::output(dir, &["rev-parse", "HEAD"]),
            original_head
        );
        assert_eq!(rollback.original_head, original_head);
        assert_ne!(rollback.temporary_head, rollback.original_head);
        assert!(rollback.restored);
        assert_eq!(
            rollback.final_head.as_deref(),
            Some(rollback.original_head.as_str())
        );
        assert_eq!(rollback.error, None);
        assert_eq!(
            homeboy_test_support::git::output(dir, &["status", "--porcelain=v1"]),
            ""
        );
        assert!(!dir.join("generated.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("file.txt")).unwrap(),
            "main\n"
        );
    }

    #[test]
    fn restore_after_failure_aborts_merge_conflicts() {
        let temp = init_repo();
        let dir = temp.path();
        run_git(dir, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.join("file.txt"), "feature\n").expect("write feature");
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "Feature"]);
        let feature_head = homeboy_test_support::git::output(dir, &["rev-parse", "HEAD"]);
        let guard = ReleaseCheckoutGuard::capture(&component(dir))
            .expect("capture")
            .expect("git repo");

        run_git(dir, &["checkout", "-q", "main"]);
        std::fs::write(dir.join("file.txt"), "main conflict\n").expect("write main");
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "Main conflict"]);
        run_git(dir, &["checkout", "-q", "feature"]);
        let merge = homeboy_test_support::git::GitFixture::new(dir).execute(&["merge", "main"]);
        assert!(!merge.status.success(), "merge should conflict");
        assert!(
            homeboy_test_support::git::output(dir, &["status", "--porcelain=v1"])
                .contains("UU file.txt")
        );

        guard.restore_after_failure().expect("restore");

        assert_eq!(
            homeboy_test_support::git::output(dir, &["branch", "--show-current"]),
            "feature"
        );
        assert_eq!(
            homeboy_test_support::git::output(dir, &["rev-parse", "HEAD"]),
            feature_head
        );
        assert_eq!(
            homeboy_test_support::git::output(dir, &["status", "--porcelain=v1"]),
            ""
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("file.txt")).unwrap(),
            "feature\n"
        );
    }

    #[test]
    fn capture_refuses_dirty_tracked_files() {
        let temp = init_repo();
        let dir = temp.path();
        std::fs::write(dir.join("file.txt"), "dirty\n").expect("dirty tracked");

        let err = ReleaseCheckoutGuard::capture(&component(dir)).expect_err("dirty checkout fails");

        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("Uncommitted tracked changes"));
    }

    #[test]
    fn concurrent_head_movement_is_reported_without_overwriting_it() {
        let temp = init_repo();
        let dir = temp.path();
        let original_head = homeboy_test_support::git::output(dir, &["rev-parse", "HEAD"]);
        let guard = ReleaseCheckoutGuard::capture(&component(dir))
            .expect("capture")
            .expect("git repo");

        std::fs::write(dir.join("file.txt"), "release\n").expect("write release change");
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "release: v1.0.0"]);
        let release_commit = homeboy_test_support::git::output(dir, &["rev-parse", "HEAD"]);

        let rollback = guard
            .restore_after_failure_with_hook(|| {
                std::fs::write(dir.join("file.txt"), "concurrent\n")
                    .expect("write concurrent change");
                run_git(dir, &["add", "."]);
                run_git(dir, &["commit", "-q", "-m", "fix: concurrent movement"]);
            })
            .expect("rollback evidence");
        let concurrent_head = homeboy_test_support::git::output(dir, &["rev-parse", "HEAD"]);

        assert!(!rollback.restored);
        assert_eq!(rollback.original_head, original_head);
        assert_eq!(rollback.temporary_head, release_commit);
        assert_eq!(
            rollback.final_head.as_deref(),
            Some(concurrent_head.as_str())
        );
        assert!(rollback
            .error
            .as_deref()
            .unwrap()
            .contains("moved concurrently"));
        assert_ne!(concurrent_head, original_head);
        assert_ne!(concurrent_head, release_commit);
    }
}
