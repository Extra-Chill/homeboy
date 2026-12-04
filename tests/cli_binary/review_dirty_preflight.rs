use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A detached local review acknowledges before its launcher exits; a fresh
/// watcher then observes the dirty-checkout rejection as a terminal error, and
/// the persisted run names the root cause.
#[test]
fn dirty_detached_review_acknowledges_then_terminalizes_with_its_root_cause() {
    let fixture = tempfile::tempdir().expect("fixture");
    let repository = fixture.path().join("repository");
    std::fs::create_dir_all(&repository).expect("repository");
    run_git(&repository, &["init", "-q", "--initial-branch", "main"]);
    run_git(
        &repository,
        &["config", "user.email", "homeboy@example.test"],
    );
    run_git(&repository, &["config", "user.name", "Homeboy Test"]);
    std::fs::write(repository.join("tracked.txt"), "initial\n").expect("tracked file");
    run_git(&repository, &["add", "tracked.txt"]);
    run_git(&repository, &["commit", "-q", "-m", "fixture"]);
    std::fs::write(repository.join("tracked.txt"), "dirty\n").expect("dirty file");

    let launcher = homeboy(fixture.path(), |command| {
        command
            .args(["--placement", "local", "review", "fixture", "--path"])
            .arg(&repository)
            .args(["--changed-only", "--summary"]);
    });
    assert_eq!(
        launcher.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&launcher.stdout),
        String::from_utf8_lossy(&launcher.stderr)
    );
    let handoff: Value = serde_json::from_slice(&launcher.stdout).expect("handoff JSON");
    assert_eq!(handoff["schema"], "homeboy/review-local-handoff/v1");
    let run_id = handoff["run_id"].as_str().expect("handoff run id");
    assert_eq!(
        handoff["watch_command"],
        format!("homeboy runs watch {run_id}")
    );
    assert_eq!(
        handoff["logs_command"],
        format!("homeboy runs logs {run_id}")
    );
    assert_eq!(
        handoff["wait_command"],
        format!(
            "homeboy --wait --placement local review fixture --path {} --changed-only --summary",
            homeboy::core::engine::shell::quote_args(&[repository.display().to_string()])
        )
    );

    // The launcher has exited. Starting a new real CLI process immediately
    // exercises the watcher against the detached child's persisted ownership.
    let watch = homeboy(fixture.path(), |command| {
        command.args([
            "runs",
            "watch",
            run_id,
            "--interval",
            "10ms",
            "--timeout",
            "15s",
        ]);
    });
    assert_eq!(watch.status.code(), Some(1), "{watch:?}");
    let watched: Value = serde_json::from_slice(&watch.stdout).expect("watch JSON");
    assert_eq!(watched["data"]["payload"]["status"], "error", "{watched:#}");
    assert_eq!(watched["data"]["payload"]["terminal"], true, "{watched:#}");

    let logs = homeboy(fixture.path(), |command| {
        command.args(["runs", "logs", run_id]);
    });
    assert_eq!(logs.status.code(), Some(0), "{logs:?}");
    let logged: Value = serde_json::from_slice(&logs.stdout).expect("logs JSON");
    let snapshot = &logged["data"];
    assert_eq!(snapshot["run_id"], run_id, "{logged:#}");
    assert_eq!(snapshot["status"], "error", "{logged:#}");
    assert!(
        snapshot["error"]
            .as_str()
            .is_some_and(|error| error.contains("Review tests require a clean component checkout")),
        "{logged:#}"
    );

    let show = homeboy(fixture.path(), |command| {
        command.args(["runs", "show", run_id]);
    });
    assert_eq!(show.status.code(), Some(0), "{show:?}");
    let persisted: Value = serde_json::from_slice(&show.stdout).expect("show JSON");
    let run = &persisted["data"]["payload"]["run"];
    assert_eq!(run["status"], "error", "{run:#}");
    assert!(
        run["metadata"]["operator_projection"]["root_cause"]["message"]
            .as_str()
            .is_some_and(|error| error.contains("Review tests require a clean component checkout")),
        "{run:#}"
    );
}

