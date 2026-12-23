use crate::release::changelog;
use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_core::git;

use super::executor::GhReleaseLookup;
use super::planning_semver::resolve_tag_and_commits;
use super::scope::ReleaseScope;
use super::types::{ReleaseChangelogPlan, ReleaseOptions};

pub(super) fn build_changelog_plan(
    component: &Component,
    options: &ReleaseOptions,
    entries: std::collections::HashMap<String, Vec<String>>,
) -> Result<ReleaseChangelogPlan> {
    let path = changelog::resolve_changelog_path(component)?;
    let entry_count = entries.values().map(Vec::len).sum();

    Ok(ReleaseChangelogPlan {
        policy: "generated".to_string(),
        path: path.to_string_lossy().to_string(),
        dry_run: options.dry_run,
        entries,
        entry_count,
    })
}

/// Refuse to bump past a release commit that still needs its initial tag.
pub(super) fn guard_prepared_untagged_release(
    component: &Component,
    component_id: &str,
    scope: &ReleaseScope,
    version: &str,
) -> Result<()> {
    if component.changelog_target.is_none() {
        return Ok(());
    }

    let tag = scope.tag_name(version);
    if git::tag_exists_locally(&scope.git_root, &tag)? {
        return Ok(());
    }

    let message = git::execute_git_for_release(&scope.git_root, &["log", "-1", "--format=%B"])?;
    if !message.status.success()
        || !git::matches_release_message(
            &String::from_utf8_lossy(&message.stdout),
            Some(version),
            scope.tag_prefix(),
        )
    {
        return Ok(());
    }

    let changelog_path = changelog::resolve_changelog_path(component)?;
    let Ok(relative_path) = changelog_path.strip_prefix(&scope.git_root) else {
        return Ok(());
    };
    let object = format!("HEAD:{}", relative_path.display());
    let content = git::execute_git_for_release(&scope.git_root, &["show", &object])?;
    if !content.status.success()
        || changelog::get_latest_finalized_version(&String::from_utf8_lossy(&content.stdout))
            .as_deref()
            != Some(version)
    {
        return Ok(());
    }

    // Unlike the best-effort remote tag query, a failed probe is not evidence
    // that the tag is absent. Still diagnose the prepared commit in that case.
    let remote = git::resolve_default_remote(std::path::Path::new(&scope.git_root));
    let tag_ref = format!("refs/tags/{tag}");
    let remote_tags =
        git::execute_git_for_release(&scope.git_root, &["ls-remote", "--refs", &remote, &tag_ref])?;
    if remote_tags.status.success() && !remote_tags.stdout.is_empty() {
        return Ok(());
    }

    let publication = super::executor::github_release_lookup_for_tag(component, &tag);
    if publication == Some(GhReleaseLookup::Published) {
        return Ok(());
    }

    let state = if !remote_tags.status.success() {
        "the remote tag state could not be verified"
    } else if matches!(publication, Some(GhReleaseLookup::Indeterminate(_))) {
        "the tag is missing, but GitHub Release status could not be verified"
    } else {
        "the tag is missing and the release was not published"
    };
    let id = homeboy_engine_primitives::shell::shell_arg(component_id);
    let release = format!("homeboy release {id} --path .");
    Err(Error::validation_invalid_argument(
        "release",
        format!(
            "Version {version} was prepared at HEAD ({tag}); {state}. From a clean checkout of the release commit on the default branch, confirm that no tag or published release exists, then run `{release} --recover --apply` to create and push the tag, followed by `{release} --head --apply` to publish."
        ),
        Some(tag),
        None,
    ))
}

/// Generate changelog entries from the commits since the last tag.
///
/// Returns an empty map when the changelog is already ahead of the latest tag
/// or when a dependency refresh forces an empty release. An explicit bump with
/// no commits records a "no source changes" rebuild entry instead.
pub(super) fn generate_changelog_entries(
    component: &Component,
    component_id: &str,
    options: &ReleaseOptions,
    release_scope: &ReleaseScope,
) -> Result<std::collections::HashMap<String, Vec<String>>> {
    let range = resolve_tag_and_commits(release_scope)?;
    changelog_entries_for_range(component, component_id, options, range)
}

