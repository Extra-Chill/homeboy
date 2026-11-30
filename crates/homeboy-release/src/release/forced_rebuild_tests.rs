//! An explicit `--bump` with no commits since the component's last tag must
//! still produce a release that records why it exists (#19599): rebuilding
//! artifacts after a tooling fix is a deliberate release, not a skip.

use super::types::ReleaseCommandInput;
use super::workflow::run_command;
use std::path::Path;

fn git(path: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A repository whose `component_dir` holds a component released at 1.2.3
/// with no commits touching it since. With `sibling_release_at_head`, HEAD is
/// another component's release commit (the monorepo case); otherwise HEAD is
/// the component's own tagged release commit.
fn fixture(root: &Path, component_dir: &str, sibling_release_at_head: bool) -> String {
    let remote = root.join("remote.git");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(
        root,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    git(&repo, &["init", "-q", "-b", "main"]);
    // Release steps run their own `git commit`; CI runners have no global identity.
    git(&repo, &["config", "user.name", "Fixture"]);
    git(&repo, &["config", "user.email", "fixture@example.test"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    let component = repo.join(component_dir);
    std::fs::create_dir_all(&component).unwrap();
    std::fs::write(
        component.join("homeboy.json"),
        r#"{
            "id": "fixture",
            "changelog_target": "CHANGELOG.md",
            "version_targets": [
                { "file": "VERSION", "pattern": "^([0-9]+\\.[0-9]+\\.[0-9]+)$" }
            ]
        }"#,
    )
    .unwrap();
    std::fs::write(component.join("VERSION"), "1.2.3\n").unwrap();
    std::fs::write(
        component.join("CHANGELOG.md"),
        "# Changelog\n\n## [1.2.3] - 2026-01-01\n\n### Fixed\n- Initial release\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    let nested = component_dir != ".";
    let tag = if nested { "fixture-v1.2.3" } else { "v1.2.3" };
    git(&repo, &["commit", "-qm", &format!("release: {tag}")]);
    git(&repo, &["tag", tag]);
    if sibling_release_at_head {
        std::fs::create_dir_all(repo.join("plugins/sibling")).unwrap();
        std::fs::write(repo.join("plugins/sibling/VERSION"), "0.9.0\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "release: sibling v0.9.0"]);
        git(&repo, &["tag", "sibling-v0.9.0"]);
    }
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "-u", "--tags", "origin", "main"]);
    component.display().to_string()
}

fn release(path: &str, dry_run: bool) -> super::types::ReleaseCommandResult {
    let (result, exit_code) = run_command(ReleaseCommandInput {
        component_id: "fixture".to_string(),
        path_override: Some(path.to_string()),
        dry_run,
        skip_checks: true,
        skip_deps_hydration: true,
        skip_github_release: true,
        bump_override: Some("patch".to_string()),
        pipeline: super::types::ReleasePipelineOptions {
            skip_publish: true,
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("explicit bump should release");
    assert_eq!(exit_code, 0, "{result:?}");
    result
}

#[test]
fn explicit_bump_without_new_commits_releases_with_rebuild_changelog_entry() {
    for (component_dir, sibling_release_at_head, tag) in [
        // HEAD is this component's own release commit (release-already-at-head).
        (".", false, "v1.2.4"),
        // Monorepo: HEAD is a sibling's release; no commits touch this component.
        ("plugins/fixture", true, "fixture-v1.2.4"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = fixture(temp.path(), component_dir, sibling_release_at_head);

        let preview = release(&path, true);
        assert_eq!(preview.skipped_reason, None, "{preview:?}");
        assert_eq!(preview.new_version.as_deref(), Some("1.2.4"));

        let released = release(&path, false);
        assert_eq!(released.status, "released", "{released:?}");
        assert_eq!(released.tag.as_deref(), Some(tag));

        let remote = temp.path().join("remote.git");
        let changelog_path = if component_dir == "." {
            "CHANGELOG.md".to_string()
        } else {
            format!("{component_dir}/CHANGELOG.md")
        };
        let changelog = git(&remote, &["show", &format!("{tag}:{changelog_path}")]);
        assert!(changelog.contains("## [1.2.4]"), "{changelog}");
        assert!(
            changelog.contains("; no source changes")
                && changelog.contains("Rebuilt with homeboy "),
            "{changelog}"
        );
    }
}
