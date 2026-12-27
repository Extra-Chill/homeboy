use crate::release::changelog;
use crate::release::scope::ReleaseScope;
use crate::release::version::ComponentVersionInfo;
use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_core::git::UncommittedChanges;
use homeboy_core::paths::canonical_or_normalized_local_path;
use std::collections::HashMap;
use std::path::Path;

use super::types::ReleaseOptions;

/// Apply release working-tree policy after changelog/version planning has resolved
/// the exact generated files that may be dirty.
pub(super) fn validate_release_worktree(
    component: &Component,
    options: &ReleaseOptions,
    version_info: &ComponentVersionInfo,
    release_notes_tag: Option<&str>,
) -> Result<Option<serde_json::Value>> {
    if options.pipeline.head && options.pipeline.from_artifacts.is_some() {
        return Ok(None);
    }

    let mut uncommitted = homeboy_core::git::get_uncommitted_changes(&component.local_path)?;
    if !uncommitted.has_changes {
        return Ok(None);
    }
    drop_release_owned_notes(&mut uncommitted, component, release_notes_tag)?;

    let changelog_path = changelog::resolve_changelog_path(component)?;
    let version_targets: Vec<String> = version_info
        .targets
        .iter()
        .map(|t| t.full_path.clone())
        .collect();

    let allowed = get_release_allowed_files(
        &changelog_path,
        &version_targets,
        Path::new(&component.local_path),
    );
    let build_artifacts = declared_build_artifact_paths(component);
    let unexpected = get_unexpected_uncommitted_files(&uncommitted, &allowed, &build_artifacts);

    if !unexpected.is_empty() {
        return Ok(Some(serde_json::json!({
            "files": unexpected,
            "hint": "Commit changes or stash before release"
        })));
    }

    if !options.dry_run {
        // Only changelog/version files are uncommitted; stage them so the
        // release commit includes generated release metadata.
        homeboy_core::log_status!(
            "release",
            "Auto-staging changelog/version files for release commit"
        );
        let all_files: Vec<&String> = uncommitted
            .staged
            .iter()
            .chain(uncommitted.unstaged.iter())
            .collect();
        for file in all_files {
            let full_path = std::path::Path::new(&component.local_path).join(file);
            let _ = homeboy_core::git::run_git(
                Path::new(&component.local_path),
                &["add", &full_path.to_string_lossy()],
                "stage allowed release change",
            );
        }
    }

    Ok(None)
}

/// Stage 0 fail-fast: refuse to run release work when the working tree has
/// unexplained dirty files before lint/test/build can drown out the real error.
pub(super) fn validate_working_tree_fail_fast(
    component: &Component,
    release_notes_tag: Option<&str>,
) -> Result<()> {
    let mut uncommitted = homeboy_core::git::get_uncommitted_changes(&component.local_path)?;
    if !uncommitted.has_changes {
        return Ok(());
    }
    drop_release_owned_notes(&mut uncommitted, component, release_notes_tag)?;

    let all_files: Vec<String> = uncommitted
        .staged
        .iter()
        .chain(uncommitted.unstaged.iter())
        .chain(uncommitted.untracked.iter())
        .cloned()
        .collect();

    let build_artifacts = declared_build_artifact_paths(component);
    let mut unexpected = filter_homeboy_managed_and_declared_artifacts(all_files, &build_artifacts);
    // A changelog homeboy bootstrapped for this release is release-owned content,
    // not operator drift. Excuse the declared changelog target (and the parent
    // directory git collapses a wholly-untracked scaffold into) so the release
    // cannot abort on a file it just wrote itself (#9964).
    let bootstrapped = bootstrapped_changelog_paths(component);
    unexpected.retain(|file| {
        !bootstrapped
            .iter()
            .any(|allowed| paths_match(file, allowed))
    });
    if unexpected.is_empty() {
        return Ok(());
    }

    // Every failure surface (step error, release summary, failure cause) renders
    // the message, so the file names belong there rather than in a hint.
    Err(Error::validation_invalid_argument(
        "working_tree",
        format!(
            "Uncommitted changes detected — refusing to release. Unexpected dirty files ({}): {}{}",
            unexpected.len(),
            unexpected
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if unexpected.len() > 10 { ", …" } else { "" }
        ),
        None,
        Some(vec![
            "Commit, stash, or discard changes before releasing".to_string()
        ]),
    ))
}

