//! Release-notes body construction, generated-notes probes, and footer rewrites.

use crate::release::changelog;
use crate::release::scope::ReleaseScope;
use crate::release::types::ReleaseState;
use homeboy_core::component::Component;
use homeboy_core::component::GithubConfig;
use homeboy_core::error::{Error, Result};
use homeboy_core::git;
use homeboy_core::git::release_download::GitHubRepo;
use homeboy_core::git::GhClient;
use serde::Deserialize;
use std::collections::HashSet;

use super::gh_cli::{
    gh_failure_diagnostic, github_release_upload_timeout, run_gh_command, safe_filename,
};

/// The exact GitHub Release body Homeboy posts, with provenance.
///
/// This is the single source of truth for the release body (issue #3508). Every
/// path that needs the body — the live `gh release create`, the persisted notes
/// artifact, the JSON step data, and the repair/recovery commands — reads it
/// from here so an operator never reconstructs a divergent "equivalent" body.
///
/// The body is one of:
/// - GitHub-generated notes with the `**Full Changelog**` footer rewritten to
///   point at the component's changelog URL (`source = GeneratedNotes`), or
/// - component-scoped commit notes, or the changelog section text from
///   [`ReleaseState::notes`] when enrichment is unavailable, with the same
///   changelog footer appended (`source = ChangelogFallback`).
#[derive(Debug, Clone)]
pub(crate) struct GitHubReleaseBody {
    /// The exact markdown body passed to `gh release create --notes`.
    pub(crate) body: String,
    /// Whether GitHub-generated notes succeeded. `false` means the changelog
    /// fallback body was used.
    pub(crate) generated_notes_ok: bool,
    /// The changelog URL embedded in the footer, when one was resolved.
    pub(crate) changelog_url: Option<String>,
    pub(crate) source: String,
}

impl GitHubReleaseBody {
    /// Human/JSON-readable label distinguishing the body's provenance so
    /// operators can tell generated notes from the changelog fallback.
    pub(crate) fn source_label(&self) -> &str {
        &self.source
    }
}

/// Build the exact GitHub Release body Homeboy will post (issue #3508).
///
/// Distinguishing the four concepts the issue calls out:
/// - *changelog section text* lives in [`ReleaseState::notes`],
/// - *changelog URL* is the `changelog_url` link,
/// - *final GitHub Release body* is what this function returns,
/// - *structured step metadata* is the JSON emitted by the step.
pub(crate) fn build_github_release_body(
    component: &Component,
    github: &GitHubRepo,
    tag: &str,
    state: &ReleaseState,
    changelog_url: Option<&str>,
    notes_start_tag: Option<&str>,
) -> GitHubReleaseBody {
    if let Some(exact) = &state.exact_release_notes {
        return GitHubReleaseBody {
            body: exact.body.clone(),
            generated_notes_ok: false,
            changelog_url: None,
            source: exact.source.clone(),
        };
    }
    if component_release_notes_require_changelog_fallback(component) {
        homeboy_core::log_status!(
            "release",
            "Using Homeboy changelog notes for component-scoped release {} because GitHub generated release notes cannot path-filter monorepo commits",
            tag
        );
        return GitHubReleaseBody {
            body: component_scoped_release_notes(
                component,
                github,
                state,
                changelog_url,
                tag,
                notes_start_tag,
            ),
            generated_notes_ok: false,
            changelog_url: changelog_url.map(str::to_string),
            source: "changelog-fallback".to_string(),
        };
    }

    match github_generated_notes(github, &component.github, tag, notes_start_tag) {
        Ok(generated_notes) => {
            let body = changelog_url
                .map(|url| replace_full_changelog_footer(&generated_notes, url))
                .unwrap_or(generated_notes);
            GitHubReleaseBody {
                body,
                generated_notes_ok: true,
                changelog_url: changelog_url.map(str::to_string),
                source: "generated-notes".to_string(),
            }
        }
        Err(err) => {
            homeboy_core::log_status!(
                "release",
                "⚠ GitHub generated release notes failed: {} — falling back to changelog notes",
                err
            );
            GitHubReleaseBody {
                body: fallback_release_notes(state, changelog_url, tag),
                generated_notes_ok: false,
                changelog_url: changelog_url.map(str::to_string),
                source: "changelog-fallback".to_string(),
            }
        }
    }
}

fn component_release_notes_require_changelog_fallback(component: &Component) -> bool {
    ReleaseScope::resolve(component, &component.id)
        .map(|scope| !scope.path_prefix.is_empty() || !scope.path_prefixes.is_empty())
        .unwrap_or(false)
}

