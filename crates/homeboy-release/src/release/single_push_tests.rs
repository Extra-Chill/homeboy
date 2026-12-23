use super::*;
use crate::release::containment::{contains, ContainsQuery};
use crate::release::types::ReleasePipelineOptions;
use homeboy_test_support::git::output;
use std::path::PathBuf;

/// A bare remote and a clone holding components `a`, `b` and `c`, each
/// released at 1.0.0 with one releasable commit since. The remote logs every
/// update of `main`.
struct Fixture {
    _home: homeboy_core::test_support::HomeGuard,
    _temp: tempfile::TempDir,
    remote: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = homeboy_core::test_support::HomeGuard::new();
        let temp = tempfile::tempdir().unwrap();
        let remote = temp.path().join("remote.git");
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        output(
            temp.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote.to_str().unwrap(),
            ],
        );
        output(&repo, &["init", "-q", "-b", "main"]);
        identify(&repo);
        for id in ["a", "b", "c"] {
            let directory = repo.join(id);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("homeboy.json"),
                format!(
                    r#"{{"id": "{id}", "changelog_target": "CHANGELOG.md", "version_targets": [
                        {{ "file": "VERSION", "pattern": "^([0-9]+\\.[0-9]+\\.[0-9]+)$" }}]}}"#
                ),
            )
            .unwrap();
            std::fs::write(directory.join("VERSION"), "1.0.0\n").unwrap();
            std::fs::write(
                directory.join("CHANGELOG.md"),
                "# Changelog\n\n## [1.0.0] - 2026-01-01\n\n### Fixed\n- Initial release\n",
            )
            .unwrap();
        }
        output(&repo, &["add", "."]);
        output(&repo, &["commit", "-qm", "chore: init"]);
        for id in ["a", "b", "c"] {
            output(&repo, &["tag", &format!("{id}-v1.0.0")]);
            commit(&repo, &format!("{id}/work.txt"), &format!("fix: {id}"));
        }
        output(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        output(&repo, &["push", "-q", "-u", "--tags", "origin", "main"]);
        let fixture = Self {
            _home: home,
            _temp: temp,
            remote,
            repo,
        };
        fixture.hook(
            "post-receive",
            "while read old new ref; do [ \"$ref\" = refs/heads/main ] && echo \"$new\" >> main-updates; done; true",
        );
        fixture
    }

    fn hook(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.remote.join("hooks").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn release(&self, dry_run: bool) -> BatchReleaseResult {
        let targets = ["a", "b", "c"].map(|id| self.repo.join(id).display().to_string());
        run_single_push(
            &targets,
            &ReleaseCommandInput {
                dry_run,
                skip_checks: true,
                skip_deps_hydration: true,
                pipeline: ReleasePipelineOptions::default(),
                ..Default::default()
            },
        )
        .expect("single push runs")
    }

    fn main_updates(&self) -> usize {
        std::fs::read_to_string(self.remote.join("main-updates"))
            .map(|log| log.lines().count())
            .unwrap_or(0)
    }

    /// Log every read of the remote, and return the log.
    fn log_remote_reads(&self) -> PathBuf {
        let log = self.remote.join("reads");
        let upload_pack = format!("echo read >> '{}'; git-upload-pack", log.display());
        self.local(&["config", "remote.origin.uploadpack", &upload_pack]);
        log
    }

    fn remote(&self, args: &[&str]) -> String {
        output(&self.remote, args).trim().to_string()
    }

    fn local(&self, args: &[&str]) -> String {
        output(&self.repo, args).trim().to_string()
    }

    /// Main gained one commit since `base`. It carries every new tag and bumps
    /// exactly the released components.
    fn assert_released(&self, base: &str, ids: &[&str]) {
        let tags: Vec<String> = ids.iter().map(|id| format!("{id}-v1.0.1")).collect();
        assert_eq!(self.remote(&["rev-parse", "main^"]), base);
        assert_eq!(
            self.remote(&["tag", "--list", "*-v1.0.1", "--points-at", "main"]),
            tags.join("\n")
        );
        assert_eq!(self.remote(&["tag", "--list", "*-v1.0.1"]), tags.join("\n"));
        let labels: Vec<String> = ids.iter().map(|id| format!("{id} v1.0.1")).collect();
        let listed: Vec<String> = ids
            .iter()
            .map(|id| format!("- {id} v1.0.1 ({id}-v1.0.1)"))
            .collect();
        assert_eq!(
            self.remote(&["log", "-1", "--format=%B", "main"]),
            format!("release: {}\n\n{}", labels.join(", "), listed.join("\n"))
        );
        let files: Vec<String> = ids
            .iter()
            .flat_map(|id| [format!("{id}/CHANGELOG.md"), format!("{id}/VERSION")])
            .collect();
        assert_eq!(
            self.remote(&["diff", "--name-only", "main^", "main"]),
            files.join("\n")
        );
        for id in ids {
            assert_eq!(
                self.remote(&["show", &format!("main:{id}/VERSION")]),
                "1.0.1"
            );
        }
    }
}

