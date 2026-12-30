//! The `git.push` release step: push the release branch and tags, with
//! automatic recovery from a non-fast-forward rejection when the remote branch
//! advanced after the release commit/tag were created (issue #3611).
//!
//! Split out of `executor.rs` to keep the step module focused.

use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_engine_primitives::text::short_sha;

use super::super::advanced_remote::{
    merge_into_advanced_remote, push_release_branch, rebase_onto_advanced_remote,
};
use super::super::types::ReleaseStepResult;
use super::{step_failed, step_success};
use homeboy_core::git;

pub(crate) fn run_git_push(
    component: &Component,
    component_id: &str,
    target_branch: Option<&str>,
    tag: Option<&str>,
    exact: bool,
    prepare_retry: impl FnOnce() -> Result<()>,
) -> Result<ReleaseStepResult> {
    let path = &component.local_path;
    let current_branch = git::current_branch(std::path::Path::new(path));
    let branch = target_branch.or(current_branch.as_deref()).ok_or_else(|| {
        Error::invalid_argument("branch", "Release push requires a target branch")
    })?;
    if exact {
        let release = git::get_head_commit(path)?;
        return push_exact_release(component, component_id, branch, tag, &release);
    }
    let mut output = push_release_branch(component, component_id, "HEAD", branch, tag)?;
    let mut advance = None;
    let mut retry_error = None;
    if !output.success && is_non_fast_forward_rejection(&output.stderr) {
        let retry = (|| {
            git::fetch_origin(path)?;
            let Some(remote) = git::remote_branch_commit(path, branch)? else {
                return Ok(None);
            };
            let head = git::get_head_commit(path)?;
            if !git::is_ancestor(path, &remote, &head)? {
                homeboy_core::log_status!(
                    "release",
                    "Rebasing release commit onto advanced remote {} ({})...",
                    branch,
                    short_sha(&remote)
                );
                advance = rebase_onto_advanced_remote(component, component_id, &head, &remote)?;
                if advance.is_none() {
                    return Err(Error::git_command_failed("Release rebase hit a conflict"));
                }
                prepare_retry()?;
            }
            push_release_branch(component, component_id, "HEAD", branch, tag).map(Some)
        })();
        match retry {
            Ok(Some(retry_output)) => output = retry_output,
            Ok(None) => {}
            Err(error) => retry_error = Some(error.message),
        }
    }

    let mut data = serde_json::to_value(&output)
        .map_err(|e| Error::internal_json(e.to_string(), Some("git push output".to_string())))?;
    data["target"] = serde_json::json!(format!("origin/{branch}"));
    if let Some(advance) = advance {
        data["recovered"] = serde_json::json!("advanced-remote-rebased");
        data["concurrent_advance"] = advance.to_json();
    }
    if output.success {
        Ok(step_success("git.push", "git.push", Some(data), Vec::new()))
    } else {
        Ok(step_failed(
            "git.push",
            "git.push",
            Some(data),
            Some(retry_error.unwrap_or_else(|| push_error_message(&output))),
            Vec::new(),
        ))
    }
}

/// How often an exact release re-merges when the remote keeps advancing.
const EXACT_PUSH_ATTEMPTS: usize = 5;

/// Push an exact release: the tag stays on the release commit, and the branch
/// receives that commit directly or, when the remote is ahead, through a merge.
pub(crate) fn push_exact_release(
    component: &Component,
    component_id: &str,
    branch: &str,
    tag: Option<&str>,
    release: &str,
) -> Result<ReleaseStepResult> {
    let path = &component.local_path;
    let name = tag.unwrap_or(release);
    let scope = super::super::scope::ReleaseScope::resolve(component, component_id)?;
    let parent = git::run_git_trimmed(
        std::path::Path::new(path),
        &["rev-parse", &format!("{release}^")],
    )?;
    let mut data = serde_json::json!({ "target": format!("origin/{branch}") });
    for attempt in 1..=EXACT_PUSH_ATTEMPTS {
        git::fetch_origin(path)?;
        if let Some(tag) = tag {
            if let Some(result) = check_exact_version(&scope, tag, release, &mut data)? {
                return Ok(result);
            }
        }
        let remote = git::remote_branch_commit(path, branch)?;
        if let Some(remote) = &remote {
            if !git::is_ancestor(path, &parent, remote)? {
                return Err(Error::invalid_argument(
                    "release",
                    "The exact release source is no longer on the remote branch",
                ));
            }
        }
        let source = match remote {
            Some(remote) if git::is_ancestor(path, release, &remote)? => remote,
            Some(remote) if !git::is_ancestor(path, &remote, release)? => {
                homeboy_core::log_status!(
                    "release",
                    "Merging {} into advanced remote {} ({})...",
                    name,
                    branch,
                    short_sha(&remote)
                );
                data["merged_into"] = serde_json::json!(remote);
                match merge_into_advanced_remote(
                    component,
                    component_id,
                    release,
                    &remote,
                    &format!("Merge release {name} into {branch}"),
                ) {
                    Ok(merge) => merge,
                    Err(error) => {
                        return Ok(step_failed(
                            "git.push",
                            "git.push",
                            Some(data),
                            Some(error.message),
                            Vec::new(),
                        ));
                    }
                }
            }
            _ => release.to_string(),
        };
        let output = push_release_branch(component, component_id, &source, branch, tag)?;
        if output.success {
            data["success"] = serde_json::json!(true);
            return Ok(step_success("git.push", "git.push", Some(data), Vec::new()));
        }
        if let Some(tag) = tag {
            if let Some(result) = check_exact_version(&scope, tag, release, &mut data)? {
                return Ok(result);
            }
        }
        if attempt == EXACT_PUSH_ATTEMPTS || !is_non_fast_forward_rejection(&output.stderr) {
            data["success"] = serde_json::json!(false);
            return Ok(step_failed(
                "git.push",
                "git.push",
                Some(data),
                Some(push_error_message(&output)),
                Vec::new(),
            ));
        }
    }
    unreachable!("the last attempt returns")
}

