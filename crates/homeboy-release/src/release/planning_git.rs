use homeboy_core::component::Component;
use homeboy_core::engine::command;
use homeboy_core::error::{Error, Result};
use homeboy_core::git;

/// Fetch from remote and fast-forward if behind.
///
/// Ensures the release commit is created on top of the actual remote HEAD,
/// preventing detached release tags when PRs merge during a CI quality gate.
/// Returns Err if the branch has diverged and can't be fast-forwarded.
pub(super) fn validate_remote_sync(component: &Component) -> Result<()> {
    let synced = git::fetch_and_fast_forward(&component.local_path)?;

    if let Some(n) = synced {
        homeboy_core::log_status!(
            "release",
            "Fast-forwarded {} commit(s) from remote before release",
            n
        );
    }

    Ok(())
}

/// Refresh remote refs without changing a provider-selected staging checkout.
/// The selected SHA remains the authority from provisioning through mutation.
pub(super) fn validate_remote_sync_at(component: &Component, source_sha: &str) -> Result<()> {
    git::fetch_origin(&component.local_path)?;
    let head = git::get_head_commit(&component.local_path)?;
    if head == source_sha {
        return Ok(());
    }
    Err(Error::validation_invalid_argument(
        "release.workspace",
        format!(
            "staging checkout moved from immutable source SHA {source_sha} to {head} before release mutation"
        ),
        Some(component.local_path.clone()),
        Some(vec!["Re-provision the release workspace from the verified source SHA.".to_string()]),
    ))
}

/// How strictly a release pins HEAD to the repo's default branch.
///
/// Every variant resolves the same facts once — the symbolic branch, the
/// remote, the default branch name, the `<remote>/<default>` revision, and
/// HEAD — and differs only in what it accepts. Detachment itself is never a
/// rejection reason: a detached HEAD is judged by commit identity or ancestry.
pub(super) enum DefaultBranchRequirement {
    /// HEAD is the default branch: on it by name, or HEAD == remote default tip (detached OK).
    AtTip,
    /// Remote default tip is an ancestor of HEAD (HEAD is based on default).
    BasedOnDefault,
    /// HEAD is an ancestor of the remote default tip (HEAD is published through default).
    ReachableFromDefault,
}

/// What a release that creates its own version commit requires of HEAD.
pub(super) fn release_source_requirement(
    options: &super::types::ReleaseOptions,
) -> DefaultBranchRequirement {
    if options.pipeline.exact {
        DefaultBranchRequirement::ReachableFromDefault
    } else {
        DefaultBranchRequirement::AtTip
    }
}

/// Resolve the default-branch facts once and apply `requirement`.
///
/// Returns the branch a release push should target (the repo default branch).
pub(super) fn check_default_branch(
    component: &Component,
    requirement: DefaultBranchRequirement,
) -> Result<String> {
    let default_branch = default_branch(component);

    // Single read of the symbolic branch. Detachment is only a naming detail:
    // each requirement below decides on commit identity or ancestry alone.
    let branch_name = command::run_in_optional(
        &component.local_path,
        "git",
        &["symbolic-ref", "--short", "HEAD"],
    );
    let head_label = branch_name
        .as_deref()
        .map(|branch| format!("branch '{branch}'"))
        .unwrap_or_else(|| "detached HEAD".to_string());
    let remote = source_remote(component);
    let remote_default_ref = format!("{remote}/{default_branch}");

    match requirement {
        DefaultBranchRequirement::AtTip => {
            if branch_name.as_deref() == Some(default_branch.as_str()) {
                return Ok(default_branch);
            }

            let Some(remote_default_revision) =
                remote_default_revision(component, &remote_default_ref)
            else {
                return Err(at_tip_refusal(
                    &head_label,
                    branch_name.as_deref(),
                    &default_branch,
                    None,
                ));
            };

            let head_revision = head_revision(component)?;
            if head_revision == remote_default_revision {
                homeboy_core::log_status!(
                    "release",
                    "Local {} matches the remote default branch tip; release will push HEAD to '{}'.",
                    head_label,
                    default_branch
                );
                return Ok(default_branch);
            }

            Err(at_tip_refusal(
                &head_label,
                branch_name.as_deref(),
                &default_branch,
                Some((&head_revision, &remote_default_revision)),
            ))
        }
        DefaultBranchRequirement::BasedOnDefault => {
            let remote_default_revision = remote_default_revision_or_refuse(
                component,
                &remote,
                &remote_default_ref,
                &head_label,
                &default_branch,
            )?;
            if git::is_ancestor(&component.local_path, &remote_default_revision, "HEAD")? {
                return Ok(default_branch);
            }
            Err(Error::validation_invalid_argument(
                "release",
                format!(
                    "Refusing to release from {head_label} because it is not safely based on the repo default branch '{default_branch}'"
                ),
                None,
                Some(vec![
                    format!(
                        "Rebase or merge '{head_label}' onto '{remote_default_ref}' before running `homeboy release --apply`"
                    ),
                    format!(
                        "Release from '{default_branch}' so the tag target is reachable from the default branch"
                    ),
                ]),
            ))
        }
        DefaultBranchRequirement::ReachableFromDefault => {
            let remote_default_revision = remote_default_revision_or_refuse(
                component,
                &remote,
                &remote_default_ref,
                &head_label,
                &default_branch,
            )?;
            if git::is_ancestor(&component.local_path, "HEAD", &remote_default_revision)? {
                return Ok(default_branch);
            }
            Err(Error::validation_invalid_argument(
                "release",
                format!(
                    "Refusing to release from {head_label} because HEAD is not reachable from the repo default branch '{default_branch}'"
                ),
                None,
                Some(vec![
                    format!(
                        "Check out '{default_branch}' or move the release tag target onto '{remote_default_ref}' before running `homeboy release --apply`"
                    ),
                    format!(
                        "Publish the release commit through '{default_branch}' before creating a GitHub Release"
                    ),
                ]),
            ))
        }
    }
}