/// Remove the release notes Homeboy persisted for any component in this
/// repository from the untracked entries. Staged and unstaged entries are left
/// alone, so a tracked notes file still blocks.
///
/// Git reports entries relative to the repository root and collapses a wholly
/// untracked directory into `dir/`. A collapsed directory that holds notes is
/// replaced by whatever else is in it.
fn drop_release_owned_notes(
    uncommitted: &mut UncommittedChanges,
    component: &Component,
    release_notes_tag: Option<&str>,
) -> Result<()> {
    if uncommitted.untracked.is_empty() {
        return Ok(());
    }
    let git_root = homeboy_core::git::get_git_root(&component.local_path)?;
    let notes = PersistedNotes::load(&git_root, component, release_notes_tag)?;

    let mut remaining = Vec::new();
    for entry in std::mem::take(&mut uncommitted.untracked) {
        let files = if entry.ends_with('/') {
            untracked_files_under(&git_root, &entry)?
        } else {
            vec![entry.clone()]
        };
        let total = files.len();
        let other: Vec<String> = files
            .into_iter()
            .filter(|file| !notes.contains(file))
            .collect();
        if other.len() == total {
            remaining.push(entry);
        } else {
            remaining.extend(other);
        }
    }
    uncommitted.untracked = remaining;
    Ok(())
}

fn untracked_files_under(git_root: &str, directory: &str) -> Result<Vec<String>> {
    let output = homeboy_core::git::run_git_output(
        Path::new(git_root),
        &[
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            directory,
        ],
        "list untracked release files",
    )?;
    if !output.status.success() {
        return Err(Error::git_command_failed(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output
        .stdout
        .split(|byte| *byte == b'\0')
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).to_string())
        .collect())
}

/// Recognizes the release-notes files Homeboy persists in one repository.
struct PersistedNotes<'a> {
    git_root: &'a str,
    component: &'a Component,
    /// Repository-relative root of `component`; empty at the repository root.
    component_root: String,
    /// Notes path of the tag being finalized, which may not exist locally yet.
    current_notes_path: Option<String>,
    /// Existing tags by the component-relative notes path each one reserves.
    tags_by_notes_path: HashMap<String, Vec<String>>,
}

impl<'a> PersistedNotes<'a> {
    fn load(
        git_root: &'a str,
        component: &'a Component,
        release_notes_tag: Option<&str>,
    ) -> Result<Self> {
        let tags = homeboy_core::git::run_git_trimmed(
            Path::new(git_root),
            &["for-each-ref", "--format=%(refname:strip=2)", "refs/tags"],
        )?;
        let mut tags_by_notes_path: HashMap<String, Vec<String>> = HashMap::new();
        for tag in tags.lines() {
            tags_by_notes_path
                .entry(super::executor::github_release_notes_path(tag))
                .or_default()
                .push(tag.to_string());
        }
        Ok(Self {
            git_root,
            component,
            component_root: homeboy_core::git::component_path_prefix_in(
                git_root,
                &component.local_path,
            )
            .unwrap_or_default(),
            current_notes_path: release_notes_tag.map(super::executor::github_release_notes_path),
            tags_by_notes_path,
        })
    }

    /// Whether `file` is a regular file at the notes path of a component root
    /// and one of that component's own release tags.
    fn contains(&self, file: &str) -> bool {
        // Each split is a candidate `<component root>/<notes path>`.
        let is_notes_path = std::iter::once(("", file))
            .chain(
                file.match_indices('/')
                    .map(|(index, _)| (&file[..index], &file[index + 1..])),
            )
            .any(|(root, notes_path)| self.is_component_notes(root, notes_path));
        is_notes_path
            && std::fs::symlink_metadata(Path::new(self.git_root).join(file))
                .is_ok_and(|metadata| metadata.file_type().is_file())
    }