fn check_exact_version(
    scope: &super::super::scope::ReleaseScope,
    tag: &str,
    release: &str,
    data: &mut serde_json::Value,
) -> Result<Option<ReleaseStepResult>> {
    use super::super::execution_plan::{latest_remote_release_tag, release_tag_version};
    let path = &scope.git_root;
    let Some(latest) = latest_remote_release_tag(path, scope.tag_prefix())? else {
        return Ok(None);
    };
    let version = |tag| release_tag_version(tag, scope.tag_prefix());
    if version(&latest) < version(tag)
        || (latest == tag && git::remote_tag_commit(path, tag)?.as_deref() == Some(release))
    {
        return Ok(None);
    }
    data["reason"] = serde_json::json!("release-version-taken");
    Ok(Some(step_failed(
        "git.push",
        "git.push",
        Some(data.clone()),
        Some(format!(
            "Remote release {latest} has already taken or passed {tag}"
        )),
        Vec::new(),
    )))
}

/// Push exactly one annotated release tag without updating any branch ref.
/// Protected-default-branch finalization has already reached the default branch
/// through a normal PR merge, so it must not attempt a direct branch update.
pub(crate) fn run_git_tag_push(
    component: &Component,
    component_id: &str,
    tag: &str,
) -> Result<ReleaseStepResult> {
    let output = homeboy_core::git::push_at(
        Some(component_id),
        homeboy_core::git::PushOptions {
            refspec: Some(format!("refs/tags/{tag}")),
            ..Default::default()
        },
        Some(&component.local_path),
    )?;
    let data = serde_json::json!({
        "success": output.success,
        "tag": tag,
        "target": format!("origin/refs/tags/{tag}"),
    });
    if output.success {
        Ok(step_success("git.push", "git.push", Some(data), Vec::new()))
    } else {
        Ok(step_failed(
            "git.push",
            "git.push",
            Some(data),
            Some(push_error_message(&output)),
            Vec::new(),
        ))
    }
}

/// Push a prepared release branch without following tags. This is the first
/// half of protected-default-branch releases; the immutable tag is created only
/// after the PR merge has made its target reachable from the default branch.
pub(crate) fn run_git_branch_push(
    component: &Component,
    component_id: &str,
    branch: &str,
) -> Result<ReleaseStepResult> {
    let current_branch = homeboy_core::git::run_git_output(
        std::path::Path::new(&component.local_path),
        &["branch", "--show-current"],
        "read current branch",
    )?;
    if !current_branch.status.success() {
        return Ok(step_failed(
            "git.push",
            "git.push",
            Some(serde_json::json!({ "target": format!("origin/{branch}") })),
            Some(
                String::from_utf8_lossy(&current_branch.stderr)
                    .trim()
                    .to_string(),
            ),
            Vec::new(),
        ));
    }
    if String::from_utf8_lossy(&current_branch.stdout).trim() != branch {
        let switch = homeboy_core::git::run_git_output(
            std::path::Path::new(&component.local_path),
            &["switch", "-c", branch],
            "create release branch",
        )?;
        if !switch.status.success() {
            return Ok(step_failed(
                "git.push",
                "git.push",
                Some(serde_json::json!({ "target": format!("origin/{branch}") })),
                Some(String::from_utf8_lossy(&switch.stderr).trim().to_string()),
                Vec::new(),
            ));
        }
    }
    let output = homeboy_core::git::push_at(
        Some(component_id),
        homeboy_core::git::PushOptions {
            refspec: Some(format!("HEAD:refs/heads/{branch}")),
            ..Default::default()
        },
        Some(&component.local_path),
    )?;
    let data = serde_json::json!({
        "success": output.success,
        "target": format!("origin/{branch}"),
    });
    if output.success {
        Ok(step_success("git.push", "git.push", Some(data), Vec::new()))
    } else {
        Ok(step_failed(
            "git.push",
            "git.push",
            Some(data),
            Some(push_error_message(&output)),
            Vec::new(),
        ))
    }
}