/// [`generate_changelog_entries`] for a commit range the caller already read.
pub(super) fn changelog_entries_for_range(
    component: &Component,
    component_id: &str,
    options: &ReleaseOptions,
    (latest_tag, commits): (Option<String>, Vec<git::CommitInfo>),
) -> Result<std::collections::HashMap<String, Vec<String>>> {
    if commits.is_empty() {
        if options.bump_policy.bump_type_explicit {
            return Ok(no_source_changes_entries());
        }
        if options.bump_policy.force_empty_release {
            return Ok(std::collections::HashMap::new());
        }

        let tag_desc = latest_tag
            .as_deref()
            .map(|t| format!("tag '{}'", t))
            .unwrap_or_else(|| "the initial commit".to_string());
        return Err(Error::validation_invalid_argument(
            "commits",
            format!("No commits since {} — nothing to release", tag_desc),
            Some(format!("Component: {}", component_id)),
            Some(vec![
                "Homeboy releases are driven by commits. Commit a change, then re-run.".to_string(),
                format!(
                    "Check status: git log {}..HEAD --oneline",
                    latest_tag.as_deref().unwrap_or("")
                )
                .trim_end_matches(' ')
                .to_string(),
            ]),
        ));
    }

    // Do not regenerate entries already covered by a finalized section ahead
    // of the latest reachable tag.
    let changelog_path = changelog::resolve_changelog_path(component)?;
    let changelog_content =
        read_changelog_for_release(component, &changelog_path, options.dry_run)?;
    let latest_changelog_version = changelog::get_latest_finalized_version(&changelog_content);
    if let (Some(latest_tag), Some(changelog_ver_str)) = (&latest_tag, latest_changelog_version) {
        let tag_version = latest_tag.trim_start_matches('v');
        if let (Ok(tag_ver), Ok(cl_ver)) = (
            semver::Version::parse(tag_version),
            semver::Version::parse(&changelog_ver_str),
        ) {
            if cl_ver > tag_ver {
                homeboy_core::log_status!(
                    "release",
                    "Changelog already finalized at {} (ahead of tag {})",
                    changelog_ver_str,
                    latest_tag
                );
                return Ok(std::collections::HashMap::new());
            }
        }
    }

    let releasable: Vec<git::CommitInfo> = commits
        .into_iter()
        .filter(|c| c.category.to_changelog_entry_type().is_some())
        .collect();

    let entries = group_commits_for_changelog(&releasable);
    let count: usize = entries.values().map(|v| v.len()).sum();

    homeboy_core::log_status!(
        "release",
        "{} auto-generate {} changelog entries from commits",
        if options.dry_run { "Would" } else { "Will" },
        count,
    );

    Ok(entries)
}

/// Changelog entry for an explicit bump with no commits since the last tag:
/// the release only rebuilds artifacts with the current tooling (#19599).
fn no_source_changes_entries() -> std::collections::HashMap<String, Vec<String>> {
    let version = homeboy_core::build_identity::current().version;
    std::collections::HashMap::from([(
        "changed".to_string(),
        vec![format!("Rebuilt with homeboy {version}; no source changes")],
    )])
}

fn read_changelog_for_release(
    component: &Component,
    changelog_path: &std::path::Path,
    dry_run: bool,
) -> Result<String> {
    match homeboy_core::engine::local_files::LocalFs::new().read(changelog_path) {
        Ok(content) => Ok(content),
        Err(err) if dry_run && is_file_not_found_error(&err) => {
            homeboy_core::log_status!(
                "release",
                "Would initialize changelog at {} (first release for {})",
                changelog_path.display(),
                component.id
            );
            Ok(changelog::INITIAL_CHANGELOG_CONTENT.to_string())
        }
        Err(err) => Err(err),
    }
}

fn is_file_not_found_error(err: &Error) -> bool {
    let detail = err
        .details
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap_or_default();

    err.message.contains("File not found")
        || err.message.contains("No such file")
        || detail.contains("File not found")
        || detail.contains("No such file")
}

