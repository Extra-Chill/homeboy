use super::context::load_component;
use super::execution_dispatch::{execute_release_plan_step, ReleaseExecutionContext};
use super::types::{ReleaseOptions, ReleaseState, ReleaseStepStatus};
use std::path::Path;

fn fixture(locked: &str, newest: &str) -> (tempfile::TempDir, ReleaseOptions) {
    let temp = tempfile::tempdir().unwrap();
    let upstream = temp.path().join("upstream");
    let downstream = temp.path().join("downstream");
    std::fs::create_dir_all(&upstream).unwrap();
    std::fs::create_dir_all(&downstream).unwrap();
    homeboy_test_support::git::output(&upstream, &["init", "-q", "-b", "main"]);
    // Release steps run their own `git commit` without the fixture's `-c`
    // identity; CI runners have no global identity.
    homeboy_test_support::git::output(&upstream, &["config", "user.name", "Fixture"]);
    homeboy_test_support::git::output(&upstream, &["config", "user.email", "fixture@example.test"]);
    homeboy_test_support::git::output(&upstream, &["config", "commit.gpgsign", "false"]);
    std::fs::write(upstream.join("README"), "upstream").unwrap();
    homeboy_test_support::git::output(&upstream, &["add", "."]);
    homeboy_test_support::git::output(&upstream, &["commit", "-qm", "fix: upstream"]);
    homeboy_test_support::git::output(&upstream, &["tag", &format!("engine-v{locked}")]);
    if newest != locked {
        homeboy_test_support::git::output(&upstream, &["tag", &format!("engine-v{newest}")]);
    }
    let config = serde_json::json!({
        "id": "downstream", "type": "fixture", "release": {"refresh_dependencies": true},
        "version_targets": [{"file": "VERSION", "pattern": "([0-9]+\\.[0-9]+\\.[0-9]+)"}],
        "changelog_target": "CHANGELOG.md",
        "deps": {"provider": "fixture", "packages": [{"name": "fixture/engine", "manifest_section": "dependencies", "constraint": locked, "locked_version": locked}]},
        "dependency_stack": [{"upstream": "engine", "downstream": "downstream", "package": "fixture/engine", "source": {"repo": upstream, "prefix": "engine"},
            "update": format!("printf '{newest}\\n' > deps.lock; printf '{newest}\\n' > deps.manifest") }]
    });
    std::fs::write(
        downstream.join("homeboy.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    std::fs::write(downstream.join("VERSION"), "0.1.0\n").unwrap();
    std::fs::write(downstream.join("deps.lock"), locked).unwrap();
    std::fs::write(downstream.join("deps.manifest"), locked).unwrap();
    std::fs::write(
        downstream.join("CHANGELOG.md"),
        "# Changelog\n\n## [0.1.0] - 2026-01-01\n\n### Changed\n- Initial release\n",
    )
    .unwrap();
    homeboy_test_support::git::output(&downstream, &["init", "-q", "-b", "main"]);
    // Release steps run their own `git commit` without the fixture's `-c`
    // identity; CI runners have no global identity.
    homeboy_test_support::git::output(&downstream, &["config", "user.name", "Fixture"]);
    homeboy_test_support::git::output(
        &downstream,
        &["config", "user.email", "fixture@example.test"],
    );
    homeboy_test_support::git::output(&downstream, &["config", "commit.gpgsign", "false"]);
    homeboy_test_support::git::output(&downstream, &["add", "."]);
    homeboy_test_support::git::output(&downstream, &["commit", "-qm", "release: v0.1.0"]);
    homeboy_test_support::git::output(&downstream, &["tag", "v0.1.0"]);
    let options = ReleaseOptions {
        path_override: Some(downstream.display().to_string()),
        bump_type: "none".to_string(),
        dry_run: true,
        ..Default::default()
    };
    (temp, options)
}

// Exercises the real release commit boundary with two independently registered
// subdirectory components. No registry packages or network access are needed.
#[test]
fn subdirectory_release_commits_workspace_lockfile_without_staging_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut components = Vec::new();
    for name in ["a", "b"] {
        let path = root.join(format!("packages/{name}"));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("package.json"),
            format!(r#"{{"name":"fixture-{name}","version":"0.0.2"}}"#),
        )
        .unwrap();
        std::fs::write(path.join("homeboy.json"), serde_json::to_vec(&serde_json::json!({
            "id": name,
            "version_targets": [{"file": "package.json", "pattern": "\"version\"\\s*:\\s*\"([0-9.]+)\""}]
        })).unwrap()).unwrap();
        components.push(
            load_component(
                name,
                &ReleaseOptions {
                    path_override: Some(path.display().to_string()),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
    }
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"fixture-root","private":true,"workspaces":["packages/*"]}"#,
    )
    .unwrap();
    std::fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
    let npm = |cwd: &Path| {
        let output = std::process::Command::new("npm")
            .args([
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund",
                "--offline",
            ])
            .current_dir(cwd)
            .output()
            .expect("npm required for workspace regression");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    npm(root);
    homeboy_test_support::git::output(root, &["init", "-q", "-b", "main"]);
    homeboy_test_support::git::output(root, &["config", "user.name", "Fixture"]);
    homeboy_test_support::git::output(root, &["config", "user.email", "fixture@example.test"]);
    homeboy_test_support::git::output(root, &["config", "commit.gpgsign", "false"]);
    homeboy_test_support::git::output(root, &["add", "."]);
    homeboy_test_support::git::output(root, &["commit", "-qm", "fix: workspace fixture"]);

    // Model the provider-owned post-version-bump hook: update the manifest,
    // then let npm refresh the authoritative root lockfile from component A.
    std::fs::write(
        root.join("packages/a/package.json"),
        r#"{"name":"fixture-a","version":"0.1.0"}"#,
    )
    .unwrap();
    npm(Path::new(&components[0].local_path));
    let state = ReleaseState {
        version: Some("0.1.0".into()),
        ..Default::default()
    };
    let result = super::executor::run_git_commit(&components[0], "a", &state).unwrap();
    assert_eq!(result.status, ReleaseStepStatus::Success, "{result:?}");
    let committed =
        homeboy_test_support::git::output(root, &["show", "--format=", "--name-only", "HEAD"]);
    assert!(
        committed.lines().any(|line| line == "package-lock.json"),
        "{committed}"
    );
    assert!(
        committed
            .lines()
            .any(|line| line == "packages/a/package.json"),
        "{committed}"
    );
    assert!(homeboy_test_support::git::output(root, &["status", "--porcelain"]).is_empty());
    npm(Path::new(&components[1].local_path));
    assert!(
        homeboy_test_support::git::output(root, &["status", "--porcelain"]).is_empty(),
        "B hydration must not repair A's lockfile"
    );

    std::fs::write(root.join("packages/b/unrelated.txt"), "do not stage").unwrap();
    std::fs::write(root.join("packages/a/release.txt"), "release output").unwrap();
    let result = super::executor::run_git_commit(&components[0], "a", &state).unwrap();
    assert_eq!(result.status, ReleaseStepStatus::Success);
    let committed =
        homeboy_test_support::git::output(root, &["show", "--format=", "--name-only", "HEAD"]);
    assert!(!committed.contains("packages/b/"), "{committed}");
    assert!(
        homeboy_test_support::git::output(root, &["status", "--porcelain"])
            .contains("packages/b/unrelated.txt")
    );
}

fn tag_upstream_changelog(temp: &tempfile::TempDir, version: &str, changelog: &str) {
    use homeboy_test_support::git;

    let upstream = temp.path().join("upstream");
    // Read the configured nonstandard path from the tag, not from a registration.
    git::commit_file(
        &upstream,
        "homeboy.json",
        r#"{"changelog_target":"RELEASES.md"}"#,
        "chore: configure upstream changelog",
    );
    git::commit_file(&upstream, "RELEASES.md", changelog, "fix: upstream changes");
    git::run(&upstream, &["tag", "-f", &format!("engine-v{version}")]);
    git::commit_file(
        &upstream,
        "RELEASES.md",
        "## [1.0.3]\n- untagged rewrite\n",
        "fix: unreleased edit",
    );
}

#[test]
fn dependency_refresh_only_release_commits_manifest_lockfile_and_changelog() {
    let (temp, options) = fixture("1.0.0", "1.0.2");
    tag_upstream_changelog(
        &temp,
        "1.0.2",
        "## [Unreleased]\n- not shipped\n\n## [1.0.2]\n### Fixed\n- newest fix\n\n## [1.0.1]\n- intermediate fix\n\n## [1.0.0]\n- already installed\n",
    );
    let path = temp.path().join("downstream");
    let plan = super::planner::plan("downstream", &options).expect("refresh-only release plans");
    assert!(plan.enabled());
    assert!(plan
        .plan
        .steps
        .iter()
        .any(|s| s.kind == "deps.stack.refresh"));
    // Planning is a preview even for a real release.
    assert!(homeboy_test_support::git::output(&path, &["status", "--porcelain"]).is_empty());
    assert_eq!(
        std::fs::read_to_string(path.join("deps.lock")).unwrap(),
        "1.0.0"
    );
    let real_options = ReleaseOptions {
        dry_run: false,
        ..options
    };
    let real_plan = super::planner::plan("downstream", &real_options).unwrap();
    assert!(homeboy_test_support::git::output(&path, &["status", "--porcelain"]).is_empty());
    assert_eq!(
        plan.plan
            .steps
            .iter()
            .find(|s| s.kind == "deps.stack.refresh")
            .unwrap()
            .inputs,
        real_plan
            .plan
            .steps
            .iter()
            .find(|s| s.kind == "deps.stack.refresh")
            .unwrap()
            .inputs
    );
    let component = load_component("downstream", &real_options).unwrap();
    let mut context = ReleaseExecutionContext {
        component: &component,
        component_id: "downstream",
        options: &real_options,
        extensions: &[],
        roots: homeboy_core::paths::PathRoots::new(
            temp.path().join("config"),
            temp.path().join("data"),
            temp.path().join("artifacts"),
        ),
        state: ReleaseState::default(),
        publish_failed: false,
    };
    for step in &plan.plan.steps {
        if matches!(
            step.kind.as_str(),
            "deps.stack.refresh" | "changelog.finalize" | "version" | "git.commit"
        ) {
            let result = execute_release_plan_step(step, &mut context)
                .unwrap()
                .unwrap();
            assert_eq!(result.status, ReleaseStepStatus::Success, "{result:?}");
        }
    }
    let committed =
        homeboy_test_support::git::output(&path, &["show", "--format=", "--name-only", "HEAD"]);
    for file in ["deps.lock", "deps.manifest", "CHANGELOG.md", "VERSION"] {
        assert!(committed.lines().any(|line| line == file), "{committed}");
    }
    let changelog = homeboy_test_support::git::output(&path, &["show", "HEAD:CHANGELOG.md"]);
    assert!(
        changelog.contains(
            "### Changed\n- Update fixture/engine to 1.0.2\n  - newest fix\n  - intermediate fix\n"
        ),
        "{changelog}"
    );
    for excluded in ["not shipped", "already installed", "untagged rewrite"] {
        assert!(!changelog.contains(excluded), "{changelog}");
    }
    assert!(homeboy_test_support::git::output(&path, &["status", "--porcelain"]).is_empty());
}

fn planned_refresh_entry(plan: &super::types::ReleasePlan) -> String {
    let finalize = plan
        .plan
        .steps
        .iter()
        .find(|step| step.id == "changelog.finalize")
        .unwrap();
    finalize.inputs["entries"]["changed"][0]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn dependency_refresh_changelog_falls_back_and_warns_if_missing_at_tag() {
    let (temp, options) = fixture("1.0.0", "1.0.1");
    homeboy_test_support::git::commit_file(
        &temp.path().join("upstream"),
        "CHANGELOG.md",
        "## [1.0.1]\n- not present at tag\n",
        "fix: add changelog after tag",
    );
    let plan = super::planner::plan("downstream", &options).unwrap();
    assert!(plan.enabled());
    assert_eq!(
        planned_refresh_entry(&plan),
        "Update fixture/engine to 1.0.1"
    );
    assert!(
        plan.plan.warnings.iter().any(|warning| {
            warning.contains("Upstream changelog unavailable for fixture/engine (1.0.0 -> 1.0.1)")
                && warning.contains("no changelog found at engine-v1.0.1")
        }),
        "{:?}",
        plan.plan.warnings
    );
}

#[test]
fn dependency_refresh_changelog_caps_upstream_items_per_edge() {
    let (temp, options) = fixture("1.0.0", "1.0.1");
    let notes = (1..=12)
        .map(|i| format!("- change {i}\n"))
        .collect::<String>();
    tag_upstream_changelog(&temp, "1.0.1", &format!("## [1.0.1]\n{notes}"));
    let plan = super::planner::plan("downstream", &options).unwrap();
    let entry = planned_refresh_entry(&plan);
    let details = entry.lines().skip(1).collect::<Vec<_>>();
    assert_eq!(details.len(), 11, "{entry}");
    assert_eq!(details[0], "  - change 1");
    assert_eq!(details[9], "  - change 10");
    assert_eq!(details[10], "  - and 2 more");
}

#[test]
fn dependency_refresh_tests_refreshed_version_file_before_tag_only_release() {
    for fail_on_refresh in [false, true] {
        let (temp, options) = fixture("1.0.0", "1.0.1");
        let path = temp.path().join("downstream");
        let config_path = path.join("homeboy.json");
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        config["dependency_stack"][0]["lock"] =
            serde_json::json!({"kind": "version-file", "path": "deps.lock"});
        // Version-file refresh must not rely on these edge-local hooks.
        config["dependency_stack"][0]["test"] = serde_json::json!(["exit 99"]);
        config["dependency_stack"][0]["post_update"] = serde_json::json!(["exit 99"]);
        config["scripts"] = serde_json::json!({"test": [if fail_on_refresh {
            "test \"$(cat deps.lock)\" = 1.0.0"
        } else {
            "test \"$(cat deps.lock)\" = 1.0.0 || test \"$(cat deps.lock)\" = 1.0.1"
        }]});
        std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
        homeboy_test_support::git::output(&path, &["add", "."]);
        homeboy_test_support::git::output(&path, &["commit", "-qm", "fix: declare pin tests"]);
        let options = ReleaseOptions {
            dry_run: false,
            ..options
        };
        let plan = super::planner::plan("downstream", &options).unwrap();
        let steps = &plan.plan.steps;
        let position = |id: &str| steps.iter().position(|s| s.id == id).unwrap();
        assert!(position("preflight.test") < position("deps.stack.refresh"));
        assert!(position("deps.stack.refresh") < position("post_refresh.test"));
        for id in ["changelog.finalize", "version", "git.tag"] {
            assert!(position("post_refresh.test") < position(id));
        }
        assert_eq!(
            steps[position("post_refresh.test")].needs,
            ["deps.stack.refresh"]
        );
        assert!(steps[position("changelog.finalize")]
            .needs
            .contains(&"post_refresh.test".into()));
        assert!(!steps.iter().any(|s| s.kind == "package"));

        let component = load_component("downstream", &options).unwrap();
        let mut context = ReleaseExecutionContext {
            component: &component,
            component_id: "downstream",
            options: &options,
            extensions: &[],
            roots: homeboy_core::paths::PathRoots::new(
                temp.path().join("config"),
                temp.path().join("data"),
                temp.path().join("artifacts"),
            ),
            state: ReleaseState::default(),
            publish_failed: false,
        };
        let run = homeboy_core::execution::execute_plan_steps_filtered(
            steps,
            |step| {
                !matches!(
                    step.kind.as_str(),
                    "preflight.test"
                        | "deps.stack.refresh"
                        | "changelog.finalize"
                        | "version"
                        | "git.commit"
                        | "git.tag"
                )
            },
            |step| execute_release_plan_step(step, &mut context),
            super::execution_dispatch::release_step_is_show_stopper,
        )
        .unwrap();
        assert_eq!(run.stopped, fail_on_refresh);
        let post_test = run
            .results
            .iter()
            .find(|s| s.id == "post_refresh.test")
            .unwrap();
        assert_eq!(
            post_test.status,
            if fail_on_refresh {
                ReleaseStepStatus::Failed
            } else {
                ReleaseStepStatus::Success
            }
        );
        assert_eq!(
            homeboy_test_support::git::output(&path, &["tag", "--list", "v0.1.1"]).is_empty(),
            fail_on_refresh
        );
        if fail_on_refresh {
            assert_eq!(
                std::fs::read_to_string(path.join("VERSION")).unwrap(),
                "0.1.0\n"
            );
            assert!(!run
                .results
                .iter()
                .any(|s| s.id == "git.tag" && s.status == ReleaseStepStatus::Success));
        }
    }
}

#[test]
fn dependency_refresh_rejects_upstream_drift_before_mutating() {
    let (temp, options) = fixture("1.0.0", "1.0.1");
    let component = load_component("downstream", &options).unwrap();
    let preview = super::dependency_refresh::preview(&component).unwrap();
    homeboy_test_support::git::output(&temp.path().join("upstream"), &["tag", "engine-v1.0.2"]);
    let error =
        super::dependency_refresh::apply(&component, &serde_json::to_value(preview).unwrap())
            .unwrap_err();
    assert!(error.message.contains("changed since planning"));
    assert!(homeboy_test_support::git::output(
        &temp.path().join("downstream"),
        &["status", "--porcelain"]
    )
    .is_empty());
}

#[test]
fn dependency_refresh_current_leaves_plan_unchanged() {
    let (temp, options) = fixture("1.0.0", "1.0.0");
    let with = super::planner::plan("downstream", &options).unwrap();
    let path = temp.path().join("downstream");
    let config_path = path.join("homeboy.json");
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["release"]["refresh_dependencies"] = false.into();
    std::fs::write(config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let without = super::planner::plan("downstream", &options).unwrap();
    assert_eq!(
        serde_json::to_value(with).unwrap(),
        serde_json::to_value(without).unwrap()
    );
}

#[test]
fn dependency_refresh_breaking_and_unknown_release_pinned_versions() {
    for (newest, reason) in [
        ("2.0.0", "major version changes"),
        ("1.0.1", "could not be fetched"),
    ] {
        let (temp, options) = fixture("1.0.0", newest);
        let path = temp.path().join("downstream");
        if newest == "1.0.1" {
            homeboy_test_support::git::output(
                &temp.path().join("upstream"),
                &["tag", "-d", "engine-v1.0.0"],
            );
        }
        let assert_reports_skip = |warnings: &[String]| {
            assert!(
                warnings.iter().any(|warning| {
                    warning.contains(&format!(
                        "Skipped dependency refresh for fixture/engine (1.0.0 -> {newest})"
                    )) && warning.contains(reason)
                }),
                "{warnings:?}"
            );
        };
        let plan = super::planner::plan("downstream", &options).unwrap();
        assert!(
            !plan.enabled(),
            "skipped refresh alone must not trigger a release"
        );
        assert_reports_skip(&plan.plan.warnings);

        let remote = temp.path().join("remote.git");
        homeboy_test_support::git::output(
            temp.path(),
            &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
        );
        homeboy_test_support::git::output(
            &path,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        std::fs::write(path.join("fix.txt"), "unrelated fix\n").unwrap();
        homeboy_test_support::git::output(&path, &["add", "fix.txt"]);
        homeboy_test_support::git::output(&path, &["commit", "-qm", "fix: unrelated fix"]);
        homeboy_test_support::git::output(&path, &["push", "-u", "--tags", "origin", "main"]);
        let mut options = ReleaseOptions {
            bump_type: "patch".into(),
            dry_run: false,
            skip_checks: true,
            skip_deps_hydration: true,
            skip_github_release: true,
            ..options
        };
        options.bump_policy.bump_type_explicit = true;
        options.pipeline.skip_publish = true;
        let roots = homeboy_core::paths::PathRoots::new(
            temp.path().join("config"),
            temp.path().join("data"),
            temp.path().join("artifacts"),
        );
        let (plan, run, _) =
            super::orchestrator::run_with_plan(&roots, "downstream", &options).unwrap();
        assert_eq!(run.result.status, ReleaseStepStatus::Success, "{run:?}");
        assert_reports_skip(&run.result.warnings);
        assert!(!plan
            .plan
            .steps
            .iter()
            .any(|step| matches!(step.id.as_str(), "deps.stack.refresh" | "post_refresh.test")));
        for file in ["deps.lock", "deps.manifest"] {
            assert_eq!(
                homeboy_test_support::git::output(&remote, &["show", &format!("v0.1.1:{file}")]),
                "1.0.0"
            );
        }
        let changelog =
            homeboy_test_support::git::output(&remote, &["show", "v0.1.1:CHANGELOG.md"]);
        assert!(changelog.contains("unrelated fix"), "{changelog}");
        assert!(!changelog.contains("Update fixture/engine"), "{changelog}");
    }
}

#[test]
fn dependency_refresh_unresolvable_source_still_blocks_release() {
    let (temp, options) = fixture("1.0.0", "1.0.1");
    homeboy_test_support::git::output(
        &temp.path().join("upstream"),
        &["tag", "-d", "engine-v1.0.0", "engine-v1.0.1"],
    );
    let error = super::planner::plan("downstream", &options).unwrap_err();
    assert!(
        error.message.contains("fixture/engine unresolvable"),
        "{error:?}"
    );
}