/// Refuse an `AtTip` release whose HEAD is not the default branch, naming the
/// head and remote default revisions when both could be resolved.
fn at_tip_refusal(
    head_label: &str,
    branch_name: Option<&str>,
    default_branch: &str,
    revisions: Option<(&str, &str)>,
) -> Error {
    let revision_note = revisions
        .map(|(head, remote_default)| {
            format!("; HEAD is at '{head}' while the remote default tip is at '{remote_default}'")
        })
        .unwrap_or_default();
    Error::validation_invalid_argument(
        "release",
        format!(
            "Refusing to release from {head_label} because the repo default branch is '{default_branch}'{revision_note}"
        ),
        None,
        Some(vec![
            match revisions {
                Some((_, remote_default)) => format!(
                    "Check out '{default_branch}' or release the default branch revision '{remote_default}'"
                ),
                None => format!(
                    "Check out '{default_branch}' before running `homeboy release --apply` for a default-branch release workflow"
                ),
            },
            format!(
                "Rebase or merge '{}' onto '{default_branch}' and release from '{default_branch}' so the tag target is published through the default branch",
                branch_name.unwrap_or("detached HEAD")
            ),
            "If you only want a preview, use --dry-run".to_string(),
        ]),
    )
}

/// Lenient `<remote>/<default>` resolution: `None` when the ref is not
/// available locally.
fn remote_default_revision(component: &Component, remote_default_ref: &str) -> Option<String> {
    git::run_git(
        std::path::Path::new(&component.local_path),
        &["rev-parse", remote_default_ref],
        "git rev-parse remote default branch",
    )
    .ok()
    .map(|value| value.trim().to_string())
    .filter(|value| !value.is_empty())
}

/// Strict `<remote>/<default>` resolution for the ancestry requirements: a
/// missing ref refuses with a fetch hint instead of silently failing ancestry.
fn remote_default_revision_or_refuse(
    component: &Component,
    remote: &str,
    remote_default_ref: &str,
    head_label: &str,
    default_branch: &str,
) -> Result<String> {
    remote_default_revision(component, remote_default_ref).ok_or_else(|| {
        Error::validation_invalid_argument(
            "release",
            format!(
                "Refusing to release from {head_label} because the repo default branch '{default_branch}' is not available as '{remote_default_ref}'"
            ),
            None,
            Some(vec![
                format!(
                    "Fetch the default branch before running `homeboy release --apply`: git fetch {remote} {default_branch}"
                ),
                format!(
                    "Release from '{default_branch}' so the tag target is published through the default branch"
                ),
            ]),
        )
    })
}

fn head_revision(component: &Component) -> Result<String> {
    git::run_git(
        std::path::Path::new(&component.local_path),
        &["rev-parse", "HEAD"],
        "git rev-parse HEAD",
    )
    .map(|value| value.trim().to_string())
    .map_err(|error| {
        Error::validation_invalid_argument(
            "release",
            format!("Refusing to release because HEAD could not be resolved: {error}"),
            None,
            Some(vec![
                "Ensure the checkout has at least one commit before releasing".to_string(),
            ]),
        )
    })
}

