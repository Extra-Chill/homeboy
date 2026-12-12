//! Changelog entries for a version range, read at a git ref.
//!
//! Shared range selection for deploy results, dependency refresh notes, and
//! `homeboy release changelog show --since`.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Serialize;

use homeboy_core::component::{self, Component, GithubConfig};
use homeboy_core::engine::local_files;
use homeboy_core::error::{Error, Result};
use homeboy_core::git::{self, release_download};

use super::io::{resolve_changelog_path, CHANGELOG_CANDIDATES};
use super::sections::{entries_in_range, render_entries_markdown, ChangelogEntry};

/// Repo-relative changelog paths to try, configured target first.
fn changelog_candidates(component: &Component) -> Vec<String> {
    let mut paths: Vec<String> = component.changelog_target.iter().cloned().collect();
    for candidate in CHANGELOG_CANDIDATES {
        if !paths.iter().any(|path| path == candidate) {
            paths.push((*candidate).to_string());
        }
    }
    paths
}

fn git_show(local_path: &str, git_ref: &str, path: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["-C", local_path, "show"])
        .arg(format!("{git_ref}:./{}", path.trim_start_matches("./")))
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn ref_exists(local_path: &str, git_ref: &str) -> bool {
    Command::new("git")
        .args([
            "-C",
            local_path,
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
        ])
        .arg(format!("{git_ref}^{{commit}}"))
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Read a component's changelog as it was at `git_ref`.
///
/// - With a local checkout, a resolvable ref is read with `git show`; without
///   a resolvable ref the working tree is read.
/// - For release deployments, read the exact release tag from the original
///   checkout when available, or from GitHub. Never use the working tree.
///
/// `Ok(None)` means no changelog exists at that ref.
pub fn read_changelog_at_ref(
    component: &Component,
    git_ref: Option<&str>,
) -> Result<Option<String>> {
    let candidates = changelog_candidates(component);
    if component.has_local_checkout() {
        if let Some(git_ref) = git_ref.filter(|r| ref_exists(&component.local_path, r)) {
            return Ok(candidates
                .iter()
                .find_map(|path| git_show(&component.local_path, git_ref, path)));
        }
        let root = Path::new(&component.local_path);
        return Ok(candidates
            .iter()
            .map(|path| root.join(path))
            .find(|path| path.is_file())
            .and_then(|path| std::fs::read_to_string(path).ok()));
    }

    let tag = git_ref.ok_or_else(|| {
        Error::validation_invalid_argument(
            "deployed_ref",
            "no release tag is known to read the changelog at",
            None,
            None,
        )
    })?;
    if let Some(checkout) = component.release_source_checkout.as_deref() {
        let tag_ref = format!("refs/tags/{tag}");
        if ref_exists(checkout, &tag_ref) || fetch_changelog_tag(component, checkout, &tag_ref) {
            return Ok(candidates
                .iter()
                .find_map(|path| git_show(checkout, &tag_ref, path)));
        }
    }

    let remote_url = component.remote_url.as_deref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "remote_url",
            "component has no local checkout and no remote_url to read its changelog from",
            None,
            None,
        )
    })?;
    let github = release_download::parse_github_url(remote_url).ok_or_else(|| {
        Error::validation_invalid_argument(
            "remote_url",
            format!("'{remote_url}' is not a GitHub repository"),
            None,
            None,
        )
    })?;
    let prefix = component
        .release_source_subpath
        .as_deref()
        .unwrap_or_default();
    for path in &candidates {
        let path = format!("{prefix}{}", path.trim_start_matches("./"));
        if let Some(bytes) =
            release_download::fetch_repo_file_at_tag(&github, &component.github, tag, &path)?
        {
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    Ok(None)
}

fn fetch_changelog_tag(component: &Component, checkout: &str, tag_ref: &str) -> bool {
    let Some(remote) = component.remote_url.as_deref() else {
        return false;
    };
    let checkout_path = Path::new(checkout);
    if git::output_allow_empty(checkout_path, &["check-ref-format", tag_ref]).is_none() {
        return false;
    }
    let env = git::git_transport_env_for_remote(Some(remote), &component.github);
    let refspec = format!("{tag_ref}:{tag_ref}");
    git::fetch_remote_tracking_refs_until(
        checkout_path,
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            remote,
            &refspec,
        ],
        "fetch deploy changelog tag",
        &env,
        Instant::now() + Duration::from_secs(30),
    )
    .is_ok()
        && ref_exists(checkout, tag_ref)
}