fn identify(repo: &Path) {
    output(repo, &["config", "user.name", "Fixture"]);
    output(repo, &["config", "user.email", "fixture@example.test"]);
    output(repo, &["config", "commit.gpgsign", "false"]);
}

fn commit(repo: &Path, file: &str, message: &str) {
    std::fs::write(repo.join(file), message).unwrap();
    output(repo, &["add", "."]);
    output(repo, &["commit", "-qm", message]);
}

fn statuses(result: &BatchReleaseResult) -> Vec<&str> {
    result.results.iter().map(|r| r.status.as_str()).collect()
}

#[test]
fn several_components_release_with_one_update_of_main() {
    let fixture = Fixture::new();
    let before = fixture.remote(&["rev-parse", "main"]);

    let reads = fixture.log_remote_reads();
    let preview = fixture.release(true);
    assert_eq!(statuses(&preview), ["planned"; 3], "{preview:?}");
    // Per component: one tag fetch shared by the bump and the plan, one branch
    // fetch, and two lookups of the next tag.
    let reads = std::fs::read_to_string(&reads).unwrap().lines().count();
    assert!(reads <= 3 * 4, "the preview read the remote {reads} times");
    assert_eq!(fixture.main_updates(), 0);
    assert_eq!(fixture.local(&["rev-parse", "HEAD"]), before);
    assert_eq!(fixture.local(&["tag", "--list", "*-v1.0.1"]), "");

    let result = fixture.release(false);
    assert_eq!(statuses(&result), ["pushed"; 3], "{result:?}");
    assert_eq!(result.summary.pushed, 3);
    assert_eq!(fixture.main_updates(), 1);
    fixture.assert_released(&before, &["a", "b", "c"]);
    let released = fixture.remote(&["rev-parse", "main"]);
    let recorded = serde_json::to_string(&result).unwrap();
    assert_eq!(
        recorded
            .matches(&format!("\"head\":\"{released}\""))
            .count(),
        3,
        "each result names the pushed commit: {recorded}"
    );

    // Every component is finished from the shared commit at its own tag.
    for id in ["a", "b", "c"] {
        let tag = format!("{id}-v1.0.1");
        output(&fixture.repo, &["checkout", "-q", "--detach", &tag]);
        let (finished, _) = run_command(ReleaseCommandInput {
            component_id: id.to_string(),
            path_override: Some(fixture.repo.join(id).display().to_string()),
            skip_checks: true,
            skip_deps_hydration: true,
            skip_github_release: true,
            pipeline: ReleasePipelineOptions {
                head: true,
                skip_publish: true,
                ..Default::default()
            },
            ..Default::default()
        })
        .expect("finish at the tag");
        assert_eq!(finished.status, "released", "{finished:?}");
        assert_eq!(finished.tag, Some(tag));
        output(&fixture.repo, &["checkout", "-q", "main"]);

        // Containment names this component's tag, not a sibling's.
        let report = contains(&ContainsQuery {
            component_id: None,
            path: Some(fixture.repo.join(id).display().to_string()),
            commit: Some(before.clone()),
            issue: None,
            installed_version: Some("1.0.1".to_string()),
        })
        .expect("containment");
        let report = serde_json::to_string(&report).unwrap();
        for other in ["a", "b", "c"] {
            assert_eq!(
                report.contains(&format!("{other}-v1.0.1")),
                other == id,
                "{report}"
            );
        }
    }

    // The shared commit is not unreleased work for any of its components.
    let again = fixture.release(false);
    assert_eq!(statuses(&again), ["skipped"; 3], "{again:?}");
    assert_eq!(fixture.main_updates(), 1);
    assert_eq!(fixture.remote(&["rev-parse", "main"]), released);

    // A later change releases its component only, in the single format.
    commit(&fixture.repo, "b/more.txt", "fix: more b");
    output(&fixture.repo, &["push", "-q", "origin", "main"]);
    let later = fixture.release(false);
    assert_eq!(
        statuses(&later),
        ["skipped", "pushed", "skipped"],
        "{later:?}"
    );
    assert_eq!(
        fixture.remote(&["log", "-1", "--format=%s", "b-v1.0.2"]),
        "release(b): v1.0.2"
    );
    let changelog = fixture.remote(&["show", "b-v1.0.2:b/CHANGELOG.md"]);
    let notes = changelog.split("## [1.0.1]").next().unwrap();
    assert!(notes.contains("more b"), "{notes}");
    assert!(!notes.contains("a v1.0.1"), "{notes}");
}