pub(super) fn default_branch(component: &Component) -> String {
    git::default_branch_name(std::path::Path::new(&component.local_path))
        .unwrap_or_else(|| "main".to_string())
}

/// Remote name to use for the component's source repo (resolved, not assumed).
fn source_remote(component: &Component) -> String {
    git::resolve_default_remote(std::path::Path::new(&component.local_path))
}

#[cfg(test)]
mod tests {
    use super::{check_default_branch, validate_remote_sync, DefaultBranchRequirement};
    use homeboy_core::component::Component;
    use std::path::{Path, PathBuf};

    use homeboy_test_support::git::run as run_git;

    fn git_component(dir: &Path) -> Component {
        Component {
            id: "fixture".to_string(),
            local_path: dir.to_string_lossy().to_string(),
            ..Default::default()
        }
    }

    fn configure_git_user(dir: &Path) {
        run_git(dir, &["config", "user.email", "test@example.com"]);
        run_git(dir, &["config", "user.name", "Test"]);
    }

    fn commit_readme(dir: &Path, content: &str, message: &str) {
        std::fs::write(dir.join("README.md"), content).expect("write fixture");
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", message]);
    }

    /// Bare `main` remote seeded with one commit, plus a configured clone of it
    /// at `<root>/checkout`. Returns `(seed, checkout)`.
    fn remote_with_checkout(root: &Path) -> (PathBuf, PathBuf) {
        let remote = root.join("remote.git").to_string_lossy().to_string();
        let seed = root.join("seed");
        let checkout = root.join("checkout");

        run_git(
            root,
            &["init", "--bare", "--initial-branch", "main", &remote],
        );
        run_git(root, &["clone", &remote, "seed"]);
        configure_git_user(&seed);
        commit_readme(&seed, "fixture\n", "Initial commit");
        run_git(&seed, &["push", "-q", "origin", "main"]);

        run_git(root, &["clone", &remote, "checkout"]);
        configure_git_user(&checkout);
        (seed, checkout)
    }

    fn git_revision(dir: &Path, reference: &str) -> String {
        let output =
            homeboy_test_support::git::GitFixture::new(dir).execute(&["rev-parse", reference]);
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .expect("revision is UTF-8")
            .trim()
            .to_string()
    }

    #[test]
    fn default_branch_check_matches_local_branch_name_without_remote() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        run_git(dir, &["init", "-q"]);
        run_git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        check_default_branch(&git_component(dir), DefaultBranchRequirement::AtTip)
            .expect("main should be allowed");