/// The changelog entries a deploy shipped, plus a warning when they could not
/// be determined. Never fails: a missing or unreadable changelog yields an
/// empty list and a warning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeploymentChanges {
    pub changes: Vec<ChangelogEntry>,
    pub warning: Option<String>,
}

/// Entries in `(previous_version, deployed_version]`. Without a local checkout,
/// prefer the changelog from `artifact_path` (the selected payload) over the
/// repository changelog at `deployed_ref`.
///
/// A fresh install (`previous_version: None`) or a deploy that does not move
/// forward ships no changelog range, so it returns an empty list without a
/// warning.
pub fn deployment_changes(
    component: &Component,
    previous_version: Option<&str>,
    deployed_version: Option<&str>,
    deployed_ref: Option<&str>,
    artifact_path: Option<&Path>,
) -> DeploymentChanges {
    let warn = |reason: String| DeploymentChanges {
        changes: Vec::new(),
        warning: Some(format!("deployment changes unavailable: {reason}")),
    };
    let Some(previous) = previous_version else {
        return DeploymentChanges::default();
    };
    let Some(deployed) = deployed_version else {
        return warn("deployed version is unknown".to_string());
    };
    let parse = |v: &str| semver::Version::parse(v.trim().trim_start_matches('v'));
    match (parse(previous), parse(deployed)) {
        (Ok(previous), Ok(deployed)) if deployed <= previous => {
            return DeploymentChanges::default();
        }
        (Ok(_), Ok(_)) => {}
        _ => {
            return warn(format!(
                "cannot compare versions '{previous}' and '{deployed}'"
            ))
        }
    }
    let artifact_changelog = artifact_path
        .filter(|_| !component.has_local_checkout())
        .and_then(|path| std::fs::File::open(path).ok())
        .and_then(|file| {
            release_download::read_file_from_release_zip(file, &changelog_candidates(component))
                .ok()
                .flatten()
        })
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    let content = match artifact_changelog.map_or_else(
        || read_changelog_at_ref(component, deployed_ref),
        |content| Ok(Some(content)),
    ) {
        Ok(Some(content)) => content,
        Ok(None) => {
            return warn(format!(
                "no changelog found{}",
                deployed_ref.map(|r| format!(" at {r}")).unwrap_or_default()
            ))
        }
        Err(error) => return warn(error.message.clone()),
    };
    match entries_in_range(&content, Some(previous), Some(deployed)) {
        Ok(changes) => DeploymentChanges {
            changes,
            warning: None,
        },
        Err(error) => warn(error.message.clone()),
    }
}