    fn is_component_notes(&self, root: &str, notes_path: &str) -> bool {
        let is_current_component = root == self.component_root;
        if is_current_component && self.current_notes_path.as_deref() == Some(notes_path) {
            return true;
        }
        let Some(tags) = self.tags_by_notes_path.get(notes_path) else {
            return false;
        };
        let owner = if is_current_component {
            Some(self.component.clone())
        } else {
            homeboy_core::component::try_discover_from_portable(
                &Path::new(self.git_root).join(root),
            )
            .ok()
            .flatten()
        };
        let Some(scope) = owner.and_then(|owner| ReleaseScope::resolve(&owner, &owner.id).ok())
        else {
            return false;
        };
        let tag_namespace = scope.tag_name("");
        tags.iter().any(|tag| {
            tag.strip_prefix(&tag_namespace)
                .is_some_and(|version| semver::Version::parse(version).is_ok())
        })
    }
}

/// Paths a first-release changelog bootstrap can legitimately make dirty.
///
/// Returns the declared changelog target plus every ancestor directory between
/// it and the component root. `git status --untracked-files=normal` collapses a
/// wholly-untracked directory into a single `docs/` entry rather than naming
/// `docs/CHANGELOG.md`, so matching only the file path would never fire.
fn bootstrapped_changelog_paths(component: &Component) -> Vec<String> {
    let Some(target) = component.changelog_target.as_deref() else {
        return Vec::new();
    };
    let target = target.trim().trim_start_matches("./").trim_matches('/');
    if target.is_empty() {
        return Vec::new();
    }

    let mut paths = vec![target.to_string()];
    let mut parent = Path::new(target).parent();
    while let Some(dir) = parent {
        match dir.to_str() {
            Some(dir) if !dir.is_empty() => {
                paths.push(format!("{dir}/"));
                paths.push(dir.to_string());
            }
            _ => break,
        }
        parent = dir.parent();
    }
    paths
}

const HOMEBOY_MANAGED_PREFIXES: &[&str] = &[
    ".homeboy-build/",
    ".homeboy-build",
    ".homeboy-bin/",
    ".homeboy-bin",
];

fn is_homeboy_managed_path(rel_path: &str) -> bool {
    HOMEBOY_MANAGED_PREFIXES
        .iter()
        .any(|prefix| rel_path == *prefix || rel_path.starts_with(prefix))
}

pub(super) fn filter_homeboy_managed(files: Vec<String>) -> Vec<String> {
    files
        .into_iter()
        .filter(|f| !is_homeboy_managed_path(f))
        .collect()
}

fn filter_homeboy_managed_and_declared_artifacts(
    files: Vec<String>,
    declared_artifacts: &[String],
) -> Vec<String> {
    files
        .into_iter()
        .filter(|f| !is_homeboy_managed_path(f))
        .filter(|f| {
            !declared_artifacts
                .iter()
                .any(|artifact| paths_match(f, artifact))
        })
        .collect()
}

pub(super) fn get_release_allowed_files(
    changelog_path: &std::path::Path,
    version_targets: &[String],
    repo_root: &std::path::Path,
) -> Vec<String> {
    let mut allowed = Vec::new();

    if let Ok(relative) = changelog_path.strip_prefix(repo_root) {
        allowed.push(relative.to_string_lossy().to_string());
    }

    for target in version_targets {
        if let Ok(relative) = std::path::Path::new(target).strip_prefix(repo_root) {
            let relative = relative.to_string_lossy().to_string();
            allowed.push(relative.clone());
            allowed.extend(derived_release_lockfiles(&relative));
        }
    }

    allowed.sort();
    allowed.dedup();
    allowed
}

pub(super) fn derived_release_lockfiles(version_target: &str) -> Vec<String> {
    let path = std::path::Path::new(version_target);
    let parent = path
        .parent()
        .and_then(|parent| parent.to_str())
        .unwrap_or("");
    let prefix = if parent.is_empty() {
        String::new()
    } else {
        format!("{parent}/")
    };

    match path.file_name().and_then(|file| file.to_str()) {
        Some("Cargo.toml") => vec![format!("{prefix}Cargo.lock")],
        Some("package.json") => vec![
            format!("{prefix}package-lock.json"),
            format!("{prefix}pnpm-lock.yaml"),
            format!("{prefix}yarn.lock"),
        ],
        Some("composer.json") => vec![format!("{prefix}composer.lock")],
        _ => Vec::new(),
    }
}