        run_git(dir, &["symbolic-ref", "HEAD", "refs/heads/feature"]);
        let err = check_default_branch(&git_component(dir), DefaultBranchRequirement::AtTip)
            .expect_err("feature should fail");

        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err
            .message
            .contains("branch 'feature' because the repo default branch is 'main'"));
    }

    /// A detached HEAD that is not the default tip must be refused, naming the
    /// branch it would push to and both revisions involved.
    #[test]
    fn default_branch_check_blocks_detached_non_default_commits() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (seed, checkout) = remote_with_checkout(temp.path());
        commit_readme(&seed, "tip\n", "Tip commit");
        run_git(&seed, &["push", "-q", "origin", "main"]);
        run_git(&checkout, &["fetch", "-q", "origin"]);
        run_git(&checkout, &["checkout", "-q", "--detach", "origin/main~1"]);
        let old_revision = git_revision(&checkout, "HEAD");
        let default_revision = git_revision(&checkout, "origin/main");

        let err = check_default_branch(&git_component(&checkout), DefaultBranchRequirement::AtTip)
            .expect_err("detached older commit should fail");
        assert!(err.message.contains("detached HEAD"));
        assert!(err.message.contains("main"));
        assert!(err.message.contains(&old_revision));
        assert!(err.message.contains(&default_revision));

        run_git(&checkout, &["checkout", "-q", "--orphan", "unrelated"]);
        commit_readme(&checkout, "unrelated\n", "Unrelated commit");
        run_git(&checkout, &["checkout", "-q", "--detach"]);
        let unrelated_revision = git_revision(&checkout, "HEAD");

        let err = check_default_branch(&git_component(&checkout), DefaultBranchRequirement::AtTip)
            .expect_err("detached unrelated commit should fail");
        assert!(err.message.contains(&unrelated_revision));
        assert!(err.message.contains(&default_revision));
    }

    #[test]
    fn default_branch_check_resolves_default_through_non_origin_remote() {
        // A framework-agnostic orchestrator must release repos whose remote is
        // not named `origin`.
        let temp = tempfile::tempdir().expect("tempdir");
        let (_, checkout) = remote_with_checkout(temp.path());
        run_git(&checkout, &["remote", "rename", "origin", "upstream"]);

        check_default_branch(&git_component(&checkout), DefaultBranchRequirement::AtTip)
            .expect("default branch should be allowed through a non-origin remote");
    }

    #[test]
    fn default_branch_check_allows_release_branch_at_remote_default_tip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_, checkout) = remote_with_checkout(temp.path());
        run_git(&checkout, &["checkout", "-q", "-b", "release-local"]);

        assert_eq!(
            check_default_branch(&git_component(&checkout), DefaultBranchRequirement::AtTip)
                .expect("release branch at origin/main tip should pass"),
            "main"
        );
    }

    #[test]
    fn default_branch_check_blocks_feature_branch_ahead_of_remote_default() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_, checkout) = remote_with_checkout(temp.path());
        run_git(&checkout, &["checkout", "-q", "-b", "feature"]);
        commit_readme(&checkout, "fixture\nfeature\n", "Feature commit");

        let err = check_default_branch(&git_component(&checkout), DefaultBranchRequirement::AtTip)
            .expect_err("feature branch ahead of origin/main should fail");

        assert!(err
            .message
            .contains("branch 'feature' because the repo default branch is 'main'"));
        assert!(err.details.to_string().contains(
            "release from 'main' so the tag target is published through the default branch"
        ));
    }

    #[test]
    fn default_branch_ancestry_blocks_default_branch_not_based_on_remote_default() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_, checkout) = remote_with_checkout(temp.path());
        run_git(&checkout, &["checkout", "--orphan", "replacement"]);
        commit_readme(&checkout, "replacement\n", "Replacement root");
        run_git(&checkout, &["branch", "-M", "main"]);

        let err = check_default_branch(
            &git_component(&checkout),
            DefaultBranchRequirement::BasedOnDefault,
        )
        .expect_err("unrelated local main should fail");

        assert!(err.message.contains(
            "branch 'main' because it is not safely based on the repo default branch 'main'"
        ));
        assert!(err.details.to_string().contains("homeboy release --apply"));
    }

    #[test]
    fn default_branch_reachability_blocks_detached_unreachable_head() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_, checkout) = remote_with_checkout(temp.path());
        run_git(&checkout, &["checkout", "--orphan", "replacement"]);
        commit_readme(&checkout, "replacement\n", "Replacement root");
        run_git(&checkout, &["checkout", "--detach"]);

        let err = check_default_branch(
            &git_component(&checkout),
            DefaultBranchRequirement::ReachableFromDefault,
        )
        .expect_err("detached unreachable HEAD should fail");

        assert!(err.message.contains(
            "detached HEAD because HEAD is not reachable from the repo default branch 'main'"
        ));
        assert!(err
            .details
            .to_string()
            .contains("creating a GitHub Release"));
    }

    #[test]
    fn remote_sync_fast_forwards_behind_checkout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (seed, checkout) = remote_with_checkout(temp.path());
        commit_readme(&seed, "fixture\nsecond\n", "Second commit");
        run_git(&seed, &["push", "-q", "origin", "main"]);

        validate_remote_sync(&git_component(&checkout)).expect("checkout should fast-forward");

        assert_eq!(
            git_revision(&checkout, "HEAD"),
            git_revision(&checkout, "origin/main")
        );
    }

    /// The release plan detaches by construction when a caller nominates a
    /// prepared ref, so every requirement must agree that a detached checkout
    /// of the remote default tip is releasable through the default branch.
    #[test]
    fn default_branch_requirements_agree_on_detached_default_tip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_, checkout) = remote_with_checkout(temp.path());
        run_git(&checkout, &["checkout", "-q", "--detach", "origin/main"]);

        let component = git_component(&checkout);

        for requirement in [
            DefaultBranchRequirement::AtTip,
            DefaultBranchRequirement::BasedOnDefault,
            DefaultBranchRequirement::ReachableFromDefault,
        ] {
            assert_eq!(
                check_default_branch(&component, requirement)
                    .expect("detached default tip should pass every requirement"),
                "main"
            );
        }
    }
}