/// Read the upstream changelog range from the exact tag selected by dependency
/// refresh, without requiring a registered component or using a working tree.
pub fn dependency_changes_at_tag(
    repo: &str,
    tag: &str,
    github_config: &GithubConfig,
    since: &str,
    until: &str,
) -> Result<Vec<ChangelogEntry>> {
    let tag_ref = format!("refs/tags/{tag}");
    let content = if let Some(github) = release_download::parse_github_url(repo) {
        read_tagged_changelog(|path| {
            Ok(
                release_download::fetch_repo_file_at_tag(&github, github_config, &tag_ref, path)?
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
            )
        })?
    } else {
        let scratch = tempfile::tempdir().map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some("create changelog scratch repository".into()),
            )
        })?;
        let root = scratch.path();
        git::run_git(
            root,
            &["init", "--bare", "-q"],
            "init changelog scratch repository",
        )?;
        git::run_git_with_env_timeout(
            root,
            &[
                "fetch",
                "--depth=1",
                "--no-tags",
                "--",
                repo,
                &format!("{tag_ref}:{tag_ref}"),
            ],
            "fetch dependency changelog tag",
            &git::git_transport_env_for_remote(Some(repo), github_config),
            Duration::from_secs(30),
        )
        .map_err(|_| {
            // Git diagnostics may contain credentials from the source URL.
            Error::validation_invalid_argument(
                "changelog",
                format!("could not fetch upstream tag {tag}"),
                None,
                None,
            )
        })?;
        read_tagged_changelog(|path| {
            Ok(git::output_optional_bytes(
                root,
                &[
                    "show",
                    &format!("{tag_ref}:{}", path.trim_start_matches("./")),
                ],
            )
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
        })?
    };
    let content = content.ok_or_else(|| {
        Error::validation_invalid_argument(
            "changelog",
            format!("no changelog found at {tag}"),
            None,
            None,
        )
    })?;
    entries_in_range(&content, Some(since), Some(until))
}

fn read_tagged_changelog(
    mut read_file: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<Option<String>> {
    let configured_target = read_file("homeboy.json")?
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|config| config["changelog_target"].as_str().map(str::to_owned))
        .map(|path| path.trim_start_matches("./").to_string())
        .filter(|path| {
            // The tagged configuration can only select a file in its own tree.
            path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        });
    for path in configured_target.as_deref().into_iter().chain(
        CHANGELOG_CANDIDATES
            .iter()
            .copied()
            .filter(|path| Some(*path) != configured_target.as_deref()),
    ) {
        if let Some(content) = read_file(path)? {
            return Ok(Some(content));
        }
    }
    Ok(None)
}

// === Changelog Range Show ===

#[derive(Debug, Clone, Serialize)]
pub struct ShowRangeOutput {
    pub component_id: String,
    pub changelog_path: String,
    pub since: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    pub entries: Vec<ChangelogEntry>,
    pub markdown: String,
}