/// First-release bootstrap: if the component's configured `changelog_target`
/// doesn't exist on disk (and no fallback candidate exists), create a minimal
/// changelog scaffold so downstream finalization has a file to update.
///
/// A dry run must not touch the working tree: leaving an untracked scaffold
/// behind makes the *next* real release fail its own working-tree gate on a file
/// homeboy wrote (#9964). `read_changelog_for_release` already seeds the initial
/// content in memory for dry runs, so skipping the write here loses nothing.
pub(super) fn ensure_changelog_initialized(component: &Component, dry_run: bool) -> Result<()> {
    let Some(ref target) = component.changelog_target else {
        return Ok(());
    };

    let configured_path = homeboy_core::paths::resolve_path(&component.local_path, target);
    if configured_path.exists() {
        return Ok(());
    }

    let repo_root = std::path::Path::new(&component.local_path);
    if changelog::discover_changelog_relative_path(repo_root).is_some() {
        return Ok(());
    }

    if dry_run {
        homeboy_core::log_status!(
            "release",
            "Dry run: would initialize changelog at {} (first release for {})",
            configured_path.display(),
            component.id
        );
        return Ok(());
    }

    if let Some(parent) = configured_path.parent() {
        homeboy_core::engine::local_files::LocalFs::new().ensure_dir(parent)?;
    }

    homeboy_core::engine::local_files::LocalFs::new()
        .write(&configured_path, changelog::INITIAL_CHANGELOG_CONTENT)?;

    // Stage the scaffold immediately. It is release-owned content that the
    // release commit will include anyway, and leaving it untracked makes git
    // report the whole new parent directory (e.g. `docs/`) as dirty, which no
    // file-level allowlist can match (#9964).
    stage_bootstrapped_changelog(component, &configured_path);

    homeboy_core::log_status!(
        "release",
        "Initialized changelog at {} (first release for {})",
        configured_path.display(),
        component.id
    );

    Ok(())
}

/// Stage the freshly bootstrapped changelog so it is tracked from the moment it
/// exists. Best-effort: a staging failure must not abort the release, because
/// the file itself is already written and the working-tree gate tolerates the
/// component's declared changelog target either way.
fn stage_bootstrapped_changelog(component: &Component, changelog_path: &std::path::Path) {
    let Some(changelog_path_arg) = changelog_path.to_str() else {
        return;
    };
    if let Err(err) = git::run_git(
        std::path::Path::new(&component.local_path),
        &["add", "--", changelog_path_arg],
        "stage bootstrapped changelog",
    ) {
        homeboy_core::log_status!(
            "release",
            "Warning: could not stage bootstrapped changelog {}: {}",
            changelog_path.display(),
            err
        );
    }
}

/// Group component-scoped commits into durable product-history changelog sections.
pub(super) fn group_commits_for_changelog(
    commits: &[git::CommitInfo],
) -> std::collections::HashMap<String, Vec<String>> {
    let mut entries_by_type: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();

    for commit in commits {
        if let Some(entry_type) = commit.category.to_changelog_entry_type() {
            let message = format_changelog_entry(commit);
            entries_by_type
                .entry(entry_type.to_string())
                .or_default()
                .push(message);
        }
    }

    if entries_by_type.is_empty() {
        let fallback = commits
            .iter()
            .find(|c| c.category.bump().is_some())
            .map(format_changelog_entry)
            .unwrap_or_else(|| "Internal improvements".to_string());

        entries_by_type.insert("changed".to_string(), vec![fallback]);
    }

    entries_by_type
}

fn format_changelog_entry(commit: &git::CommitInfo) -> String {
    strip_trailing_reference_groups(git::strip_conventional_prefix(&commit.subject))
}

/// Remove only terminal groups containing GitHub-style numeric references.
/// Inline `#` characters remain product-history text rather than metadata.
fn strip_trailing_reference_groups(subject: &str) -> String {
    let mut subject = subject.trim_end();
    while let Some((open, close)) = subject.chars().last().and_then(|close| match close {
        ')' => Some(('(', ')')),
        ']' => Some(('[', ']')),
        _ => None,
    }) {
        let Some(start) = subject.rfind(open) else {
            break;
        };
        let group = &subject[start + open.len_utf8()..subject.len() - close.len_utf8()];
        if !is_reference_group(group) {
            break;
        }
        subject = subject[..start].trim_end();
    }
    subject.to_string()
}