/// Enrich the same component-scoped release range used for changelog generation
/// only at the GitHub presentation boundary. The persisted changelog remains
/// durable history without forge-specific links or author metadata.
fn component_scoped_release_notes(
    component: &Component,
    github: &GitHubRepo,
    state: &ReleaseState,
    changelog_url: Option<&str>,
    tag: &str,
    previous_tag: Option<&str>,
) -> String {
    let entries = git::get_component_changes_since_tag(component, previous_tag)
        .ok()
        .map(|commits| {
            component_scoped_release_entries(commits, |hash| {
                associated_merged_pull_requests(github, &component.github, hash)
            })
        })
        .unwrap_or_default();

    let base = if entries.is_empty() {
        fallback_release_notes(state, None, tag)
    } else {
        format!("## What's Changed\n\n{}", entries.join("\n"))
    };
    changelog_url
        .map(|url| replace_full_changelog_footer(&base, url))
        .unwrap_or(base)
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AssociatedPullRequest {
    pub(crate) title: String,
    pub(crate) html_url: String,
    pub(crate) merged_at: Option<String>,
    pub(crate) user: AssociatedPullRequestAuthor,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AssociatedPullRequestAuthor {
    pub(crate) login: String,
}

/// Preserve the scoped git collector as the release authority. GitHub metadata
/// only changes how those selected commits are presented to reviewers.
pub(crate) fn component_scoped_release_entries(
    commits: Vec<git::CommitInfo>,
    mut associated_prs: impl FnMut(&str) -> Option<Vec<AssociatedPullRequest>>,
) -> Vec<String> {
    let mut seen_pull_requests = HashSet::new();
    commits
        .into_iter()
        .filter(|commit| commit.category.to_changelog_entry_type().is_some())
        .map(|commit| {
            let pull_requests = associated_prs(&commit.hash).unwrap_or_default();
            let merged = pull_requests
                .into_iter()
                .filter(|pull_request| pull_request.merged_at.is_some())
                .collect::<Vec<_>>();
            if merged.len() == 1 {
                let pull_request = &merged[0];
                if seen_pull_requests.insert(pull_request.html_url.clone()) {
                    return format!(
                        "* {} by @{} in {}",
                        pull_request.title, pull_request.user.login, pull_request.html_url
                    );
                }
                return String::new();
            }
            format!("* {}", git::strip_conventional_prefix(&commit.subject))
        })
        .filter(|entry| !entry.is_empty())
        .collect()
}

fn associated_merged_pull_requests(
    github: &GitHubRepo,
    config: &GithubConfig,
    hash: &str,
) -> Option<Vec<AssociatedPullRequest>> {
    let endpoint = format!(
        "repos/{}/{}/commits/{hash}/pulls",
        github.owner, github.repo
    );
    let output = run_gh_command(
        GhClient::for_repo_with_config(github, config).command(&["api", &endpoint]),
        github_release_upload_timeout(),
    );
    if output.timed_out || output.exit_code != Some(0) {
        homeboy_core::log_status!(
            "release",
            "GitHub associated-PR metadata unavailable for commit {}: {}",
            hash,
            gh_failure_diagnostic("gh api associated pull requests", &endpoint, &output).summary
        );
        return None;
    }
    serde_json::from_str(&output.stdout).ok()
}

/// Persist the exact release body to `build/<tag>-release-notes.md` so it is
/// inspectable after the run and so the repair `--notes-file` reproduces the
/// identical body. Returns the path on success; a write failure is non-fatal
/// (the repair commands fall back to regenerating notes).
pub(super) fn persist_release_body(component: &Component, tag: &str, body: &str) -> Option<String> {
    let build_dir = std::path::Path::new(&component.local_path).join("build");
    if let Err(err) = std::fs::create_dir_all(&build_dir) {
        homeboy_core::log_status!(
            "release",
            "⚠ Could not create build/ to persist release body: {}",
            err
        );
        return None;
    }
    let file = std::path::Path::new(&component.local_path).join(release_notes_path(tag));
    match std::fs::write(&file, body) {
        Ok(()) => Some(file.to_string_lossy().replace('\\', "/")),
        Err(err) => {
            homeboy_core::log_status!("release", "⚠ Could not persist release body: {}", err);
            None
        }
    }
}

/// Relative path reserved for the exact GitHub Release body persisted by Homeboy.
pub fn release_notes_path(tag: &str) -> String {
    format!("build/{}-release-notes.md", safe_filename(tag))
}

fn github_generated_notes(
    github: &GitHubRepo,
    config: &GithubConfig,
    tag: &str,
    previous_tag: Option<&str>,
) -> Result<String> {
    let endpoint = format!(
        "repos/{}/{}/releases/generate-notes",
        github.owner, github.repo
    );
    let tag_field = format!("tag_name={}", tag);
    let mut args: Vec<&str> = vec!["api", &endpoint, "-f", &tag_field, "--jq", ".body"];
    let previous_field;
    if let Some(previous) = previous_tag {
        previous_field = format!("previous_tag_name={}", previous);
        args.extend_from_slice(&["-f", &previous_field]);
    }

    let output = run_gh_command(
        GhClient::for_repo_with_config(github, config).command(&args),
        github_release_upload_timeout(),
    );

    if output.timed_out || output.exit_code != Some(0) {
        let diagnostic =
            gh_failure_diagnostic("gh api releases/generate-notes", &endpoint, &output);
        return Err(Error::internal_unexpected(diagnostic.summary));
    }

    Ok(output.stdout.trim().to_string())
}

pub(crate) fn github_changelog_url(
    component: &Component,
    github: &GitHubRepo,
    tag: &str,
) -> Option<String> {
    let changelog_path = changelog::resolve_changelog_path(component).ok()?;
    let release_scope = crate::release::scope::ReleaseScope::resolve(component, &component.id).ok();
    let component_path = release_scope
        .as_ref()
        .map(|scope| scope.component_path.as_str())
        .unwrap_or(component.local_path.as_str());
    let local_path = std::path::Path::new(component_path);
    let component_relative = changelog_path
        .strip_prefix(local_path)
        .unwrap_or(&changelog_path)
        .to_string_lossy()
        .replace('\\', "/");

    // The release URL is anchored at the repository root, but the changelog
    // path above is relative to the component directory. For a component that
    // lives in a monorepo subdirectory (e.g. `php-transformer`), prepend the
    // component's path prefix so the link points at the real file
    // (`php-transformer/CHANGELOG.md`) instead of a root-level `CHANGELOG.md`
    // that does not exist (issue #6146).
    let repo_relative = match release_scope {
        Some(scope) if !scope.path_prefix.is_empty() => {
            let prefix = scope.path_prefix.replace('\\', "/");
            let prefix = prefix.trim_matches('/');
            format!("{}/{}", prefix, component_relative)
        }
        _ => component_relative,
    };

    Some(format!(
        "https://{}/{}/{}/blob/{}/{}",
        github.host, github.owner, github.repo, tag, repo_relative
    ))
}

pub(crate) fn replace_full_changelog_footer(notes: &str, changelog_url: &str) -> String {
    let replacement = format!("**Full Changelog**: {}", changelog_url);
    let mut lines: Vec<&str> = notes.lines().collect();

    if let Some(index) = lines.iter().rposition(|line| {
        line.trim_start()
            .starts_with("**Full Changelog**: https://")
    }) {
        lines[index] = &replacement;
        return lines.join("\n");
    }

    if notes.trim().is_empty() {
        return replacement;
    }

    format!("{}\n\n{}", notes.trim_end(), replacement)
}

pub(crate) fn github_generated_notes_start_tag(
    component: &Component,
    tag: &str,
) -> Result<Option<String>> {
    let release_scope = crate::release::scope::ReleaseScope::resolve(component, &component.id)?;
    let previous = release_scope.previous_tag_before_any(tag)?;

    if let Some(previous_tag) = previous.as_deref() {
        if !homeboy_core::git::is_ancestor(&release_scope.git_root, previous_tag, tag)? {
            return Err(Error::validation_invalid_argument(
                "release-notes-range",
                format!(
                    "Previous release tag {} is not reachable from release tag {}. Refusing to generate GitHub release notes because using an older reachable tag would duplicate prior release ranges.",
                    previous_tag, tag
                ),
                Some(format!("Repository: {}", release_scope.git_root)),
                Some(vec![
                    format!(
                        "Merge or recover the {} release commit onto the selected release base/default branch, then rerun the release.",
                        previous_tag
                    ),
                    format!(
                        "Inspect the boundary: git merge-base --is-ancestor {} {}",
                        previous_tag, tag
                    ),
                ]),
            ));
        }
    }

    Ok(previous)
}

pub(crate) fn github_release_notes_start_tag(component: &Component, tag: &str) -> Option<String> {
    match github_generated_notes_start_tag(component, tag) {
        Ok(notes_start_tag) => notes_start_tag,
        Err(err) => {
            homeboy_core::log_status!(
                "release",
                "GitHub-generated release notes unavailable for {}: {}. Falling back to Homeboy release notes.",
                tag,
                err
            );
            None
        }
    }
}

/// Build the release body used when GitHub-generated notes are unavailable.
///
/// Prefer the changelog section captured in [`ReleaseState::notes`]; fall back
/// to a minimal `Release <tag>` body. Either way, append the changelog link
/// footer when we have one so the fallback release still points back at the
/// full changelog.
pub(crate) fn fallback_release_notes(
    state: &ReleaseState,
    changelog_url: Option<&str>,
    tag: &str,
) -> String {
    let base = state
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|notes| !notes.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Release {}", tag));

    match changelog_url {
        Some(url) => replace_full_changelog_footer(&base, url),
        None => base,
    }
}