/// The root component sees every commit of the repository, and its unprefixed
/// tag shares the release commit with the nested ones.
#[test]
fn the_root_component_shares_the_release_commit() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.repo.join("homeboy.json"),
        r#"{"id": "site", "changelog_target": "CHANGELOG.md", "version_targets": [
            { "file": "VERSION", "pattern": "^([0-9]+\\.[0-9]+\\.[0-9]+)$" }]}"#,
    )
    .unwrap();
    std::fs::copy(
        fixture.repo.join("a/CHANGELOG.md"),
        fixture.repo.join("CHANGELOG.md"),
    )
    .unwrap();
    commit(&fixture.repo, "VERSION", "1.0.0\n");
    output(&fixture.repo, &["tag", "v1.0.0"]);
    commit(&fixture.repo, "root.txt", "fix: root");
    output(&fixture.repo, &["push", "-q", "--tags", "origin", "main"]);
    let base = fixture.remote(&["rev-parse", "main"]);

    let release = || {
        let targets = ["", "a"].map(|dir| fixture.repo.join(dir).display().to_string());
        run_single_push(
            &targets,
            &ReleaseCommandInput {
                skip_checks: true,
                skip_deps_hydration: true,
                ..Default::default()
            },
        )
        .expect("single push runs")
    };
    let result = release();

    assert_eq!(statuses(&result), ["pushed"; 2], "{result:?}");
    assert_eq!(fixture.remote(&["rev-parse", "main^"]), base);
    assert_eq!(
        fixture.remote(&["tag", "--points-at", "main"]),
        "a-v1.0.1\nv1.0.1"
    );
    assert_eq!(statuses(&release()), ["skipped"; 2]);
}

#[test]
fn a_component_that_fails_preparation_leaves_nothing_and_others_ship() {
    let fixture = Fixture::new();
    // b's version file has no version to bump.
    std::fs::write(fixture.repo.join("b/VERSION"), "not a version\n").unwrap();
    output(&fixture.repo, &["commit", "-qam", "fix: break b"]);
    output(&fixture.repo, &["push", "-q", "origin", "main"]);
    std::fs::remove_file(fixture.remote.join("main-updates")).unwrap();
    let before = fixture.remote(&["rev-parse", "main"]);

    let result = fixture.release(false);

    assert_eq!(
        statuses(&result),
        ["pushed", "failed", "pushed"],
        "{result:?}"
    );
    assert_eq!(fixture.main_updates(), 1);
    fixture.assert_released(&before, &["a", "c"]);
    assert_eq!(fixture.local(&["tag", "--list", "b-v1.0.1"]), "");
}

#[test]
fn main_moving_before_the_push_recreates_the_releases_on_the_new_tip() {
    let fixture = Fixture::new();
    let other = fixture.repo.with_file_name("other");
    output(
        fixture.repo.parent().unwrap(),
        &["clone", "-q", fixture.remote.to_str().unwrap(), "other"],
    );
    identify(&other);
    commit(&other, "a/late.txt", "fix: late");
    let late = output(&other, &["rev-parse", "HEAD"]).trim().to_string();
    // The first push finds main already moved: the hook lands the late commit
    // from another branch while the release push is in flight.
    output(&other, &["push", "-q", "origin", "HEAD:refs/heads/late"]);
    fixture.hook(
        "pre-receive",
        &format!(
            "[ -e moved ] && exit 0\ntouch moved\nunset GIT_QUARANTINE_PATH\ngit update-ref refs/heads/main {late}\nexit 1"
        ),
    );

    let result = fixture.release(false);

    assert_eq!(statuses(&result), ["pushed"; 3], "{result:?}");
    assert_eq!(fixture.main_updates(), 1);
    fixture.assert_released(&late, &["a", "b", "c"]);
    assert!(fixture
        .remote(&["show", "a-v1.0.1:a/CHANGELOG.md"])
        .contains("late"));
}

#[test]
fn a_rejected_push_leaves_no_tags_and_reports_every_component_failed() {
    let fixture = Fixture::new();
    let before = fixture.local(&["rev-parse", "HEAD"]);
    fixture.hook("pre-receive", "echo attempt >> attempts; exit 1");

    let result = fixture.release(false);

    assert_eq!(statuses(&result), ["failed"; 3], "{result:?}");
    assert_eq!(fixture.remote(&["tag", "--list", "*-v1.0.1"]), "");
    assert_eq!(fixture.local(&["tag", "--list", "*-v1.0.1"]), "");
    assert_eq!(fixture.local(&["rev-parse", "HEAD"]), before);
    // Main did not move, so the push is not retried.
    let attempts = std::fs::read_to_string(fixture.remote.join("attempts")).unwrap();
    assert_eq!(attempts.lines().count(), 1);
}

#[test]
fn unpushed_commits_are_refused_instead_of_published() {
    let fixture = Fixture::new();
    commit(&fixture.repo, "a/local.txt", "fix: not pushed");

    let error = run_single_push(
        &[fixture.repo.join("a").display().to_string()],
        &ReleaseCommandInput::default(),
    )
    .expect_err("unpushed commits must not ship");

    assert!(error.to_string().contains("not on origin"), "{error}");
    assert_eq!(fixture.main_updates(), 0);
}