fn get_unexpected_uncommitted_files(
    uncommitted: &UncommittedChanges,
    allowed: &[String],
    declared_artifacts: &[String],
) -> Vec<String> {
    let all_uncommitted: Vec<&String> = uncommitted
        .staged
        .iter()
        .chain(uncommitted.unstaged.iter())
        .chain(uncommitted.untracked.iter())
        .collect();

    all_uncommitted
        .into_iter()
        .filter(|f| !is_homeboy_managed_path(f))
        .filter(|f| {
            !allowed
                .iter()
                .any(|a| uncommitted_entry_matches_allowed(f, a))
        })
        .filter(|f| {
            !declared_artifacts
                .iter()
                .any(|artifact| paths_match(f, artifact))
        })
        .cloned()
        .collect()
}

/// Whether an uncommitted git entry corresponds to a release-allowed path.
///
/// Git collapses a wholly-untracked directory into a single entry with a
/// trailing slash (e.g. `plugins/foo/docs/`) instead of listing the files under
/// it. When the release bootstraps a changelog into a brand-new directory, the
/// allowed path is the file (`.../docs/CHANGELOG.md`) but the uncommitted entry
/// is the directory — the old `ends_with` match missed that and aborted every
/// component's first release (#9964). Treat a directory entry as matching when
/// an allowed path lives under it.
fn uncommitted_entry_matches_allowed(entry: &str, allowed: &str) -> bool {
    if entry.ends_with(allowed) || allowed.ends_with(entry) {
        return true;
    }
    // A wholly-untracked directory entry (trailing slash) matches when an allowed
    // path lives under it. Both are repo-root-relative, so `starts_with` is the
    // primary check; `/{entry}` also matches when `allowed` is rooted deeper than
    // the reported entry (the directory appears as an interior path component).
    entry.ends_with('/') && (allowed.starts_with(entry) || allowed.contains(&format!("/{entry}")))
}

fn paths_match(file: &str, allowed: &str) -> bool {
    file == allowed || file.ends_with(allowed) || allowed.ends_with(file)
}

fn declared_build_artifact_paths(component: &Component) -> Vec<String> {
    let status_root = Path::new(&component.local_path);
    let scan_root = homeboy_core::component::resolution::detect_git_root(status_root)
        .unwrap_or_else(|| status_root.to_path_buf());
    let mut artifacts = Vec::new();
    collect_declared_build_artifact_paths(&scan_root, status_root, &mut artifacts);
    artifacts.sort();
    artifacts.dedup();
    artifacts
}

fn collect_declared_build_artifact_paths(
    dir: &Path,
    status_root: &Path,
    artifacts: &mut Vec<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let config_path = dir.join("homeboy.json");
    if let Some(artifact) = read_declared_build_artifact(&config_path) {
        let artifact_path = Path::new(&artifact);
        let absolute = if artifact_path.is_absolute() {
            artifact_path.to_path_buf()
        } else {
            dir.join(artifact_path)
        };
        if let Some(relative) = relative_path_string(&absolute, status_root) {
            artifacts.push(relative);
        }
    }

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || should_skip_artifact_scan_dir(&path) {
            continue;
        }
        collect_declared_build_artifact_paths(&path, status_root, artifacts);
    }
}

fn read_declared_build_artifact(config_path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(config_path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&content).ok()?;
    json.get("build_artifact")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn relative_path_string(path: &Path, root: &Path) -> Option<String> {
    let path = canonical_or_normalized_local_path(path);
    let root = canonical_or_normalized_local_path(root);
    path.strip_prefix(&root)
        .ok()
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .filter(|relative| !relative.is_empty())
}

fn should_skip_artifact_scan_dir(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(".git" | "target" | "node_modules" | "vendor")
    )
}