#[test]
fn review_lint_guards_the_pr_manifest_not_the_merge_checkout() {
    use homeboy_test_support::git;

    let home = tempfile::tempdir().expect("fixture home");
    let extension = home
        .path()
        .join(".config/homeboy/extensions/manifest-fixture");
    std::fs::create_dir_all(&extension).unwrap();
    std::fs::write(
        extension.join("manifest-fixture.json"),
        r#"{"name":"Manifest fixture","version":"1.0.0","lint":{"extension_script":"lint.sh"}}"#,
    )
    .unwrap();
    homeboy_test_support::write_executable(
        extension.join("lint.sh"),
        r#"#!/bin/sh
set -eu
cp "$HOMEBOY_LINT_CHANGED_FILES_FILE" "$HOME/observed-manifest"
cp "$HOMEBOY_COMPONENT_PATH/CHANGELOG.md" "$HOME/observed-changelog"
"#,
        0o755,
    )
    .unwrap();

    let repo = git::repo();
    let root = repo.path();
    std::fs::write(
        root.join("homeboy.json"),
        r#"{"id":"fixture","changelog_target":"CHANGELOG.md","extensions":{"manifest-fixture":{}}}"#,
    )
    .unwrap();
    git::commit_file(root, "CHANGELOG.md", "original\n", "initial changelog");
    git::commit_all(root, "configure lint fixture");
    let base = git::head(root);

    git::run(root, &["switch", "-c", "candidate"]);
    git::commit_file(root, "src/code.txt", "candidate\n", "change source");
    let candidate = git::head(root);
    git::run(root, &["switch", "main"]);
    git::commit_file(
        root,
        "CHANGELOG.md",
        "upstream release\n",
        "release on main",
    );
    git::run(root, &["merge", "--no-edit", "candidate"]);
    assert_eq!(
        git::output(
            root,
            &["diff", "--name-only", &format!("{base}...{candidate}")]
        ),
        "src/code.txt"
    );

    let lint = |diff_head: Option<&str>| {
        homeboy(home.path(), |command| {
            command
                .args([
                    "--placement",
                    "local",
                    "review",
                    "lint",
                    "fixture",
                    "--path",
                ])
                .arg(root)
                .args(["--changed-since", &base, "--ignore-baseline"])
                .env_remove("HOMEBOY_LINT_DIFF_HEAD");
            if let Some(diff_head) = diff_head {
                command.env("HOMEBOY_LINT_DIFF_HEAD", diff_head);
            }
        })
    };

    let manifest = home.path().join("observed-manifest");
    let observed_changelog = home.path().join("observed-changelog");
    let assert_scoped_lint = |diff_head, changelog| {
        let output = lint(diff_head);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::read_to_string(&manifest).unwrap(),
            "src/code.txt\n"
        );
        assert_eq!(
            std::fs::read_to_string(&observed_changelog).unwrap(),
            changelog
        );
        std::fs::remove_file(&manifest).unwrap();
    };
    assert_scoped_lint(Some(candidate.as_str()), "upstream release\n");

    git::run(root, &["switch", "candidate"]);
    // Local --changed-since includes uncommitted working-tree edits.
    std::fs::write(root.join("CHANGELOG.md"), "manual edit\n").unwrap();
    let dirty_rejection = lint(None);
    assert!(!dirty_rejection.status.success(), "{dirty_rejection:?}");
    assert!(
        String::from_utf8_lossy(&dirty_rejection.stdout)
            .contains("Changeset modifies the changelog (CHANGELOG.md)"),
        "{dirty_rejection:?}"
    );
    assert!(!manifest.exists(), "the guard must stop the lint runner");

    git::commit_all(root, "commit manual changelog edit");
    let candidate_with_changelog = git::head(root);
    let local_rejection = lint(None);
    git::run(root, &["switch", "main"]);
    let ci_rejection = lint(Some(&candidate_with_changelog));
    for rejected in [local_rejection, ci_rejection] {
        assert!(!rejected.status.success(), "{rejected:?}");
        assert!(
            String::from_utf8_lossy(&rejected.stdout)
                .contains("Changeset modifies the changelog (CHANGELOG.md)"),
            "{rejected:?}"
        );
    }
    assert!(!manifest.exists(), "the guard must stop the lint runner");
}

fn homeboy(home: &Path, configure: impl FnOnce(&mut Command)) -> Output {
    let mut command = Command::new(homeboy_bin());
    configure(&mut command);
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("HOMEBOY_NO_UPDATE_CHECK", "1")
        .output()
        .expect("run homeboy")
}

use homeboy_test_support::git::run as run_git;

fn homeboy_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_homeboy").expect("CARGO_BIN_EXE_homeboy"))
}