/// Entries of a component's local changelog in `(since, until]`, newest first.
pub fn show_range(component_id: &str, since: &str, until: Option<&str>) -> Result<ShowRangeOutput> {
    let component = component::resolve_effective(Some(component_id), None, None)?;
    let changelog_path = resolve_changelog_path(&component)?;
    let content = local_files::read_file(
        &changelog_path,
        &format!("read changelog at {}", changelog_path.display()),
    )?;
    let entries = entries_in_range(&content, Some(since), until)?;
    Ok(ShowRangeOutput {
        component_id: component_id.to_string(),
        changelog_path: changelog_path.to_string_lossy().to_string(),
        since: since.to_string(),
        until: until.map(str::to_string),
        markdown: render_entries_markdown(&entries),
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy_test_support::git;

    const V1: &str = "# Changelog\n\n## [1.0.0] - 2026-01-01\n### Added\n- first\n";
    const V2: &str = "# Changelog\n\n## [1.2.0] - 2026-01-03\n### Fixed\n- third\n\n## [1.1.0] - 2026-01-02\n### Added\n- second\n\n## [1.0.0] - 2026-01-01\n### Added\n- first\n";

    fn local_component(path: &Path) -> Component {
        Component {
            id: "fixture".to_string(),
            local_path: path.to_string_lossy().to_string(),
            changelog_target: Some("docs/CHANGELOG.md".to_string()),
            ..Component::default()
        }
    }

    #[test]
    fn deployed_changes_are_read_at_the_deployed_tag_not_the_working_tree() {
        let repo = git::repo();
        git::commit_file(repo.path(), "docs/CHANGELOG.md", V2, "release 1.2.0");
        git::run(repo.path(), &["tag", "v1.2.0"]);
        // Working tree has moved on past the deployed tag.
        git::commit_file(
            repo.path(),
            "docs/CHANGELOG.md",
            &V2.replace("# Changelog\n\n", "# Changelog\n\n## [1.3.0]\n- later\n\n"),
            "release 1.3.0",
        );
        let component = local_component(repo.path());

        let result = deployment_changes(
            &component,
            Some("1.0.0"),
            Some("1.2.0"),
            Some("v1.2.0"),
            None,
        );
        assert_eq!(result.warning, None);
        let texts: Vec<_> = result.changes.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, vec!["third", "second"]);
    }

    #[test]
    fn fresh_install_and_non_forward_deploys_report_no_changes_without_warning() {
        let repo = git::repo();
        git::commit_file(repo.path(), "docs/CHANGELOG.md", V1, "release 1.0.0");
        let component = local_component(repo.path());

        assert_eq!(
            deployment_changes(&component, None, Some("1.0.0"), None, None),
            DeploymentChanges::default()
        );
        assert_eq!(
            deployment_changes(&component, Some("1.0.0"), Some("1.0.0"), None, None),
            DeploymentChanges::default()
        );
    }

    #[test]
    fn missing_changelog_yields_empty_changes_and_a_warning() {
        let repo = git::repo();
        git::commit_file(repo.path(), "README.md", "fixture\n", "initial");
        git::run(repo.path(), &["tag", "v1.1.0"]);
        let component = local_component(repo.path());

        let result = deployment_changes(
            &component,
            Some("1.0.0"),
            Some("1.1.0"),
            Some("v1.1.0"),
            None,
        );
        assert!(result.changes.is_empty());
        let warning = result.warning.expect("warning");
        assert!(
            warning.contains("no changelog found at v1.1.0"),
            "{warning}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn checkout_less_component_reads_changelog_from_github_at_the_release_tag() {
        let _lock = homeboy_core::test_support::env_lock();
        let bin = tempfile::tempdir().expect("bin dir");
        homeboy_test_support::write_executable(
            &bin.path().join("gh"),
            "#!/bin/sh\nexit 1\n",
            0o755,
        )
        .expect("fake gh");
        let body = V2.replace('\n', "\\n");
        homeboy_test_support::write_executable(
            &bin.path().join("curl"),
            &format!(
                "#!/bin/sh\nfor arg in \"$@\"; do last=\"$arg\"; done\ncase \"$last\" in\n  \
                 https://api.github.com/repos/acme/widget/contents/CHANGELOG.md?ref=widget-v1.2.0|https://api.github.com/repos/acme/widget/contents/CHANGELOG.md?ref=refs%2Ftags%2Fwidget-v1.2.0) printf '{body}\\n200' ;;\n  \
                 *) printf '\\n404' ;;\nesac\n"
            ),
            0o755,
        )
        .expect("fake curl");
        let mut path = bin.path().as_os_str().to_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let _path = homeboy_core::test_support::EnvVarGuard::set("PATH", path);

        let component = Component {
            id: "widget".to_string(),
            local_path: "/tmp/homeboy-20468-no-checkout".to_string(),
            remote_url: Some("https://github.com/acme/widget".to_string()),
            ..Component::default()
        };
        assert!(!component.has_local_checkout());

        let result = deployment_changes(
            &component,
            Some("1.0.0"),
            Some("1.2.0"),
            Some("widget-v1.2.0"),
            None,
        );
        assert_eq!(result.warning, None);
        let texts: Vec<_> = result.changes.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, vec!["third", "second"]);

        let unknown_tag = deployment_changes(
            &component,
            Some("1.0.0"),
            Some("1.2.0"),
            Some("v9.9.9"),
            None,
        );
        assert!(unknown_tag.changes.is_empty());
        assert!(unknown_tag.warning.is_some());

        let entries = dependency_changes_at_tag(
            "https://github.com/acme/widget.git",
            "widget-v1.2.0",
            &GithubConfig::default(),
            "1.0.0",
            "1.2.0",
        )
        .expect("dependency range reads from the GitHub tag without a checkout");
        assert_eq!(entries, result.changes);
    }
}