#[cfg(test)]
mod tests {
    use super::{
        declared_build_artifact_paths, filter_homeboy_managed, get_release_allowed_files,
        get_unexpected_uncommitted_files, is_homeboy_managed_path, validate_release_worktree,
        validate_working_tree_fail_fast,
    };
    use crate::release::types::ReleaseOptions;
    use crate::release::version::{ComponentVersionInfo, VersionTargetInfo};
    use homeboy_core::component::Component;
    use homeboy_core::git::UncommittedChanges;

    use homeboy_test_support::git::run as run_git;

    use homeboy_test_support::git::repo as git_repo;

    fn git_component(dir: &std::path::Path) -> Component {
        Component {
            id: "fixture".to_string(),
            local_path: dir.to_string_lossy().to_string(),
            changelog_target: Some("CHANGELOG.md".to_string()),
            ..Default::default()
        }
    }

    fn write_file(root: &std::path::Path, path: &str, content: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn version_info(dir: &std::path::Path) -> ComponentVersionInfo {
        ComponentVersionInfo {
            version: "1.0.0".to_string(),
            targets: vec![VersionTargetInfo {
                file: "manifest.toml".to_string(),
                pattern: "version".to_string(),
                full_path: dir.join("manifest.toml").to_string_lossy().to_string(),
                match_count: 1,
                warning: None,
            }],
        }
    }

    fn uncommitted(staged: &[&str], unstaged: &[&str], untracked: &[&str]) -> UncommittedChanges {
        UncommittedChanges {
            has_changes: !staged.is_empty() || !unstaged.is_empty() || !untracked.is_empty(),
            staged: staged.iter().map(|s| s.to_string()).collect(),
            unstaged: unstaged.iter().map(|s| s.to_string()).collect(),
            untracked: untracked.iter().map(|s| s.to_string()).collect(),
            hint: None,
        }
    }

    #[test]
    fn unexpected_files_exclude_allowed_declared_and_homeboy_managed_paths() {
        // (staged, unstaged, untracked, allowed, declared artifacts, expected unexpected)
        const CHANGELOG: &str = "plugins/foo/docs/CHANGELOG.md";
        let cases: Vec<(&[&str], &[&str], &[&str], &[&str], &[&str], &[&str])> = vec![
            // #9964: bootstrapping a changelog into a new directory makes git
            // report the untracked directory, which the allowed path must cover.
            (&[], &[], &["plugins/foo/docs/"], &[CHANGELOG], &[], &[]),
            // A directory that does not contain an allowed path stays flagged.
            (
                &[],
                &[],
                &["plugins/foo/src/"],
                &[CHANGELOG],
                &[],
                &["plugins/foo/src/"],
            ),
            (&[], &[CHANGELOG], &[], &[CHANGELOG], &[], &[]),
            // Homeboy-managed scratch never trips the gate, user changes still do.
            (
                &[],
                &[],
                &[".homeboy-build/sample-plugin-0.70.1.zip"],
                &[],
                &[],
                &[],
            ),
            (
                &["src/lib.rs"],
                &[],
                &[".homeboy-build/foo"],
                &[],
                &[],
                &["src/lib.rs"],
            ),
            (
                &[],
                &[],
                &["plugins/a/build/a.zip", "src/lib.rs"],
                &[],
                &["plugins/a/build/a.zip"],
                &["src/lib.rs"],
            ),
            (
                &["docs/changelog.md", "manifest.toml"],
                &[],
                &[".homeboy-build/foo"],
                &["docs/changelog.md", "manifest.toml"],
                &[],
                &[],
            ),
        ];

        for (staged, unstaged, untracked, allowed, declared, expected) in cases {
            let changes = uncommitted(staged, unstaged, untracked);
            let allowed: Vec<String> = allowed.iter().map(|path| path.to_string()).collect();
            let declared: Vec<String> = declared.iter().map(|path| path.to_string()).collect();
            assert_eq!(
                get_unexpected_uncommitted_files(&changes, &allowed, &declared),
                expected,
                "{staged:?} {unstaged:?} {untracked:?}"
            );
        }
    }

    #[test]
    fn test_validate_release_worktree() {
        let temp = git_repo();
        let dir = temp.path();
        std::fs::write(dir.join("CHANGELOG.md"), "# Changelog\n").unwrap();
        std::fs::write(dir.join("manifest.toml"), "version = \"1.0.0\"\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "chore: initial"]);
        std::fs::write(dir.join("src.rs"), "unexpected\n").unwrap();

        let details = validate_release_worktree(
            &git_component(dir),
            &ReleaseOptions::default(),
            &version_info(dir),
            None,
        )
        .expect("worktree policy should inspect changes")
        .expect("unexpected user file should be reported");

        let files = details
            .get("files")
            .and_then(|value| value.as_array())
            .expect("details should include dirty files");
        assert_eq!(files[0].as_str(), Some("src.rs"));
    }

    #[test]
    fn head_release_artifacts_skip_release_worktree_validation() {
        let temp = git_repo();
        let dir = temp.path();
        std::fs::write(dir.join("CHANGELOG.md"), "# Changelog\n").unwrap();
        std::fs::write(dir.join("manifest.toml"), "version = \"1.0.0\"\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "chore: initial"]);
        std::fs::create_dir(dir.join("artifacts")).unwrap();
        std::fs::write(dir.join("artifacts/release.zip"), "fixture\n").unwrap();

        let details = validate_release_worktree(
            &git_component(dir),
            &ReleaseOptions {
                pipeline: crate::release::types::ReleasePipelineOptions {
                    head: true,
                    from_artifacts: Some("artifacts".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            &version_info(dir),
            None,
        )
        .expect("head artifact releases should allow artifact directories");

        assert!(details.is_none());
    }

    /// Regression for #9964: the gate must not abort on the changelog scaffold
    /// homeboy itself wrote moments earlier. Git collapses a wholly untracked new
    /// directory into a single `docs/` entry, so the allowlist has to cover the
    /// parent directory form and not just `docs/CHANGELOG.md`.
    /// Regression for #9964: the gate must not abort on the changelog scaffold
    /// homeboy itself wrote moments earlier. Git collapses a wholly untracked new
    /// directory into a single `docs/` entry, so the allowlist has to cover the
    /// parent directory form — while unrelated dirty files still fail closed.
    #[test]
    fn working_tree_gate_allows_bootstrapped_changelog_but_fails_fast_on_drift() {
        let temp = git_repo();
        let dir = temp.path();
        std::fs::write(dir.join("README.md"), "initial\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "chore: initial"]);

        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/CHANGELOG.md"), "# Changelog\n").unwrap();

        let mut component = git_component(dir);
        component.changelog_target = Some("docs/CHANGELOG.md".to_string());

        validate_working_tree_fail_fast(&component, None)
            .expect("a bootstrapped changelog must not abort the release that created it");

        std::fs::write(dir.join("src.rs"), "unexpected\n").unwrap();
        let err = validate_working_tree_fail_fast(&component, None)
            .expect_err("unrelated dirty files must still fail fast");
        assert_eq!(err.code.as_str(), "validation.invalid_argument");
        assert!(err.message.contains("Uncommitted changes detected"));
        assert!(err.details.to_string().contains("src.rs"));
    }

    /// The changelog allowlist must stay narrow: unrelated files inside the same
    /// directory are still operator drift and must fail closed.
    #[test]
    fn head_recovery_allows_only_its_untracked_persisted_release_notes() {
        let temp = git_repo();
        let dir = temp.path();
        std::fs::write(dir.join("README.md"), "initial\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "chore: initial"]);
        std::fs::create_dir(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/v1.2.3-release-notes.md"), "notes\n").unwrap();

        validate_working_tree_fail_fast(&git_component(dir), Some("v1.2.3"))
            .expect("head recovery should allow the exact persisted release notes file");

        std::fs::write(dir.join("build/other-release-notes.md"), "other\n").unwrap();
        let err = validate_working_tree_fail_fast(&git_component(dir), Some("v1.2.3"))
            .expect_err("other build files must remain blocked");
        assert!(err
            .message
            .contains("Unexpected dirty files (1): build/other-release-notes.md"));
    }

    /// Components of one repository are released one after another in a shared
    /// checkout, so notes persisted for one must not block the next.
    #[test]
    fn working_tree_gate_allows_only_notes_persisted_for_a_component_in_the_repository() {
        // (untracked files, files named by the refusal; empty when allowed)
        let cases: &[(&[&str], &[&str])] = &[
            // `beta/build/` is wholly untracked, `gamma/build/` is not.
            (&["packages/beta/build/beta-v2.0.0-release-notes.md"], &[]),
            (&["packages/gamma/build/gamma-v3.0.0-release-notes.md"], &[]),
            // The component being released, for this release and an earlier one.
            (
                &[
                    "packages/alpha/build/alpha-v1.1.0-release-notes.md",
                    "packages/alpha/build/alpha-v1.0.0-release-notes.md",
                ],
                &[],
            ),
            (&["build/v4.0.0-release-notes.md"], &[]),
            (
                &[
                    "packages/beta/build/beta-v2.0.0-release-notes.md",
                    "packages/beta/build/notes.md",
                ],
                &["packages/beta/build/notes.md"],
            ),
            (
                &[
                    "packages/gamma/build/gamma-v3.0.0-release-notes.md",
                    "packages/gamma/build/notes.md",
                ],
                &["packages/gamma/build/notes.md"],
            ),
            // A tag that does not exist, another component's tag, a nested
            // copy, and a directory that is not a component.
            (
                &["packages/gamma/build/gamma-v9.9.9-release-notes.md"],
                &["packages/gamma/build/gamma-v9.9.9-release-notes.md"],
            ),
            (
                &["packages/gamma/build/beta-v2.0.0-release-notes.md"],
                &["packages/gamma/build/beta-v2.0.0-release-notes.md"],
            ),
            (
                &["packages/gamma/build/build/gamma-v3.0.0-release-notes.md"],
                &["packages/gamma/build/build/"],
            ),
            (
                &["packages/build/beta-v2.0.0-release-notes.md"],
                &["packages/build/"],
            ),
        ];

        for (untracked, blocked) in cases {
            let temp = git_repo();
            let dir = temp.path();
            write_file(dir, "homeboy.json", r#"{"id":"root"}"#);
            for id in ["alpha", "beta", "gamma"] {
                write_file(
                    dir,
                    &format!("packages/{id}/homeboy.json"),
                    &format!(r#"{{"id":"{id}"}}"#),
                );
            }
            write_file(dir, "packages/gamma/build/tracked.txt", "tracked\n");
            run_git(dir, &["add", "."]);
            run_git(dir, &["commit", "-q", "-m", "chore: initial"]);
            for tag in ["alpha-v1.0.0", "beta-v2.0.0", "gamma-v3.0.0", "v4.0.0"] {
                run_git(dir, &["tag", tag]);
            }
            for path in *untracked {
                write_file(dir, path, "notes\n");
            }
            let component = Component {
                id: "alpha".to_string(),
                local_path: dir.join("packages/alpha").to_string_lossy().to_string(),
                ..Default::default()
            };

            let result = validate_working_tree_fail_fast(&component, Some("alpha-v1.1.0"));
            if blocked.is_empty() {
                result.unwrap_or_else(|err| panic!("{untracked:?}: {}", err.message));
                continue;
            }
            let message = result.expect_err("unrelated files must block").message;
            let expected = format!(
                "Unexpected dirty files ({}): {}",
                blocked.len(),
                blocked.join(", ")
            );
            assert!(message.ends_with(&expected), "{untracked:?}: {message}");
        }
    }

    #[test]
    fn head_recovery_blocks_tracked_persisted_release_notes_modifications() {
        let temp = git_repo();
        let dir = temp.path();
        std::fs::create_dir(dir.join("build")).unwrap();
        std::fs::write(dir.join("build/v1.2.3-release-notes.md"), "initial\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "chore: initial"]);
        std::fs::write(dir.join("build/v1.2.3-release-notes.md"), "modified\n").unwrap();

        let err = validate_working_tree_fail_fast(&git_component(dir), Some("v1.2.3"))
            .expect_err("tracked release notes modifications must remain blocked");
        assert!(err
            .details
            .to_string()
            .contains("build/v1.2.3-release-notes.md"));

        // Removed from the index but still on disk: Git reports the same path
        // as both a staged deletion and an untracked file.
        run_git(
            dir,
            &[
                "rm",
                "-q",
                "--cached",
                "-f",
                "build/v1.2.3-release-notes.md",
            ],
        );
        validate_working_tree_fail_fast(&git_component(dir), Some("v1.2.3"))
            .expect_err("a staged deletion of tracked release notes must remain blocked");
    }

    #[cfg(unix)]
    #[test]
    fn head_recovery_blocks_an_untracked_release_notes_symlink() {
        let temp = git_repo();
        let dir = temp.path();
        std::fs::write(dir.join("README.md"), "initial\n").unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", "chore: initial"]);
        std::fs::create_dir(dir.join("build")).unwrap();
        std::os::unix::fs::symlink(
            dir.join("README.md"),
            dir.join("build/v1.2.3-release-notes.md"),
        )
        .unwrap();

        validate_working_tree_fail_fast(&git_component(dir), Some("v1.2.3"))
            .expect_err("a symlink must not be accepted as Homeboy-generated release notes");
    }

    #[test]
    fn homeboy_managed_paths_are_only_top_level_build_and_bin_dirs() {
        for path in [
            ".homeboy-build/artifact.zip",
            ".homeboy-build/",
            ".homeboy-build",
            ".homeboy-bin/homeboy",
            ".homeboy-bin",
        ] {
            assert!(is_homeboy_managed_path(path), "{path}");
        }
        // Homeboy keeps no state in the checkout, so `.homeboy` is user drift.
        for path in [
            ".homeboy/cache",
            ".homeboy",
            "src/main.rs",
            "docs/changelog.md",
            "homeboy.json",
            ".gitignore",
            "src/.homeboy-build/foo",
        ] {
            assert!(!is_homeboy_managed_path(path), "{path}");
        }

        let files = vec![
            ".homeboy-build/artifact.zip".to_string(),
            "src/main.rs".to_string(),
            ".homeboy-bin/homeboy".to_string(),
            "manifest.toml".to_string(),
        ];
        assert_eq!(
            filter_homeboy_managed(files),
            vec!["src/main.rs", "manifest.toml"]
        );
    }

    #[test]
    fn declared_build_artifacts_include_sibling_component_configs() {
        let temp = git_repo();
        let dir = temp.path();
        std::fs::write(dir.join("homeboy.json"), r#"{"id":"root"}"#).unwrap();
        std::fs::create_dir_all(dir.join("plugins/a")).unwrap();
        std::fs::write(
            dir.join("plugins/a/homeboy.json"),
            r#"{"id":"a","build_artifact":"build/a.zip"}"#,
        )
        .unwrap();

        let artifacts = declared_build_artifact_paths(&git_component(dir));

        assert_eq!(artifacts, vec!["plugins/a/build/a.zip"]);
    }

    #[test]
    fn release_allowed_files_are_declared_targets_plus_derived_lockfiles() {
        let temp_dir = tempfile::tempdir().unwrap();
        let repo_root = temp_dir.path();
        let changelog = repo_root.join("docs/changelog.md");
        let manifest = repo_root.join("manifest.toml");

        let allowed = get_release_allowed_files(
            &changelog,
            &[manifest.to_string_lossy().to_string()],
            repo_root,
        );
        assert_eq!(allowed, vec!["docs/changelog.md", "manifest.toml"]);

        let cargo = repo_root.join("Cargo.toml");
        let package = repo_root.join("packages/app/package.json");
        let composer = repo_root.join("plugin/composer.json");

        let allowed = get_release_allowed_files(
            &changelog,
            &[
                cargo.to_string_lossy().to_string(),
                package.to_string_lossy().to_string(),
                composer.to_string_lossy().to_string(),
            ],
            repo_root,
        );

        for expected in [
            "Cargo.lock",
            "Cargo.toml",
            "docs/changelog.md",
            "packages/app/package-lock.json",
            "packages/app/package.json",
            "packages/app/pnpm-lock.yaml",
            "packages/app/yarn.lock",
            "plugin/composer.json",
            "plugin/composer.lock",
        ] {
            assert!(
                allowed.contains(&expected.to_string()),
                "allowed release files should include {expected}, got {allowed:?}"
            );
        }
    }
}
