//! Shared advanced-remote reconciliation for the release push step and
//! `release --recover` (issues #3611, #5502, #6141).
//!
//! When the remote release branch advances after the release commit/tag were
//! created, git rejects the branch push as non-fast-forward. Two callers must
//! reconcile that state the same way:
//!
//! - the reactive push step ([`super::executor`]'s `git_push`), which hits the
//!   rejection live, and
//! - the proactive `--recover` flow ([`super::workflow_recover`]), which finds
//!   the same partial state after the fact.
//!
//! This module owns the shared rebase and changelog update. The live release
//! reruns its artifact steps before retrying the atomic branch-and-tag push;
//! `--recover` reconciles only the branch.

use homeboy_core::component::Component;
use homeboy_core::engine::text;
use homeboy_core::error::Result;
use homeboy_core::git;
use std::path::Path;

use crate::release::changelog;

/// Describes the commits that landed on the remote branch between the reviewed
/// dry-run/preflight plan and the final tag/notes creation (issue #6141).
pub(crate) struct ConcurrentAdvance {
    /// The pre-rebase release HEAD — the tip the dry-run plan was built against.
    base: String,
    /// The advanced remote head the release commit was rebased onto.
    remote_head: String,
    /// Commits newly included by the advance (`base..remote_head`), newest first.
    commits: Vec<git::CommitInfo>,
}

impl ConcurrentAdvance {
    fn short(rev: &str) -> &str {
        &rev[..rev.len().min(8)]
    }

    /// Structured representation for the step `data` payload so downstream
    /// summaries can report exactly which commits/PRs were auto-included.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "base": self.base,
            "remote_head": self.remote_head,
            "range": format!("{}..{}", Self::short(&self.base), Self::short(&self.remote_head)),
            "count": self.commits.len(),
            "commits": self.commits
                .iter()
                .map(|c| serde_json::json!({ "hash": c.hash, "subject": c.subject }))
                .collect::<Vec<_>>(),
        })
    }
}

/// Push `source` to the release branch, atomically with its tags for a live release.
/// Branch reconciliation for `--recover` does not publish tags.
pub(crate) fn push_release_branch(
    component: &Component,
    component_id: &str,
    source: &str,
    branch: &str,
    tag: Option<&str>,
) -> Result<git::GitOutput> {
    git::push_at(
        Some(component_id),
        git::PushOptions {
            // Explicitly request the tag so an existing conflicting remote tag
            // rejects the whole transaction instead of being skipped by --follow-tags.
            additional_refspecs: tag
                .into_iter()
                .map(|tag| format!("refs/tags/{tag}:refs/tags/{tag}"))
                .collect(),
            // The branch and the release tag must land together or not at all.
            // A remote that rejects the branch per-ref -- branch protection
            // requiring a pull request, or a non-fast-forward after the remote
            // advanced -- otherwise still accepts the tag from this same push,
            // stranding the tag on a commit that never reached the branch
            // (issues #13529, #13677, #14139).
            atomic: true,
            force_with_lease: false,
            refspec: Some(format!("{source}:refs/heads/{branch}")),
            ..Default::default()
        },
        Some(&component.local_path),
    )
}