/// True when git's stderr indicates a non-fast-forward / stale-remote branch
/// rejection — the signature of the advanced-remote race in issue #3611.
pub(crate) fn is_non_fast_forward_rejection(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("[rejected]")
        || lower.contains("non-fast-forward")
        || lower.contains("fetch first")
        || lower.contains("tip of your current branch is behind")
        || lower.contains("updates were rejected")
}

fn push_error_message(output: &homeboy_core::git::GitOutput) -> String {
    let stderr = output.stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    let stdout = output.stdout.trim();
    if !stdout.is_empty() {
        return stdout.to_string();
    }
    "git push failed".to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        is_non_fast_forward_rejection, run_git_branch_push, run_git_push, run_git_tag_push,
    };
    use crate::release::types::ReleaseStepStatus;
    use homeboy_core::component::Component;

    use homeboy_test_support::git::run as git;

    #[test]
    fn test_run_git_push_without_upstream() {
        let local = tempfile::tempdir().expect("local tempdir");
        let remote = tempfile::tempdir().expect("remote tempdir");
        git(remote.path(), &["init", "--bare"]);
        git(local.path(), &["init"]);
        git(local.path(), &["checkout", "-b", "main"]);
        git(local.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            local.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        git(
            local.path(),
            &[
                "remote",
                "add",
                "origin",
                remote.path().to_str().expect("remote path"),
            ],
        );
        std::fs::write(local.path().join("release.txt"), "release").expect("write fixture");
        git(local.path(), &["add", "release.txt"]);
        git(local.path(), &["commit", "-m", "release: v1.0.0"]);
        git(
            local.path(),
            &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
        );

        let upstream = homeboy_test_support::git::GitFixture::new(local.path()).execute(&[
            "rev-parse",
            "--abbrev-ref",
            "@{upstream}",
        ]);
        assert!(
            !upstream.status.success(),
            "fixture should not have upstream"
        );

        let component = Component {
            id: "fixture".to_string(),
            local_path: local.path().to_string_lossy().to_string(),
            ..Component::default()
        };

        let result = run_git_push(
            &component,
            "fixture",
            None,
            Some("v1.0.0"),
            false,
            || Ok(()),
        )
        .expect("push step should return result");

        assert_eq!(result.status, ReleaseStepStatus::Success);
        git(remote.path(), &["show-ref", "--verify", "refs/heads/main"]);
        git(remote.path(), &["show-ref", "--verify", "refs/tags/v1.0.0"]);
    }

    #[test]
    fn run_git_push_can_push_release_worktree_head_to_default_branch() {
        let local = tempfile::tempdir().expect("local tempdir");
        let remote = tempfile::tempdir().expect("remote tempdir");
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(local.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            local.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        std::fs::write(local.path().join("README.md"), "base").expect("write fixture");
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "base"]);
        git(local.path(), &["push", "origin", "main"]);

        git(local.path(), &["checkout", "-q", "-b", "release/v1.0.0"]);
        std::fs::write(local.path().join("release.txt"), "release").expect("write release");
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "release: v1.0.0"]);
        git(
            local.path(),
            &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
        );

        let component = Component {
            id: "fixture".to_string(),
            local_path: local.path().to_string_lossy().to_string(),
            ..Component::default()
        };

        let result = run_git_push(
            &component,
            "fixture",
            Some("main"),
            Some("v1.0.0"),
            false,
            || Ok(()),
        )
        .expect("push step should return result");

        assert_eq!(result.status, ReleaseStepStatus::Success);
        git(remote.path(), &["show-ref", "--verify", "refs/heads/main"]);
        git(remote.path(), &["show-ref", "--verify", "refs/tags/v1.0.0"]);
        git(local.path(), &["fetch", "origin"]);
        let remote_main_subjects = homeboy_test_support::git::GitFixture::new(local.path())
            .execute(&["log", "--format=%s", "origin/main"]);
        assert!(String::from_utf8_lossy(&remote_main_subjects.stdout).contains("release: v1.0.0"));
        assert_eq!(
            homeboy_test_support::git::GitFixture::new(local.path())
                .execute(&["branch", "--show-current"])
                .stdout,
            b"release/v1.0.0\n".to_vec()
        );
    }

    #[test]
    fn run_git_tag_push_does_not_update_the_default_branch() {
        let local = tempfile::tempdir().expect("local tempdir");
        let remote = tempfile::tempdir().expect("remote tempdir");
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(local.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            local.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        std::fs::write(local.path().join("README.md"), "base").expect("write base");
        git(local.path(), &["add", "README.md"]);
        git(local.path(), &["commit", "-m", "base"]);
        git(local.path(), &["push", "origin", "main"]);
        let remote_main = homeboy_test_support::git::GitFixture::new(remote.path())
            .execute(&["rev-parse", "HEAD"])
            .stdout;
        std::fs::write(local.path().join("release.txt"), "release").expect("write release");
        git(local.path(), &["add", "release.txt"]);
        git(local.path(), &["commit", "-m", "release: v1.0.0"]);
        git(
            local.path(),
            &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
        );

        let component = Component {
            id: "fixture".to_string(),
            local_path: local.path().to_string_lossy().to_string(),
            ..Component::default()
        };
        let result = run_git_tag_push(&component, "fixture", "v1.0.0").expect("push tag");

        assert_eq!(result.status, ReleaseStepStatus::Success);
        git(remote.path(), &["show-ref", "--verify", "refs/tags/v1.0.0"]);
        assert_eq!(
            homeboy_test_support::git::GitFixture::new(remote.path())
                .execute(&["rev-parse", "HEAD"])
                .stdout,
            remote_main,
            "tag publication must not update the protected default branch"
        );
    }

    #[test]
    fn run_git_branch_push_reuses_prepared_branch_after_pr_creation_failure_without_tagging() {
        let local = tempfile::tempdir().expect("local tempdir");
        let remote = tempfile::tempdir().expect("remote tempdir");
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(local.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            local.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        std::fs::write(local.path().join("README.md"), "base").expect("write base");
        git(local.path(), &["add", "README.md"]);
        git(local.path(), &["commit", "-m", "base"]);
        git(local.path(), &["push", "origin", "main"]);
        let remote_main = homeboy_test_support::git::GitFixture::new(remote.path())
            .execute(&["rev-parse", "HEAD"])
            .stdout;
        std::fs::write(local.path().join("release.txt"), "release").expect("write release");
        git(local.path(), &["add", "release.txt"]);
        git(local.path(), &["commit", "-m", "release: v1.0.0"]);

        let component = Component {
            id: "fixture".to_string(),
            local_path: local.path().to_string_lossy().to_string(),
            ..Component::default()
        };
        let result = run_git_branch_push(&component, "fixture", "release/v1.0.0")
            .expect("push release branch");

        assert_eq!(result.status, ReleaseStepStatus::Success);
        // A failed `gh pr create` leaves this checked-out, pushed branch intact.
        // The retry must reuse it rather than trying to create it again or tag it.
        let retry = run_git_branch_push(&component, "fixture", "release/v1.0.0")
            .expect("reuse prepared release branch");
        assert_eq!(retry.status, ReleaseStepStatus::Success);
        git(
            remote.path(),
            &["show-ref", "--verify", "refs/heads/release/v1.0.0"],
        );
        assert!(
            !homeboy_test_support::git::GitFixture::new(remote.path())
                .execute(&["show-ref", "--verify", "refs/tags/v1.0.0"])
                .status
                .success(),
            "PR preparation and its retry must not create the release tag"
        );
        assert_eq!(
            homeboy_test_support::git::GitFixture::new(remote.path())
                .execute(&["rev-parse", "HEAD"])
                .stdout,
            remote_main,
            "release preparation must not update the protected default branch"
        );
        assert_eq!(
            homeboy_test_support::git::GitFixture::new(local.path())
                .execute(&["branch", "--show-current"])
                .stdout,
            b"release/v1.0.0\n"
        );
    }

    /// A remote that rejects the branch per-ref -- branch protection requiring a
    /// pull request (issues #13529, #13677), or a rejected non-fast-forward
    /// (issue #14139) -- must not leave the release tag behind on the remote.
    /// Git updates refs independently unless the push is atomic, so without
    /// `--atomic` the tag lands on a commit that never reached the branch and
    /// every later recovery has to reason about a tag that points nowhere.
    #[test]
    fn run_git_push_leaves_no_tag_when_the_branch_ref_is_rejected() {
        let local = tempfile::tempdir().expect("local tempdir");
        let remote = tempfile::tempdir().expect("remote tempdir");
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(local.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            local.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        std::fs::write(local.path().join("README.md"), "base").expect("write fixture");
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "base"]);
        git(local.path(), &["push", "origin", "main"]);

        // Reject only branch updates, the way a protected default branch does.
        // A `pre-receive` hook would reject the whole push and prove nothing;
        // `update` runs per ref, which is the condition that strands the tag.
        let hook = remote.path().join("hooks").join("update");
        homeboy_test_support::write_executable(&hook, "#!/bin/sh\ncase \"$1\" in refs/heads/*) echo \"remote: - Changes must be made through a pull request.\" >&2; exit 1;; esac\nexit 0\n", 0o755)
        .expect("write update hook");

        std::fs::write(local.path().join("release.txt"), "release").expect("write release");
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "release: v1.0.0"]);
        git(
            local.path(),
            &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
        );

        let component = Component {
            id: "fixture".to_string(),
            local_path: local.path().to_string_lossy().to_string(),
            ..Component::default()
        };

        let result = run_git_push(
            &component,
            "fixture",
            Some("main"),
            Some("v1.0.0"),
            false,
            || Ok(()),
        )
        .expect("push step should return result");

        assert_eq!(
            result.status,
            ReleaseStepStatus::Failed,
            "a rejected branch ref must fail the push step"
        );
        let tag_on_remote = homeboy_test_support::git::GitFixture::new(remote.path()).execute(&[
            "show-ref",
            "--verify",
            "refs/tags/v1.0.0",
        ]);
        assert!(
            !tag_on_remote.status.success(),
            "the release tag must not reach the remote when the branch ref is rejected"
        );
    }

    #[test]
    fn test_is_non_fast_forward_rejection() {
        // The exact shape of git's stderr from issue #3611's failed push.
        let stderr = " ! [rejected]        HEAD -> main (fetch first)\n\
            error: failed to push some refs to 'https://github.com/owner/repo.git'\n\
            hint: Updates were rejected because the remote contains work that you do not\n\
            hint: have locally.";
        assert!(is_non_fast_forward_rejection(stderr));
        assert!(is_non_fast_forward_rejection("hint: non-fast-forward"));
        assert!(is_non_fast_forward_rejection(
            "Updates were rejected because the tip of your current branch is behind"
        ));
        // Unrelated failures must not trigger the rebase-recovery path.
        assert!(!is_non_fast_forward_rejection(
            "fatal: Authentication failed"
        ));
        assert!(!is_non_fast_forward_rejection(""));
    }

    /// Issue #3611: when the remote branch advances after the release commit and
    /// tag are created, `run_git_push` must rebase the release commit onto the
    /// advanced remote head and re-push — without force-pushing or re-tagging.
    #[test]
    fn run_git_push_recovers_when_remote_advanced() {
        let remote = tempfile::tempdir().expect("remote tempdir");
        let other = tempfile::tempdir().expect("other clone tempdir");
        let local = tempfile::tempdir().expect("local tempdir");
        git(remote.path(), &["init", "--bare", "-b", "main"]);

        let setup_identity = |dir: &std::path::Path| {
            git(dir, &["config", "user.name", "Homeboy Test"]);
            git(dir, &["config", "user.email", "homeboy@example.test"]);
            git(dir, &["config", "commit.gpgsign", "false"]);
        };

        // Seed the remote with an initial commit via the "other" clone.
        git(
            other.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        setup_identity(other.path());
        std::fs::write(other.path().join("base.txt"), "base").unwrap();
        git(other.path(), &["add", "."]);
        git(other.path(), &["commit", "-m", "base"]);
        git(other.path(), &["push", "origin", "main"]);

        // The release clone starts from that base.
        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        setup_identity(local.path());

        // The remote advances AFTER the release clone was made.
        std::fs::write(other.path().join("advance.txt"), "advance").unwrap();
        git(other.path(), &["add", "."]);
        git(other.path(), &["commit", "-m", "remote advance"]);
        git(other.path(), &["push", "origin", "main"]);

        // The release commit + tag are created locally (mirroring the release
        // pipeline state right before the racing push).
        std::fs::write(local.path().join("release.txt"), "release").unwrap();
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "release: v1.0.0"]);
        git(
            local.path(),
            &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
        );

        let component = Component {
            id: "fixture".to_string(),
            local_path: local.path().to_string_lossy().to_string(),
            ..Component::default()
        };

        let result = run_git_push(&component, "fixture", None, Some("v1.0.0"), false, || {
            git(local.path(), &["tag", "-d", "v1.0.0"]);
            git(
                local.path(),
                &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
            );
            Ok(())
        })
        .expect("push step returns a result");

        assert_eq!(
            result.status,
            ReleaseStepStatus::Success,
            "push should recover from the advanced remote: {:?}",
            result.error
        );
        assert_eq!(
            result
                .data
                .as_ref()
                .and_then(|d| d.get("recovered").and_then(serde_json::Value::as_str)),
            Some("advanced-remote-rebased")
        );

        // Issue #6141: the recovery must surface the newly-included commit range
        // (the commit that landed on the remote during the release window) in
        // structured output so downstream summaries can report what changed.
        let advance = result
            .data
            .as_ref()
            .and_then(|d| d.get("concurrent_advance"))
            .expect("concurrent_advance must be present after an advanced-remote recovery");
        assert_eq!(
            advance.get("count").and_then(serde_json::Value::as_u64),
            Some(1),
            "exactly one commit ('remote advance') was auto-included: {:?}",
            advance
        );
        let commits = advance
            .get("commits")
            .and_then(serde_json::Value::as_array)
            .expect("commits array");
        assert!(
            commits
                .iter()
                .any(|c| c.get("subject").and_then(serde_json::Value::as_str)
                    == Some("remote advance")),
            "newly-included range must list the 'remote advance' commit: {:?}",
            commits
        );
        assert!(
            advance
                .get("range")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|r| r.contains("..")),
            "advance must expose a base..head range: {:?}",
            advance
        );

        // The remote main contains BOTH the remote advance and exactly one
        // rebased release commit (no force-push, no duplicate).
        let log = homeboy_test_support::git::GitFixture::new(remote.path()).execute(&[
            "log",
            "--format=%s",
            "main",
        ]);
        let subjects = String::from_utf8_lossy(&log.stdout);
        assert!(
            subjects.contains("remote advance"),
            "remote main must retain the advance commit (no force-push), got: {}",
            subjects
        );
        assert_eq!(
            subjects
                .lines()
                .filter(|s| s.trim() == "release: v1.0.0")
                .count(),
            1,
            "exactly one release commit must exist on the branch, got: {}",
            subjects
        );

        // Issue #5502: the tag must follow the rebased release commit so it is
        // the pushed branch head -- not stranded on the orphaned original.
        assert_eq!(
            rev(remote.path(), "v1.0.0^{commit}"),
            rev(remote.path(), "main"),
            "remote tag v1.0.0 must point at remote main's HEAD (the release commit)"
        );
    }

    #[test]
    fn run_git_push_adds_changelog_entries_for_auto_included_commits() {
        // Issue #15448: a commit that lands on the remote during the release is
        // shipped by the rebased release commit and must appear in its section.
        let remote = tempfile::tempdir().expect("remote tempdir");
        let other = tempfile::tempdir().expect("other clone tempdir");
        let local = tempfile::tempdir().expect("local tempdir");
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        let setup_identity = |dir: &std::path::Path| {
            git(dir, &["config", "user.name", "Homeboy Test"]);
            git(dir, &["config", "user.email", "homeboy@example.test"]);
            git(dir, &["config", "commit.gpgsign", "false"]);
        };

        git(
            other.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        setup_identity(other.path());
        std::fs::write(
            other.path().join("CHANGELOG.md"),
            "# Changelog\n\n## [0.9.0] - 2026-09-01\n\n### Fixed\n\n- older fix\n",
        )
        .unwrap();
        git(other.path(), &["add", "."]);
        git(other.path(), &["commit", "-m", "chore: base"]);
        git(other.path(), &["push", "origin", "main"]);

        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        setup_identity(local.path());

        // Squash-merged PR lands while the release is being prepared.
        std::fs::write(other.path().join("branding.txt"), "ico").unwrap();
        git(other.path(), &["add", "."]);
        git(
            other.path(),
            &[
                "commit",
                "-m",
                "feat(identity): hand off ICO branding (#1959)",
            ],
        );
        std::fs::write(other.path().join("notes.md"), "docs").unwrap();
        git(other.path(), &["add", "."]);
        git(other.path(), &["commit", "-m", "docs: describe branding"]);
        git(other.path(), &["push", "origin", "main"]);

        // Release commit generated from the older prepared source.
        std::fs::write(
            local.path().join("CHANGELOG.md"),
            "# Changelog\n\n## [1.0.0] - 2026-10-02\n\n### Fixed\n\n- prepared fix\n\n## [0.9.0] - 2026-09-01\n\n### Fixed\n\n- older fix\n",
        )
        .unwrap();
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "release: v1.0.0"]);
        git(
            local.path(),
            &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
        );

        let component = Component {
            id: "fixture".to_string(),
            local_path: local.path().to_string_lossy().to_string(),
            changelog_target: Some("CHANGELOG.md".to_string()),
            ..Component::default()
        };
        let result = run_git_push(&component, "fixture", None, Some("v1.0.0"), false, || {
            git(local.path(), &["tag", "-d", "v1.0.0"]);
            git(
                local.path(),
                &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
            );
            Ok(())
        })
        .expect("push step returns a result");
        assert_eq!(
            result.status,
            ReleaseStepStatus::Success,
            "{:?}",
            result.error
        );

        let tagged = homeboy_test_support::git::GitFixture::new(remote.path())
            .execute(&["show", "v1.0.0:CHANGELOG.md"]);
        let tagged = String::from_utf8_lossy(&tagged.stdout);
        let section = &tagged[..tagged.find("## [0.9.0]").expect("older section kept")];
        assert!(section.contains("## [1.0.0] - 2026-10-02"), "{tagged}");
        assert!(section.contains("- prepared fix"), "{tagged}");
        assert!(section.contains("### Added"), "{tagged}");
        assert!(section.contains("- hand off ICO branding"), "{tagged}");
        assert!(
            !tagged.contains("describe branding"),
            "docs commits stay out: {tagged}"
        );

        // Still exactly one release commit, and the tag is on the branch head.
        let log = homeboy_test_support::git::GitFixture::new(remote.path()).execute(&[
            "log",
            "--format=%s",
            "main",
        ]);
        let subjects = String::from_utf8_lossy(&log.stdout);
        assert_eq!(
            subjects.lines().filter(|s| *s == "release: v1.0.0").count(),
            1
        );
        assert_eq!(
            rev(remote.path(), "v1.0.0^{commit}"),
            rev(remote.path(), "main")
        );
    }

    #[test]
    fn run_git_push_fails_when_recovery_repush_is_rejected_after_second_advance() {
        let remote = tempfile::tempdir().expect("remote tempdir");
        let other = tempfile::tempdir().expect("other clone tempdir");
        let local = tempfile::tempdir().expect("local tempdir");
        git(remote.path(), &["init", "--bare", "-b", "main"]);
        git(remote.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            remote.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        git(
            other.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(other.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            other.path(),
            &["config", "user.email", "homeboy@example.test"],
        );
        std::fs::write(other.path().join("base.txt"), "base").unwrap();
        git(other.path(), &["add", "."]);
        git(other.path(), &["commit", "-m", "base"]);
        git(other.path(), &["push", "origin", "main"]);
        git(
            local.path(),
            &["clone", remote.path().to_str().unwrap(), "."],
        );
        git(local.path(), &["config", "user.name", "Homeboy Test"]);
        git(
            local.path(),
            &["config", "user.email", "homeboy@example.test"],
        );

        std::fs::write(other.path().join("first.txt"), "first").unwrap();
        git(other.path(), &["add", "."]);
        git(other.path(), &["commit", "-m", "first advance"]);
        git(other.path(), &["push", "origin", "main"]);
        std::fs::write(local.path().join("release.txt"), "release").unwrap();
        git(local.path(), &["add", "."]);
        git(local.path(), &["commit", "-m", "release: v1.0.0"]);
        git(
            local.path(),
            &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
        );

        // Prepare the next remote commit, but do not publish it until replay.
        git(
            other.path(),
            &["commit", "--allow-empty", "-m", "second advance"],
        );
        let second = rev(other.path(), "HEAD");

        let component = Component {
            id: "fixture".to_string(),
            local_path: local.path().to_string_lossy().to_string(),
            ..Component::default()
        };
        let result = run_git_push(&component, "fixture", None, Some("v1.0.0"), false, || {
            git(other.path(), &["push", "origin", "main"]);
            git(local.path(), &["tag", "-d", "v1.0.0"]);
            git(
                local.path(),
                &["tag", "-a", "v1.0.0", "-m", "Release v1.0.0"],
            );
            Ok(())
        })
        .expect("push step returns a result");

        assert_eq!(result.status, ReleaseStepStatus::Failed);
        assert_eq!(
            result
                .data
                .as_ref()
                .and_then(|data| data.get("success"))
                .and_then(serde_json::Value::as_bool),
            Some(false)
        );
        assert_eq!(
            result
                .data
                .as_ref()
                .and_then(|data| data.get("recovered"))
                .and_then(serde_json::Value::as_str),
            Some("advanced-remote-rebased")
        );
        assert!(!result.error.unwrap_or_default().is_empty());
        assert_eq!(rev(remote.path(), "main"), second);
        assert!(homeboy_test_support::git::output(remote.path(), &["tag", "--list"]).is_empty());
    }

    #[test]
    fn exact_push_reconciles_only_version_edits_after_overlapping_releases() {
        use homeboy_core::component::VersionTarget;
        use homeboy_test_support::git::{commit_all, commit_file, output, repo, GitFixture};

        for (case, remote_manifest_edit, remote_lock_edit, expected) in [
            ("version only", None, None, ReleaseStepStatus::Success),
            (
                "manifest dependency edit",
                Some("[dependencies]\nexample = \"2\"\n"),
                None,
                ReleaseStepStatus::Failed,
            ),
            (
                "trailing whitespace edit",
                Some("[dependencies]\nexample = \"1\"\n\n"),
                None,
                ReleaseStepStatus::Failed,
            ),
            (
                "lock dependency edit",
                None,
                Some("2.0.0"),
                ReleaseStepStatus::Failed,
            ),
        ] {
            let local = repo();
            let local = local.path();
            let remote = tempfile::tempdir().unwrap();
            let remote = remote.path();
            git(remote, &["init", "--bare", "-b", "main"]);
            git(
                local,
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );

            let base_log = "## [0.575.17]\n\n- Base release\n";
            let dependencies = "[dependencies]\nexample = \"1\"\n";
            let manifest = |version, dependencies| {
                format!("[workspace.package]\nversion = \"{version}\"\n\n{dependencies}")
            };
            let lockfile = |version, dependency_version| {
                format!(
                    "version = 4\n\n[[package]]\nname = \"example\"\nversion = \"{dependency_version}\"\n\n\
                     [[package]]\nname = \"fixture\"\nversion = \"{version}\"\ndependencies = [\"example\", \"other\"]\n\n\
                     [[package]]\nname = \"other\"\nversion = \"0.575.18\"\n"
                )
            };
            let prepare = |version, history| {
                std::fs::write(local.join("Cargo.toml"), manifest(version, dependencies)).unwrap();
                std::fs::write(local.join("Cargo.lock"), lockfile(version, "1.0.0")).unwrap();
                std::fs::write(
                    local.join("CHANGELOG.md"),
                    format!("# Changelog\n\n## [{version}]\n\n- Release {version}\n\n{history}"),
                )
                .unwrap();
            };
            std::fs::write(local.join("Cargo.toml"), manifest("0.575.17", dependencies)).unwrap();
            std::fs::write(
                local.join("CHANGELOG.md"),
                format!("# Changelog\n\n{base_log}"),
            )
            .unwrap();
            std::fs::write(local.join("Cargo.lock"), lockfile("0.575.17", "1.0.0")).unwrap();
            commit_all(local, "release: v0.575.17");
            git(local, &["push", "origin", "main"]);

            let component = Component {
                id: "fixture".into(),
                local_path: local.to_str().unwrap().into(),
                changelog_target: Some("CHANGELOG.md".into()),
                version_targets: Some(vec![VersionTarget {
                    file: "Cargo.toml".into(),
                    pattern: Some(r#"^version = "([0-9.]+)"$"#.into()),
                    artifact_path: None,
                }]),
                ..Component::default()
            };
            let push = |tag| {
                run_git_push(&component, "fixture", Some("main"), Some(tag), true, || {
                    panic!("exact push must not rebuild the candidate")
                })
                .expect("exact push returns a step result")
            };
            let tag_release = |tag| {
                let message = format!("release: {tag}");
                commit_all(local, &message);
                git(local, &["tag", "-a", tag, "-m", &message]);
            };

            // .19 is prepared from .17, but .18 lands first. The next source
            // commit lands on .18 while .19 is still waiting to push.
            git(local, &["checkout", "-b", "late-release"]);
            prepare("0.575.19", base_log);
            tag_release("v0.575.19");
            git(local, &["checkout", "main"]);
            prepare("0.575.18", base_log);
            tag_release("v0.575.18");
            assert_eq!(push("v0.575.18").status, ReleaseStepStatus::Success);
            commit_file(local, "source.txt", "next change\n", "fix: third change");
            git(local, &["push", "origin", "main"]);

            git(local, &["checkout", "late-release"]);
            let late = push("v0.575.19");
            assert_eq!(late.status, ReleaseStepStatus::Success, "{:?}", late.error);
            if let Some(edit) = remote_manifest_edit {
                git(local, &["checkout", "--detach", "origin/main"]);
                commit_file(
                    local,
                    "Cargo.toml",
                    &manifest("0.575.19", edit),
                    "fix: remote manifest edit",
                );
                git(local, &["push", "origin", "HEAD:main"]);
            }
            if let Some(dependency_version) = remote_lock_edit {
                git(local, &["checkout", "--detach", "origin/main"]);
                commit_file(
                    local,
                    "Cargo.lock",
                    &lockfile("0.575.19", dependency_version),
                    "fix: remote lock edit",
                );
                git(local, &["push", "origin", "HEAD:main"]);
            }
            let remote_before = rev(remote, "main");

            git(local, &["checkout", "main"]);
            prepare(
                "0.575.20",
                &format!("## [0.575.18]\n\n- Release 0.575.18\n\n{base_log}"),
            );
            tag_release("v0.575.20");
            let candidate = rev(local, "HEAD");
            let conflicts = GitFixture::new(local).execute(&[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                &remote_before,
                &candidate,
            ]);
            assert_eq!(conflicts.status.code(), Some(1), "{case}");
            let conflicts = String::from_utf8(conflicts.stdout).unwrap();
            for path in ["Cargo.toml", "Cargo.lock", "CHANGELOG.md"] {
                assert!(
                    conflicts.lines().skip(1).any(|line| line == path),
                    "{case}: missing conflict in {path}"
                );
            }
            let result = push("v0.575.20");
            assert_eq!(result.status, expected, "{case}: {:?}", result.error);
            assert_eq!(rev(local, "HEAD"), candidate, "{case}");

            if expected == ReleaseStepStatus::Success {
                assert_eq!(rev(remote, "v0.575.20^{commit}"), candidate);
                assert_eq!(rev(remote, "main^1"), remote_before);
                assert_eq!(rev(remote, "main^2"), candidate);
                assert_eq!(
                    output(remote, &["show", "main:Cargo.toml"]),
                    manifest("0.575.20", dependencies).trim_end()
                );
                assert_eq!(
                    output(remote, &["show", "main:Cargo.lock"]),
                    lockfile("0.575.20", "1.0.0").trim_end()
                );
                let changelog = output(remote, &["show", "main:CHANGELOG.md"]);
                assert!(changelog.contains("## [0.575.20]\n\n- Release 0.575.20\n\n## [0.575.19]\n\n- Release 0.575.19"), "{changelog}");
                assert!(changelog.contains("## [0.575.18]"), "{changelog}");
            } else {
                assert_eq!(
                    result.error.as_deref(),
                    Some("Exact release conflicts with changes on the remote branch"),
                    "{case}"
                );
                assert_eq!(rev(remote, "main"), remote_before, "{case}");
                assert!(
                    !GitFixture::new(remote).succeeds(&[
                        "show-ref",
                        "--verify",
                        "refs/tags/v0.575.20"
                    ]),
                    "{case}"
                );
            }
        }
    }

    fn rev(dir: &std::path::Path, refname: &str) -> String {
        let output =
            homeboy_test_support::git::GitFixture::new(dir).execute(&["rev-parse", refname]);
        assert!(
            output.status.success(),
            "git rev-parse {} failed: {}",
            refname,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}