fn is_reference_group(group: &str) -> bool {
    let references: Vec<&str> = group
        .split(|character: char| character.is_whitespace() || matches!(character, ',' | '&'))
        .filter(|part| !part.is_empty())
        .collect();
    !references.is_empty()
        && references.iter().all(|reference| {
            reference.strip_prefix('#').is_some_and(|number| {
                !number.is_empty() && number.chars().all(|character| character.is_ascii_digit())
            })
        })
}

#[cfg(test)]
mod tests {
    use super::{
        build_changelog_plan, ensure_changelog_initialized, generate_changelog_entries,
        group_commits_for_changelog, read_changelog_for_release,
    };
    use crate::release::scope::ReleaseScope;
    use crate::release::types::ReleaseOptions;
    use homeboy_core::component::{CommandScopeConfig, Component, ScopeConfig};
    use homeboy_core::git::{CommitCategory, CommitInfo};

    fn commit(subject: &str, category: CommitCategory) -> CommitInfo {
        CommitInfo {
            hash: "abc1234".to_string(),
            subject: subject.to_string(),
            category,
        }
    }

    fn component_with_changelog_target(
        temp_dir: &tempfile::TempDir,
        target: Option<&str>,
    ) -> Component {
        Component {
            id: "test-component".to_string(),
            local_path: temp_dir.path().to_string_lossy().to_string(),
            remote_path: String::new(),
            changelog_target: target.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    use homeboy_test_support::git::run as run_git;

    use homeboy_test_support::git::commit_file;

    use homeboy_test_support::git::repo as git_repo;

    #[test]
    fn test_build_changelog_plan() {
        let temp = tempfile::tempdir().unwrap();
        let component = component_with_changelog_target(&temp, Some("CHANGELOG.md"));
        let changelog_path = temp.path().join("CHANGELOG.md");
        std::fs::write(&changelog_path, "# Changelog\n").unwrap();
        let entries = std::collections::HashMap::from([(
            "added".to_string(),
            vec!["new release planning".to_string()],
        )]);

        let plan = build_changelog_plan(&component, &ReleaseOptions::default(), entries)
            .expect("changelog plan should build");

        assert_eq!(plan.policy, "generated");
        assert_eq!(plan.entry_count, 1);
        assert!(!plan.dry_run);
        assert!(plan.path.ends_with("CHANGELOG.md"));
    }

    #[test]
    fn ensure_changelog_initialized_leaves_existing_file_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let component = component_with_changelog_target(&temp, Some("CHANGELOG.md"));
        let changelog_path = temp.path().join("CHANGELOG.md");
        let original = "# Changelog\n\n## [1.0.0] - 2026-01-01\n\n### Added\n- real release\n";
        std::fs::write(&changelog_path, original).unwrap();

        ensure_changelog_initialized(&component, false).expect("no-op on existing file");

        let after = std::fs::read_to_string(&changelog_path).unwrap();
        assert_eq!(after, original, "existing changelog must not be rewritten");
    }

    #[test]
    fn ensure_changelog_initialized_defers_to_existing_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let component = component_with_changelog_target(&temp, Some("CHANGELOG.md"));

        std::fs::create_dir_all(temp.path().join("docs")).unwrap();
        let fallback = temp.path().join("docs/CHANGELOG.md");
        std::fs::write(&fallback, "# Changelog\n\n## [0.1.0] - 2026-01-01\n").unwrap();

        ensure_changelog_initialized(&component, false).expect("defer to fallback");

        assert!(
            !temp.path().join("CHANGELOG.md").exists(),
            "should not create duplicate when fallback exists"
        );
    }

    #[test]
    fn ensure_changelog_initialized_is_noop_without_configured_target() {
        let temp = tempfile::tempdir().unwrap();
        let component = component_with_changelog_target(&temp, None);

        ensure_changelog_initialized(&component, false).expect("no-op without target");

        if let Some(entry) = std::fs::read_dir(temp.path()).unwrap().next() {
            let path = entry.unwrap().path();
            panic!("should have created nothing, but found: {}", path.display());
        }
    }