/// Merge the release commit into the advanced remote head and return the merge.
///
/// The checkout and the tag stay on the release commit, so the tag names
/// exactly the source that was released and packaged. The commits the remote
/// gained are not in this release; the next one starts after the tag and
/// includes them.
pub(crate) fn merge_into_advanced_remote(
    component: &Component,
    component_id: &str,
    release_commit: &str,
    remote_commit: &str,
    message: &str,
) -> Result<String> {
    let scope = super::scope::ReleaseScope::resolve(component, component_id)?;
    let repo = std::path::Path::new(&scope.git_root);
    let output = git::run_git_output(
        repo,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "--no-messages",
            remote_commit,
            release_commit,
        ],
        "merge release commit into advanced remote",
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut fields = stdout.split('\0');
    let tree = fields.next().unwrap_or_default();
    let tree = if output.status.success() {
        tree.to_string()
    } else if output.status.code() == Some(1) {
        merge_release_metadata(
            component,
            &scope,
            release_commit,
            remote_commit,
            tree,
            fields,
        )?
    } else {
        return Err(homeboy_core::Error::git_command_failed(format!(
            "Could not merge exact release: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    };
    git::run_git(
        repo,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            remote_commit,
            "-p",
            release_commit,
            "-m",
            message,
        ],
        "commit release merge",
    )
    .map(|commit| commit.trim().to_string())
}

/// Resolve conflicts caused solely by an already-integrated release. Preserve
/// its changelog history and refuse conflicts in source or independently edited
/// version files. The temporary index does not touch the tagged checkout.
fn merge_release_metadata<'a>(
    component: &Component,
    scope: &super::scope::ReleaseScope,
    release: &str,
    remote: &str,
    tree: &str,
    conflicts: impl Iterator<Item = &'a str>,
) -> Result<String> {
    use super::version::{parse_versions, resolve_target_pattern, resolve_version_file_path};
    use homeboy_core::Error;

    let repo = Path::new(&scope.git_root);
    let conflict =
        || Error::git_command_failed("Exact release conflicts with changes on the remote branch");
    let candidate = super::version::read_component_version(component)?.version;
    // The local candidate is not reachable from the remote tip yet.
    let prior = git::run_git_trimmed(
        repo,
        &[
            "tag",
            "--merged",
            remote,
            "--list",
            &scope.tag_name("*"),
            "--sort=-version:refname",
        ],
    )?
    .lines()
    .next()
    .map(str::to_string)
    .ok_or_else(conflict)?;
    let prior_version = git::extract_version_from_tag(&prior).ok_or_else(conflict)?;
    if semver::Version::parse(&prior_version).ok() >= semver::Version::parse(&candidate).ok()
        || !super::planning_semver::integrated_release_tag(scope, &prior, &prior_version)?
    {
        return Err(conflict());
    }
    let changelog = changelog::resolve_changelog_path(component)?;
    let targets = component.version_targets.as_deref().unwrap_or_default();
    let target_files = targets
        .iter()
        .map(|target| resolve_version_file_path(&component.local_path, &target.file))
        .collect::<Vec<_>>();
    let allowed =
        super::planning_worktree::get_release_allowed_files(&changelog, &target_files, repo);
    let source = format!("{release}^");
    let primary = targets.first().ok_or_else(conflict)?;
    let primary_path = Path::new(&target_files[0])
        .strip_prefix(repo)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(conflict)?;
    let primary_content = read_metadata_blob(repo, &source, primary_path)?.ok_or_else(conflict)?;
    let versions =
        parse_versions(&primary_content, &resolve_target_pattern(primary)?).ok_or_else(conflict)?;
    let source_version = text::require_identical(&versions, &primary.file)
        .ok()
        .filter(|version| !version.is_empty())
        .ok_or_else(conflict)?;
    let index = git::private_index(repo)?;
    let env = [(
        "GIT_INDEX_FILE".to_string(),
        index.path().to_string_lossy().into_owned(),
    )];
    let index_git = |args: &[&str]| git::run_git_trimmed_with_env(repo, args, &env);
    index_git(&["read-tree", tree])?;
    for path in conflicts.filter(|path| !path.is_empty()) {
        if !allowed.iter().any(|allowed| allowed == path) {
            return Err(conflict());
        }
        let blob = if changelog.strip_prefix(repo).ok() == Some(Path::new(path)) {
            let read = |rev: &str| {
                git::run_git(
                    repo,
                    &["show", &format!("{rev}:{path}")],
                    "read release changelog",
                )
            };
            let before = read(&source)?;
            let prepared = read(release)?;
            let published = read(remote)?;
            let heading = format!("\n## [{candidate}]");
            let start = prepared.find(&heading).ok_or_else(conflict)?;
            let next = prepared[start + 1..]
                .find("\n## [")
                .map_or(prepared.len(), |offset| start + 1 + offset);
            let without = format!("{}{}", &prepared[..start], &prepared[next..]);
            if without.trim() != before.trim() {
                return Err(conflict());
            }
            let insert = published.find("\n## [").ok_or_else(conflict)?;
            let merged = format!(
                "{}{}{}",
                &published[..insert],
                &prepared[start..next],
                &published[insert..]
            );
            let file = tempfile::NamedTempFile::new()
                .map_err(|e| Error::internal_io(e.to_string(), None))?;
            std::fs::write(file.path(), merged)
                .map_err(|e| Error::internal_io(e.to_string(), None))?;
            git::run_git_trimmed(
                repo,
                &["hash-object", "-w", "--", &file.path().to_string_lossy()],
            )?
        } else {
            let before = read_metadata_blob(repo, &source, path)?.ok_or_else(conflict)?;
            let prepared = read_metadata_blob(repo, release, path)?.ok_or_else(conflict)?;
            let published = read_metadata_blob(repo, remote, path)?.ok_or_else(conflict)?;
            if !matches_release_version_edits(
                &before,
                &prepared,
                &published,
                &source_version,
                &candidate,
                &prior_version,
            ) {
                return Err(conflict());
            }
            git::run_git_trimmed(
                repo,
                &["rev-parse", "--verify", &format!("{release}:{path}")],
            )?
        };
        // Only regular metadata files are resolved here; retain the mode from
        // the remote tree and reject deletions or type changes.
        let entry = git::run_git_trimmed(repo, &["ls-tree", remote, "--", path])?;
        let mode = entry
            .split_whitespace()
            .next()
            .filter(|mode| matches!(*mode, "100644" | "100755"))
            .ok_or_else(conflict)?;
        index_git(&[
            "update-index",
            "--cacheinfo",
            &format!("{mode},{blob},{path}"),
        ])?;
    }
    index_git(&["write-tree"])
}

fn read_metadata_blob(repo: &Path, rev: &str, path: &str) -> Result<Option<String>> {
    let output = git::run_git_output(
        repo,
        &["cat-file", "blob", &format!("{rev}:{path}")],
        "read release metadata file",
    )?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten())
}

/// Only lines the candidate bumped may differ on the remote. Keep the line
/// endings in the comparison so unrelated byte changes also refuse the merge.
fn matches_release_version_edits(
    source: &str,
    candidate: &str,
    remote: &str,
    source_version: &str,
    candidate_version: &str,
    prior_version: &str,
) -> bool {
    let mut candidate_lines = candidate.split_inclusive('\n');
    let mut remote_lines = remote.split_inclusive('\n');
    for source_line in source.split_inclusive('\n') {
        let (Some(candidate_line), Some(remote_line)) =
            (candidate_lines.next(), remote_lines.next())
        else {
            return false;
        };
        let matches = if candidate_line == source_line {
            remote_line == source_line
        } else {
            candidate_line == source_line.replace(source_version, candidate_version)
                && remote_line == source_line.replace(source_version, prior_version)
        };
        if !matches {
            return false;
        }
    }
    candidate_lines.next().is_none() && remote_lines.next().is_none()
}

/// Rebase onto the advanced remote head and update the changelog, without
/// touching any tags or pushing. A conflicting rebase is aborted.
pub(crate) fn rebase_onto_advanced_remote(
    component: &Component,
    component_id: &str,
    head_commit: &str,
    remote_commit: &str,
) -> Result<Option<ConcurrentAdvance>> {
    let path = &component.local_path;

    // Capture the commits that landed on the remote between the pre-rebase
    // release HEAD (what the dry-run plan was reviewed against) and the advanced
    // remote head. These are auto-included in the final release after the rebase
    // (issue #6141).
    let advance = resolve_concurrent_advance(path, head_commit, remote_commit);

    let rebase = git::rebase_at(
        Some(component_id),
        git::RebaseOptions {
            onto: Some(remote_commit.to_string()),
            ..Default::default()
        },
        Some(path),
    )?;
    if !rebase.success {
        // Conflicting rebase — abort to leave the tree clean and defer to the
        // operator. Recovery is not safe to automate here.
        let _ = git::rebase_at(
            Some(component_id),
            git::RebaseOptions {
                abort: true,
                ..Default::default()
            },
            Some(path),
        );
        return Ok(None);
    }

    record_advanced_commits_in_changelog(component, component_id, head_commit);
    Ok(Some(advance))
}

/// Add changelog entries for the releasable commits the rebase pulled into this
/// release, amending them into the replayed release commit.
///
/// The changelog was generated before the remote advanced. If this release is
/// tagged at the rebased commit, the next release starts after these commits,
/// so without this they never reach the changelog (issue #15448). Uses the
/// same release scope and entry rules as the planner. Best-effort: a failure
/// is logged and the release still pushes.
fn record_advanced_commits_in_changelog(
    component: &Component,
    component_id: &str,
    pre_rebase_head: &str,
) {
    match amend_changelog_with_advanced_commits(component, pre_rebase_head) {
        Ok(0) => {}
        Ok(count) => homeboy_core::log_status!(
            "release",
            "Added {} changelog entr{} for commits auto-included from the advanced remote",
            count,
            if count == 1 { "y" } else { "ies" }
        ),
        Err(err) => homeboy_core::log_status!(
            "release",
            "Warning: could not add changelog entries for auto-included commits in {}: {}",
            component_id,
            err.message
        ),
    }
}

fn amend_changelog_with_advanced_commits(
    component: &Component,
    pre_rebase_head: &str,
) -> Result<usize> {
    // `pre_rebase_head..HEAD` is the advanced commits plus the replayed release
    // commit, which is not releasable and drops out below.
    let releasable: Vec<git::CommitInfo> =
        git::get_component_changes_since_tag(component, Some(pre_rebase_head))?
            .into_iter()
            .filter(|commit| commit.category.to_changelog_entry_type().is_some())
            .collect();
    if releasable.is_empty() {
        return Ok(0);
    }
    if component.changelog_target.is_none() {
        return Ok(0);
    }

    let changelog_path = changelog::resolve_changelog_path(component)?;
    let content = homeboy_core::engine::local_files::LocalFs::new().read(&changelog_path)?;
    let Some(version) = changelog::get_latest_finalized_version(&content) else {
        return Ok(0);
    };
    let settings = changelog::resolve_effective_settings(Some(component));
    let grouped = super::planning_changelog::group_commits_for_changelog(&releasable);
    let entries: std::collections::HashMap<&str, Vec<String>> = grouped
        .iter()
        .map(|(entry_type, messages)| (entry_type.as_str(), messages.clone()))
        .collect();
    let (updated, changed) = changelog::append_to_finalized_section(
        &content,
        &settings.next_section_aliases,
        &version,
        &entries,
    )?;
    if !changed {
        return Ok(0);
    }

    homeboy_core::engine::local_files::LocalFs::new().write(&changelog_path, &updated)?;
    let path = &component.local_path;
    let changelog_arg = changelog_path.to_string_lossy().to_string();
    git::run_git(
        std::path::Path::new(path),
        &["add", "--", &changelog_arg],
        "stage recovered changelog",
    )?;
    git::run_git(
        std::path::Path::new(path),
        &["commit", "--amend", "--no-edit", "--no-verify"],
        "amend recovered release commit",
    )?;
    Ok(releasable.len())
}

/// Resolve the commits that landed on the remote between the pre-rebase release
/// HEAD and the advanced remote head (`base..remote_head`).
///
/// Best-effort: a git failure listing the range must never block the recovery —
/// the advance still gets reported (with an empty commit list) so the operator
/// at least sees the base/head SHAs that changed (issue #6141).
fn resolve_concurrent_advance(path: &str, base: &str, remote_head: &str) -> ConcurrentAdvance {
    let commits = git::get_commits_in_range(path, base, remote_head).unwrap_or_default();
    ConcurrentAdvance {
        base: base.to_string(),
        remote_head: remote_head.to_string(),
        commits,
    }
}