    /// Regression for #9964: the bootstrapped changelog was left untracked, so
    /// the release aborted on its own `working_tree` gate. Git reports a wholly
    /// untracked new directory as `docs/`, which no file-level allowlist matches
    /// — staging the file at creation keeps the tree clean instead.
    #[test]
    fn ensure_changelog_initialized_stages_the_bootstrapped_changelog() {
        let temp = git_repo();
        let component = component_with_changelog_target(&temp, Some("docs/CHANGELOG.md"));

        ensure_changelog_initialized(&component, false).expect("preflight should bootstrap");

        assert_eq!(
            std::fs::read_to_string(temp.path().join("docs/CHANGELOG.md"))
                .expect("nested changelog and parent dir created"),
            super::changelog::INITIAL_CHANGELOG_CONTENT
        );

        let status = homeboy_test_support::git::GitFixture::new(temp.path())
            .execute(&["status", "--porcelain"]);
        let status = String::from_utf8_lossy(&status.stdout);

        assert!(
            status.contains("A  docs/CHANGELOG.md"),
            "bootstrapped changelog must be staged, got: {status:?}"
        );
        assert!(
            !status.contains("?? docs/"),
            "an untracked docs/ directory is what trips the working_tree gate: {status:?}"
        );
    }

    /// Regression for #9964: a dry run must leave no scaffold behind, otherwise
    /// the next real release fails its working-tree gate on a dry run's residue.
    #[test]
    fn ensure_changelog_initialized_dry_run_does_not_touch_the_working_tree() {
        let temp = git_repo();
        let component = component_with_changelog_target(&temp, Some("docs/CHANGELOG.md"));

        ensure_changelog_initialized(&component, true).expect("dry run should be a no-op");

        assert!(
            !temp.path().join("docs").exists(),
            "dry run must not create the changelog parent directory"
        );
        assert!(
            !temp.path().join("docs/CHANGELOG.md").exists(),
            "dry run must not write the changelog"
        );
    }

    #[test]
    fn test_generate_changelog_entries() {
        let temp = git_repo();
        let dir = temp.path();
        std::fs::write(dir.join("CHANGELOG.md"), "# Changelog\n").unwrap();
        commit_file(dir, "README.md", "initial", "chore: initial");
        run_git(dir, &["tag", "v1.0.0"]);
        commit_file(
            dir,
            "feature.txt",
            "feature",
            "feat: bound runner inspection latency with a reconcile-free view (#9522) (#9523)",
        );
        let component = component_with_changelog_target(&temp, Some("CHANGELOG.md"));
        let release_scope = ReleaseScope::resolve(&component, "fixture").expect("release scope");

        let entries = generate_changelog_entries(
            &component,
            "fixture",
            &ReleaseOptions::default(),
            &release_scope,
        )
        .expect("changelog entries should generate");

        assert_eq!(
            entries["added"],
            vec!["bound runner inspection latency with a reconcile-free view"]
        );
    }

    #[test]
    fn group_commits_for_changelog_omits_non_release_types() {
        use CommitCategory::*;
        let commits: Vec<_> = [
            ("feat: a", Feature),
            ("fix: b", Fix),
            ("perf: c", Perf),
            ("refactor: d", Refactor),
            ("revert: e", Revert),
            ("docs: f", Docs),
            ("chore: g", Chore),
            ("test: h", Test),
            ("ci: i", Ci),
            ("build: j", Build),
            ("style: k", Style),
            ("Fixture matrix: l", Other),
        ]
        .into_iter()
        .map(|(subject, category)| commit(subject, category))
        .collect();

        let mut entries: Vec<_> = group_commits_for_changelog(&commits).into_iter().collect();
        entries.sort();
        assert_eq!(
            entries,
            vec![
                ("added".to_string(), vec!["a".to_string()]),
                (
                    "changed".to_string(),
                    vec![
                        "c".to_string(),
                        "d".to_string(),
                        "Fixture matrix: l".to_string()
                    ]
                ),
                ("fixed".to_string(), vec!["b".to_string(), "e".to_string()]),
            ]
        );
    }

    #[test]
    fn group_commits_for_changelog_strips_prefixes_and_trailing_reference_groups() {
        let commits = vec![
            commit(
                "feat(#741): delete AgentType class — replace with string literals",
                CommitCategory::Feature,
            ),
            commit(
                "feat: agent-first scoping — Phase 1 schema (#738) (#739, #740)",
                CommitCategory::Feature,
            ),
            commit(
                "fix(#730): queue-add uses unified check-duplicate",
                CommitCategory::Fix,
            ),
            commit(
                "fix: rename $class param — fixes bootstrap crash (#711)",
                CommitCategory::Fix,
            ),
            commit(
                "fix: preserve #![feature] syntax (#9522) (reviewed)",
                CommitCategory::Fix,
            ),
        ];

        let entries = group_commits_for_changelog(&commits);

        assert_eq!(
            entries["added"],
            vec![
                "delete AgentType class — replace with string literals",
                "agent-first scoping — Phase 1 schema",
            ]
        );
        assert_eq!(
            entries["fixed"],
            vec![
                "queue-add uses unified check-duplicate",
                "rename $class param — fixes bootstrap crash",
                // Inline hashes and non-reference trailing groups survive.
                "preserve #![feature] syntax (#9522) (reviewed)",
            ]
        );
    }

    #[test]
    fn blocks_engine_shaped_changes_exclude_siblings_and_emit_mixed_changes_once() {
        let temp = git_repo();
        let dir = temp.path();
        commit_file(dir, "README.md", "initial", "chore: initial");
        run_git(dir, &["tag", "php-transformer-v0.2.6"]);
        run_git(dir, &["config", "user.name", "PHP Author"]);
        commit_file(
            dir,
            "php-transformer/tools/visual-parity/figma.ts",
            "figma",
            "feat: figma-only change (#912)",
        );
        commit_file(
            dir,
            "php-transformer/src/index.php",
            "php",
            "fix: php-only change (#942)",
        );
        std::fs::write(dir.join("php-transformer/src/index.php"), "mixed").unwrap();
        std::fs::write(
            dir.join("php-transformer/tools/visual-parity/figma.ts"),
            "mixed",
        )
        .unwrap();
        run_git(
            dir,
            &[
                "add",
                "php-transformer/src/index.php",
                "php-transformer/tools/visual-parity/figma.ts",
            ],
        );
        run_git(
            dir,
            &[
                "commit",
                "-q",
                "-m",
                "fix: shared transformer change (#943)",
            ],
        );

        let component = Component {
            id: "php-transformer".to_string(),
            local_path: dir.join("php-transformer").to_string_lossy().to_string(),
            remote_url: Some("https://github.com/Automattic/blocks-engine.git".to_string()),
            scopes: Some(ScopeConfig {
                release: Some(CommandScopeConfig {
                    include: vec![],
                    exclude: vec!["tools/visual-parity/**".to_string()],
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let scope = ReleaseScope::resolve(&component, &component.id).unwrap();
        let (_, commits) = scope.commits_since_latest_tag().unwrap();
        let entries = group_commits_for_changelog(&commits);
        let fixed = &entries["fixed"];

        assert_eq!(
            fixed.len(),
            2,
            "mixed commits are emitted once per component release"
        );
        assert!(fixed.iter().all(|entry| !entry.contains("figma-only")));
        assert!(fixed.iter().any(|entry| entry == "php-only change"));
        assert_eq!(
            fixed
                .iter()
                .filter(|entry| entry.contains("shared transformer change"))
                .count(),
            1
        );
    }

    #[test]
    fn read_changelog_for_release_uses_seed_for_missing_dry_run_file() {
        let temp = tempfile::tempdir().unwrap();
        let component = component_with_changelog_target(&temp, Some("CHANGELOG.md"));
        let changelog_path = temp.path().join("CHANGELOG.md");

        let content = read_changelog_for_release(&component, &changelog_path, true)
            .expect("dry-run should simulate first-run seed");

        assert_eq!(content, super::changelog::INITIAL_CHANGELOG_CONTENT);
        assert!(
            !changelog_path.exists(),
            "dry-run must not create the changelog on disk"
        );
    }
}
