use serde_json::Value;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// A repository registered as a component, with this build on PATH for its
/// `homeboy` gate.
fn preflight_fixture() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    PathBuf,
    std::ffi::OsString,
) {
    let home = tempfile::tempdir().expect("home");
    let repository = tempfile::tempdir().expect("repository");
    let repo = repository.path().join("repo");
    initialize_git_repository(&repo);
    // The gate runs `homeboy`, so the submission must find this build on PATH.
    let path = std::env::join_paths(
        std::iter::once(homeboy_bin().parent().unwrap().to_path_buf()).chain(
            std::env::split_paths(&super::fake_pi::install(home.path(), "test model")),
        ),
    )
    .unwrap();
    let output = fixture_command(home.path(), &repo, &path)
        .args([
            "component",
            "create",
            "--local-path",
            repo.to_str().unwrap(),
        ])
        .output()
        .expect("register fixture repository");
    assert!(output.status.success(), "{output:?}");
    (home, repository, repo, path)
}

#[cfg(unix)]
#[test]
fn cook_preview_plans_dependency_setup_without_running_the_provider() {
    let (home, _repository, repo, path) = preflight_fixture();
    let extension = home.path().join(".config/homeboy/extensions/wordpress");
    let script = extension.join("scripts/deps/deps-runner.sh");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(
        extension.join("wordpress.json"),
        include_str!("../../extensions/wordpress/wordpress.json"),
    )
    .unwrap();
    homeboy_test_support::write_executable(
        &script,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "${0%/*}/invocations"
case "$1" in
  status) printf '%s\n' '{"package_manager":"wordpress","packages":[]}' ;;
  install-command) printf '%s\n' "{\"steps\":[{\"package_manager\":\"composer\",\"command\":[\"bash\",\"$0\",\"install\",\"composer\"]},{\"package_manager\":\"npm\",\"command\":[\"bash\",\"$0\",\"install\",\"npm\"]}]}" ;;
  *) exit 1 ;;
esac
"#,
        0o755,
    )
    .unwrap();
    for file in [
        "composer.json",
        "composer.lock",
        "package.json",
        "package-lock.json",
    ] {
        std::fs::write(repo.join(file), "{}\n").unwrap();
    }
    std::fs::write(repo.join("fixture.php"), "<?php\n").unwrap();
    run_homeboy(
        home.path(),
        ["component", "set", "repo", "--extension", "wordpress"],
    );
    let workspace = repo.with_file_name("candidate");
    for args in [
        vec!["add", "."],
        vec!["commit", "-qm", "dependency manifests"],
        vec![
            "worktree",
            "add",
            "-qb",
            "candidate",
            workspace.to_str().unwrap(),
        ],
    ] {
        let output = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let invocations = script.with_file_name("invocations");
    let output = fixture_command(home.path(), &workspace, &path)
        .args([
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--preview",
            "--to-worktree",
            workspace.to_str().unwrap(),
            "--repo",
            "repo",
            "--base",
            "main",
            "--prompt",
            "Inspect the checkout",
            "--no-finalize",
            "--gate-runner",
            "lab",
            "--verify",
            "true",
            "--verify",
            "test -f composer.json",
            "--verify",
            "test -f package.json",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{stderr}\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let preview: Value = serde_json::from_slice(&output.stdout).unwrap();
    let setup = &preview["data"]["resolved"]["dependency_setup"];
    let mut managers = setup["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step["action"] == "install")
        .map(|step| {
            assert_eq!(step["cwd"], ".", "{step}");
            assert_eq!(step["status"], "planned", "{step}");
            assert_eq!(
                step["argv"][1],
                "~/.config/homeboy/extensions/wordpress/scripts/deps/deps-runner.sh",
                "{step}"
            );
            step["provider_id"].as_str().unwrap()
        })
        .collect::<Vec<_>>();
    managers.sort_unstable();
    assert_eq!(managers, ["composer", "npm"], "{preview}");
    assert!(
        !invocations.exists(),
        "preview invoked deps-runner: {:?}",
        std::fs::read_to_string(invocations)
    );
}

fn fixture_command(
    home: &std::path::Path,
    repo: &std::path::Path,
    path: &std::ffi::OsStr,
) -> Command {
    let mut command = Command::new(homeboy_bin());
    command
        .current_dir(repo)
        .env("PATH", path)
        .env("HOME", home)
        .env("HOMEBOY_CONFIG_ROOT", home.join(".config/homeboy"))
        .env("HOMEBOY_DATA_DIR", home.join(".local/share/homeboy"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env_remove("HOMEBOY_CONFIG_ROOT")
        .env_remove("HOMEBOY_DATA_DIR")
        .env_remove("HOMEBOY_DAEMON_STATE_DIR")
        .env("HOMEBOY_NO_UPDATE_CHECK", "1");
    command
}

#[cfg(unix)]
#[test]
fn cook_reports_controller_behind_during_admission() {
    use homeboy_core::test_support::{HermeticTestContext, TestBinary};

    let context = HermeticTestContext::new();
    let repo = context.root().join("repo");
    initialize_git_repository(&repo);
    let path = super::fake_pi::install(context.home(), "test model");
    homeboy_test_support::write_executable(
        &context.home().join("bin/ssh"),
        r#"#!/bin/sh
case "$*" in
  *'self identity'*) printf '%s\n' '{"version":"999.0.0","git_commit":"abcdef0","git_dirty":false}' ;;
  *) exit 1 ;;
esac
"#,
        0o755,
    )
    .unwrap();

    super::runner_job_list::with_skewed_runner(&context, |runner, controller_id| {
        let run = |args: &[&str]| {
            context
                .command(TestBinary::HomeboyFixture)
                .current_dir(&repo)
                .env("PATH", &path)
                .env("HOMEBOY_CONTROLLER_ID", controller_id)
                .args(args)
                .output()
                .unwrap()
        };
        let read = |output: std::process::Output| -> Value {
            serde_json::Deserializer::from_slice(&output.stdout)
                .into_iter::<Value>()
                .last()
                .and_then(Result::ok)
                .unwrap_or_else(|| {
                    panic!(
                        "Expected JSON output: {}\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    )
                })
        };
        let receipt = read(run(&[
            "--runner",
            runner,
            "agent-task",
            "cook",
            "--goal",
            "Check admission",
            "--head",
            "fix/skew",
            "--repo",
            repo.to_str().unwrap(),
            "--base",
            "main",
            "--verify",
            "true",
            "--task-url",
            "https://github.com/example/repo/issues/1",
        ]));
        let status = receipt["cook_id"].as_str().map(|cook_id| {
            read(run(&[
                "--placement",
                "local",
                "agent-task",
                "status",
                cook_id,
                "--json",
            ]))
        });
        let _ = run(&["daemon", "stop"]);
        assert_eq!(receipt["status"], "pending_resource_admission", "{receipt}");
        let reason = receipt["waiting_for"].as_str().unwrap_or_default();
        assert_eq!(
            reason,
            format!(
                "controller {} is behind runner {runner} 999.0.0; run `homeboy upgrade`",
                env!("CARGO_PKG_VERSION")
            ),
            "{receipt}"
        );
        let status = status.expect("Cook id");
        assert_eq!(status["data"]["waiting_for"], reason, "{status}");
    });
}

const UNRUNNABLE_GATE: &str = "homeboy review test missing-preflight-component";

fn assert_unrunnable_gate_refusal(text: &str) {
    assert!(
        text.contains("cannot run in the gate environment"),
        "{text}"
    );
    assert!(
        text.contains("Declare a gate that runs from the repository itself"),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn cook_explicit_base_must_exist_on_origin() {
    let (home, repository, repo, path) = preflight_fixture();
    let origin = repository.path().join("origin.git");
    let upstream = repository.path().join("upstream.git");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        output.stdout
    };
    for (name, remote) in [("origin", &origin), ("upstream", &upstream)] {
        let remote = remote.to_str().unwrap();
        git(&["init", "--quiet", "--bare", "--initial-branch=main", remote]);
        git(&["remote", "add", name, remote]);
    }
    git(&["branch", "trunk"]);
    git(&["push", "--quiet", "origin", "main", "trunk"]);
    git(&["push", "--quiet", "upstream", "trunk"]);
    // Even a stale tracking ref for the exact name isn't authoritative.
    git(&["update-ref", "refs/remotes/origin/upstream/trunk", "HEAD"]);
    let worktrees = git(&["worktree", "list", "--porcelain"]);
    let run_id = "cook-base-admission";
    let data = home.path().join(".local/share/homeboy");
    let store = homeboy_agents::agent_task_lifecycle::AgentTaskLifecycleStore::new(
        homeboy_core::paths::PathRoots::new(
            home.path().join(".config/homeboy"),
            data.clone(),
            data.join("artifacts"),
        ),
    );
    let cook = |base: &str, mode: &[&str]| {
        fixture_command(home.path(), &repo, &path)
            .args([
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--goal",
                "Check base admission",
                "--head",
                "fix/base-admission",
                "--repo",
                repo.to_str().unwrap(),
                "--base",
                base,
                "--verify",
                "true",
                "--run-id",
                run_id,
            ])
            .args(mode)
            .output()
            .expect("run Cook")
    };
    for mode in [&["--preview"][..], &["--wait"], &[]] {
        let output = cook("upstream/trunk", mode);
        assert!(!output.status.success(), "{mode:?}: {output:?}");
        let result: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{mode:?}: {error}: {output:?}"));
        let error = &result["diagnostics"];
        assert_eq!(error["code"], "validation.invalid_argument", "{result}");
        assert_eq!(error["details"]["field"], "base", "{result}");
        let message = error["message"].as_str().unwrap();
        assert!(
            message.contains("Branches on origin: main, trunk"),
            "{message}"
        );
        assert!(message.contains("--base trunk"), "{message}");
        assert!(
            !store.record_exists_readonly(run_id).unwrap(),
            "{mode:?} created a Cook record"
        );
        assert_eq!(git(&["worktree", "list", "--porcelain"]), worktrees);
    }
    let preview = cook("trunk", &["--preview"]);
    assert!(preview.status.success(), "{preview:?}");
    assert!(
        !store.record_exists_readonly(run_id).unwrap(),
        "preview created a Cook record"
    );
    let _submitted = super::submitted_cook::SubmittedCook {
        cook_id: run_id,
        repo: &repo,
        command: || fixture_command(home.path(), &repo, &path),
    };
    let submit = cook("trunk", &[]);
    assert!(submit.status.success(), "{submit:?}");
    assert!(
        store.record_exists_readonly(run_id).unwrap(),
        "valid submission was not admitted"
    );
}

#[cfg(unix)]
#[test]
fn cook_validates_before_recording_and_returns_before_admission() {
    let (home, _repository, repo, path) = preflight_fixture();
    let command = || fixture_command(home.path(), &repo, &path);
    let gate = home.path().join("admission.gate");
    let submit = |id: &str, verify: &str, mode: &[&str]| {
        command()
            .env("HOMEBOY_TEST_COOK_ADMISSION_GATE", &gate)
            .args([
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--run-id",
                id,
                "--repo",
                repo.to_str().unwrap(),
                "--head",
                "fix/preflight",
                "--base",
                "main",
                "--backend",
                "pi",
                "--prompt",
                "Check preflight",
                "--no-finalize",
                "--verify",
                verify,
            ])
            .args(mode)
            .output()
            .expect("Cook submission")
    };
    let status = |id: &str| {
        command()
            .args(["agent-task", "status", id])
            .output()
            .unwrap()
    };
    let preview = submit("preview-cook", UNRUNNABLE_GATE, &["--preview"]);
    let rejected = submit("rejected-cook", UNRUNNABLE_GATE, &[]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(!rejected.status.success(), "{text}");
    assert_unrunnable_gate_refusal(&text);
    assert!(!preview.status.success(), "{preview:?}");
    let error = |output: &std::process::Output| {
        let result: Value = serde_json::from_slice(&output.stdout).expect("error JSON");
        result["diagnostics"]["message"]
            .as_str()
            .expect("error message")
            .to_owned()
    };
    assert_eq!(error(&rejected), error(&preview));
    assert!(!status("preview-cook").status.success());
    assert!(!status("rejected-cook").status.success());

    let _submitted = super::submitted_cook::SubmittedCook {
        cook_id: "queued-cook",
        repo: &repo,
        command,
    };
    let accepted = submit("queued-cook", "true", &[]);
    let snapshot = status("queued-cook");
    // Cancelling a worker held at the gate takes much longer.
    std::fs::write(gate.with_extension("release"), "").unwrap();
    assert!(accepted.status.success(), "{accepted:?}");
    let receipt: Value = serde_json::from_slice(&accepted.stdout).expect("one JSON receipt");
    assert_eq!(receipt["run_id"], "queued-cook");
    assert_eq!(receipt["state"], "queued");
    assert_eq!(receipt["waiting_for"], "admission_step");
    assert!(receipt["reason"]
        .as_str()
        .is_some_and(|text| !text.is_empty()));
    assert!(snapshot.status.success(), "{snapshot:?}");
    let snapshot: Value = serde_json::from_slice(&snapshot.stdout).expect("status JSON");
    assert_eq!(snapshot["data"]["state"], "queued", "{snapshot}");
    assert_eq!(snapshot["data"]["waiting_for"], receipt["waiting_for"]);
    assert_eq!(snapshot["data"]["reason"], receipt["reason"]);
}

#[test]
fn cook_batch_plan_only_envelope_disclaims_admission() {
    let (home, _repository, repo, path) = preflight_fixture();
    let output = fixture_command(home.path(), &repo, &path)
        .args([
            "--placement",
            "local",
            "agent-task",
            "fanout",
            "cook-batch",
            "--repo",
            repo.to_str().unwrap(),
            "--verify",
            "true",
            "https://github.com/Extra-Chill/homeboy/issues/1",
            "https://github.com/Extra-Chill/homeboy/issues/2",
        ])
        .output()
        .expect("compile batch without --run-plan");
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).expect("JSON envelope");
    let summary = "Plan only: nothing admitted. Re-run with --run-plan to start 2 cooks.";
    assert_eq!(
        serde_json::json!({
            "success": result["success"],
            "exit_code": result["exit_code"],
            "status": result["status"],
            "admitted": result["admitted"],
            "summary": result["summary"],
            "data": {
                "status": result["data"]["status"],
                "mode": result["data"]["mode"],
                "children": result["data"]["children"],
                "workflow_id": result["data"]["workflow"]["id"],
            },
        }),
        serde_json::json!({
            "success": true,
            "exit_code": 0,
            "status": "plan_only",
            "admitted": false,
            "summary": summary,
            "data": {
                "status": "plan_only",
                "mode": "preview",
                "children": 2,
                "workflow_id": "cook-batch",
            },
        }),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.lines().any(|line| line == summary), "{stderr}");
}

#[test]
fn cook_batch_plan_only_compact_help_shows_how_to_admit() {
    let output = Command::new(homeboy_bin())
        .args(["agent-task", "fanout", "cook-batch", "--help"])
        .output()
        .expect("cook-batch compact help");
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(
        help.contains("Usage: homeboy agent-task fanout cook-batch [OPTIONS] [--run-plan]"),
        "{help}"
    );
    assert!(
        help.contains("homeboy agent-task fanout cook-batch --run-plan --repo REPO"),
        "{help}"
    );
    assert!(help.contains("admits nothing"), "{help}");
}

/// #19514: a cook-batch admits its workflow instance before any gate
/// preflight runs. Preview runs no gate preflight; the admitted instance runs
/// it as its own `preflight` step, so a failing gate leaves a persisted
/// instance whose `preflight` step failed and whose children never started.
#[cfg(unix)]
#[test]
fn cook_batch_admits_its_instance_before_gate_preflight() {
    let (home, _repository, repo, path) = preflight_fixture();
    let batch = |mode: &str| {
        let output = fixture_command(home.path(), &repo, &path)
            .args([
                "--placement",
                "local",
                "agent-task",
                "fanout",
                "cook-batch",
                "--repo",
                repo.to_str().unwrap(),
                "--base",
                "main",
                "--verify",
                UNRUNNABLE_GATE,
                mode,
                "https://github.com/Extra-Chill/homeboy/issues/17283",
            ])
            .output()
            .expect("cook-batch submission");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{mode}: {text}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap_or_else(|_| panic!("{text}"))
    };

    let preview = batch("--preview");
    assert_eq!(preview["data"]["mode"], "preview", "{preview}");
    assert_eq!(
        preview["data"]["workflow"]["steps"][0]["id"], "preflight",
        "{preview}"
    );

    let admitted = batch("--run-plan");
    let instance = admitted["data"]["instance"]
        .as_str()
        .unwrap_or_else(|| panic!("instance id printed at admission: {admitted}"))
        .to_string();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let finished = loop {
        let output = fixture_command(home.path(), &repo, &path)
            .args(["runs", "show", &instance])
            .output()
            .expect("runs show");
        let view: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        let status = view["data"]["status"].as_str().unwrap_or_default();
        if !status.is_empty() && !matches!(status, "pending" | "running") {
            break view;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "persisted instance {instance} finished: {view}"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    };
    let _ = fixture_command(home.path(), &repo, &path)
        .args(["daemon", "stop"])
        .status();
    let steps = &finished["data"]["steps"];
    assert_eq!(steps["preflight"]["outcome"], "failed", "{finished}");
    assert_unrunnable_gate_refusal(steps["preflight"]["error"].as_str().unwrap_or_default());
    assert_eq!(steps["cook"]["outcome"], "skipped", "{finished}");
    assert!(
        !home
            .path()
            .join(".local/share/homeboy/agent-task-runs")
            .exists(),
        "no child Cook runs before the batch preflight passes: {finished}"
    );
}

#[cfg(unix)]
#[test]
fn cook_previews_stacked_pr_on_its_own_base() {
    let home = tempfile::tempdir().expect("home");
    let repository = tempfile::tempdir().expect("repository");
    let repo = repository.path().join("fixture");
    initialize_git_repository(&repo);
    // The stack lives on origin: main <- feature/parent <- feature/child.
    let origin = repository.path().join("origin.git");
    let origin_path = origin.to_str().unwrap();
    for args in [
        vec!["init", "--quiet", "--bare", origin_path],
        vec![
            "-C",
            repo.to_str().unwrap(),
            "remote",
            "add",
            "origin",
            origin_path,
        ],
        vec!["-C", repo.to_str().unwrap(), "branch", "feature/parent"],
        vec!["-C", repo.to_str().unwrap(), "branch", "feature/child"],
        vec![
            "-C",
            repo.to_str().unwrap(),
            "push",
            "--quiet",
            "origin",
            "--all",
        ],
        vec!["-C", repo.to_str().unwrap(), "fetch", "--quiet", "origin"],
    ] {
        let output = Command::new("git").args(&args).output().expect("git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }
    let path = super::fake_pi::install(home.path(), "test model");
    homeboy_test_support::write_executable(
        &home.path().join("bin/gh"),
        r#"#!/bin/sh
case "$1 $2" in
  'pr view') printf '%s' '{"baseRefName":"feature/parent","headRefName":"feature/child"}' ;;
  'api repos/example/fixture/pulls/42') printf '%s' '{"base":{"ref":"feature/parent","repo":{"default_branch":"main"}},"head":{"ref":"feature/child"}}' ;;
  *) exit 99 ;;
esac
"#,
        0o755,
    )
    .expect("fake GitHub CLI");

    // A stacked PR is reworked on its own base; an explicit --base naming
    // another branch is refused with both names (#20477).
    for base in [None, Some("main")] {
        let mut command = Command::new(homeboy_bin());
        command
            .current_dir(&repo)
            .env("PATH", &path)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("XDG_DATA_HOME", home.path().join(".local/share"))
            .env("HOMEBOY_NO_UPDATE_CHECK", "1")
            .args([
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--repo",
                repo.to_str().unwrap(),
                "--task-url",
                "https://github.com/example/fixture/pull/42",
                "--prompt",
                "Update the child PR",
                "--no-finalize",
                "--preview",
            ]);
        if let Some(base) = base {
            command.args(["--base", base]);
        }
        let output = command.output().expect("run Cook preview");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if base.is_some() {
            assert!(!output.status.success(), "{text}");
            assert!(
                text.contains("--base main does not match pull request https://github.com/example/fixture/pull/42's base feature/parent"),
                "{text}"
            );
        } else {
            assert!(output.status.success(), "{text}");
            assert!(
                text.contains("Route: rework PR #42 on base feature/parent"),
                "{text}"
            );
            assert!(!text.contains("not the default branch"), "{text}");
        }
    }
}

#[test]
fn unresolved_backend_preview_binds_stable_replay_lifecycle_without_mutation() {
    let home = tempfile::tempdir().expect("home");
    let output_dir = tempfile::tempdir().expect("output directory");
    let output_path = output_dir.path().join("preview.json");
    let path = super::fake_pi::install(home.path(), "test model");
    let repository = tempfile::tempdir().expect("repository");
    let repo = repository.path().join("repo");
    initialize_git_repository(&repo);
    let output = Command::new(homeboy_bin())
        .current_dir(&repo)
        .env("PATH", path)
        .args([
            "agent-task",
            "cook",
            "--repo",
            repo.to_str().unwrap(),
            "--task-url",
            "https://github.com/Extra-Chill/homeboy/issues/13490",
            "--head",
            "fix/13490-cook-preview-lifecycle-chubes",
            "--base",
            "main",
            "--goal",
            "Fix Cook preview lifecycle",
            "--verify",
            "cargo test -p homeboy-cli",
            "--preview",
            "--output",
            output_path.to_str().expect("output path"),
        ])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("HOMEBOY_NO_UPDATE_CHECK", "1")
        .output()
        .expect("run Cook preview");

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value =
        serde_json::from_slice(&std::fs::read(&output_path).expect("preview output"))
            .expect("preview JSON");
    assert_eq!(envelope["schema"], "homeboy/command-result/v3");
    assert_eq!(envelope["command"], "agent-task");
    assert_eq!(envelope["operation"], "cook");
    assert_eq!(envelope["success"], true);
    let preview = &envelope["data"];
    assert_eq!(preview["schema"], "homeboy/agent-task-cook-preview/v1");
    assert_eq!(preview["mutates"], false);
    assert!(
        !output_dir
            .path()
            .join(".preview.json.homeboy-cook-output.lock")
            .exists(),
        "preview must not create a Cook output lease"
    );
    assert_eq!(preview["resolved"]["provider"]["backend"], "pi");

    let replay = preview["replay_argv"]
        .as_array()
        .expect("preview replay argv");
    assert!(
        !replay_has_flag(replay, "--run-id"),
        "preview Replay must not inject a generated --run-id: {replay:?}"
    );
    assert!(
        !replay_has_flag(replay, "--attempt-run-id"),
        "preview Replay must not inject a generated --attempt-run-id: {replay:?}"
    );

    assert_eq!(
        std::fs::read_dir(home.path())
            .expect("read isolated home")
            .count(),
        1,
        "preview must leave only the fake Pi bin directory"
    );
}

#[test]
fn cook_preview_requires_no_gate_and_emits_one_json_document() {
    let home = tempfile::tempdir().expect("home");
    let output_dir = tempfile::tempdir().expect("output directory");
    let output_path = output_dir.path().join("preview.json");
    let path = super::fake_pi::install(home.path(), "test model");
    let repository = tempfile::tempdir().expect("repository");
    let repo = repository.path().join("repo");
    initialize_git_repository(&repo);
    let preview = |extra: &[&str]| {
        Command::new(homeboy_bin())
            .current_dir(&repo)
            .env("PATH", &path)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("XDG_DATA_HOME", home.path().join(".local/share"))
            .env("HOMEBOY_NO_UPDATE_CHECK", "1")
            .args([
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--preview",
                "--repo",
                repo.to_str().unwrap(),
                "--head",
                "fix/preview-routing",
                "--base",
                "main",
                "--backend",
                "pi",
                "--prompt",
                "Inspect the preview route.",
            ])
            .args(extra)
            .output()
            .expect("run Cook preview")
    };

    let output = preview(&[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stderr.contains("cook_preview_progress"), "{stderr}");
    let envelope: Value = serde_json::from_str(&stdout).expect("one JSON document on stdout");
    assert_eq!(envelope["schema"], "homeboy/command-result/v3");
    assert_eq!(envelope["command"], "agent-task");
    assert_eq!(envelope["operation"], "cook");
    assert_eq!(envelope["success"], true);
    assert_eq!(
        envelope["data"]["schema"],
        "homeboy/agent-task-cook-preview/v1"
    );
    let resolved = &envelope["data"]["resolved"];
    assert_eq!(resolved["placement"]["selected"], "local");
    assert_eq!(resolved["provider"]["backend"], "pi");
    assert!(resolved["workspace"]["capacity"].is_object(), "{resolved}");
    let warning = resolved["gates"]["missing_gate_warning"]
        .as_str()
        .expect("missing gate warning");
    assert!(warning.contains("requires at least one deterministic --verify"));

    let human = preview(&["--human", "--output", output_path.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(human.status.success(), "{stdout}");
    assert!(stdout.starts_with("Cook preview"), "{stdout}");
    assert!(stdout.contains(&format!("Warning: {warning}")), "{stdout}");
    let file: Value = serde_json::from_slice(&std::fs::read(&output_path).expect("preview output"))
        .expect("preview output JSON");
    assert_eq!(
        file["data"]["resolved"]["gates"]["missing_gate_warning"],
        warning
    );
    assert!(file["presentation"]["stdout"].is_string(), "{file}");
}

#[test]
fn cook_preview_lists_file_and_injected_gate_sources() {
    let home = tempfile::tempdir().expect("home");
    let path = super::fake_pi::install(home.path(), "test model");
    let repository = tempfile::tempdir().expect("repository");
    let repo = repository.path().join("repo");
    initialize_git_repository(&repo);
    std::fs::write(
        repo.join("homeboy.json"),
        r#"{"id":"repo","scripts":{"lint":["true"]}}"#,
    )
    .expect("write component manifest");
    run_homeboy(
        home.path(),
        [
            "component",
            "create",
            "--local-path",
            repo.to_str().unwrap(),
        ],
    );
    std::fs::write(repo.join("gate.sh"), "cargo fmt --check\n: second-line\n")
        .expect("write verification program");
    std::fs::write(repo.join("private-gate.sh"), "echo private-gate-body\n")
        .expect("write private verification program");
    std::fs::write(repo.join("acceptance.sh"), "test -f accepted\n")
        .expect("write acceptance program");
    let output_dir = tempfile::tempdir().expect("output directory");
    let output_path = output_dir.path().join("preview.json");
    let preview = |extra: &[&str]| -> (String, Value) {
        let output = Command::new(homeboy_bin())
            .current_dir(&repo)
            .env("PATH", &path)
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("XDG_DATA_HOME", home.path().join(".local/share"))
            .env("HOMEBOY_NO_UPDATE_CHECK", "1")
            .args([
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--preview",
                "--human",
                "--repo",
                "repo",
                "--head",
                "fix/gate-preview",
                "--base",
                "main",
                "--backend",
                "pi",
                "--prompt",
                "List the gate sources.",
                "--verify-file",
                "gate.sh",
            ])
            .args(extra)
            .arg("--output")
            .arg(&output_path)
            .output()
            .expect("run Cook preview");
        let stdout = String::from_utf8(output.stdout).expect("preview stdout");
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json = serde_json::from_slice(&std::fs::read(&output_path).expect("preview output"))
            .expect("preview JSON");
        (stdout, json)
    };

    let (human, json) = preview(&[]);
    let gates = &json["data"]["resolved"]["gates"];
    let entries = gates["entries"].as_array().expect("gate list");
    assert_eq!(gates["public"], 2);
    assert_eq!(gates["private"], 0);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["source"], "homeboy-injected");
    assert!(entries[0]["command"]
        .as_str()
        .unwrap()
        .contains("review lint repo"));
    assert_eq!(
        entries[1],
        serde_json::json!({
            "visibility": "public", "source": "verify-file", "label": "gate.sh",
            "path": "gate.sh", "first_line": "cargo fmt --check",
        })
    );

    assert!(
        human.contains("Gates: 2 public, 0 private\n  homeboy-injected:"),
        "{human}"
    );
    assert!(
        human.contains("\n  verify-file: gate.sh: cargo fmt --check\n"),
        "{human}"
    );
    assert!(!human.contains("second-line"), "{human}");

    let (_, json) = preview(&[
        "--private-verify-file",
        "private-gate.sh",
        "--repro",
        "false",
    ]);
    let gates = &json["data"]["resolved"]["gates"];
    assert_eq!(gates["public"], 3);
    assert_eq!(gates["private"], 1);
    assert_eq!(
        gates["entries"][2],
        serde_json::json!({
            "visibility": "public", "source": "repro", "label": "false", "command": "false",
        })
    );
    assert_eq!(
        gates["entries"][3],
        serde_json::json!({
            "visibility": "private", "source": "private-verify-file",
        })
    );
    assert!(!json.to_string().contains("private-gate"), "{json}");
}

#[test]
fn stdin_prompt_preview_declares_replay_requirement() {
    let home = tempfile::tempdir().expect("home");
    let path = super::fake_pi::install(home.path(), "test model");
    let repository = tempfile::tempdir().expect("repository");
    let repo = repository.path().join("repo");
    initialize_git_repository(&repo);
    let output_dir = tempfile::tempdir().expect("output directory");
    let output_path = output_dir.path().join("preview.json");
    let mut command = Command::new(homeboy_bin());
    command.env("PATH", path).current_dir(&repo);
    command
        .args([
            "agent-task",
            "cook",
            "--repo",
            repo.to_str().unwrap(),
            "--task-url",
            "https://github.com/Extra-Chill/homeboy/issues/13490",
            "--head",
            "fix/13490-cook-preview-lifecycle-chubes",
            "--base",
            "main",
            "--verify",
            "cargo test -p homeboy-cli",
            "--prompt",
            "-",
            "--preview",
            "--output",
            output_path.to_str().expect("output path"),
        ])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("HOMEBOY_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("run Cook preview");
    child
        .stdin
        .take()
        .expect("preview stdin")
        .write_all(b"Fix the preview replay contract.\n")
        .expect("write preview prompt");
    let output = child.wait_with_output().expect("wait for Cook preview");

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let preview: Value =
        serde_json::from_slice(&std::fs::read(&output_path).expect("preview output"))
            .expect("preview JSON");
    let replay = preview["data"]["replay_argv"]
        .as_array()
        .expect("preview replay argv");
    assert!(
        replay
            .windows(2)
            .any(|pair| pair[0] == "--prompt" && pair[1] == "-"),
        "stdin source remains explicit in the replay: {replay:?}"
    );
    assert!(
        preview["data"]["replay_requires"]
            .as_array()
            .expect("preview replay requirements")
            .iter()
            .any(|requirement| requirement
                == "replay requires the original non-empty prompt on stdin for `--prompt -`"),
        "stdin replay requirement is explicit: {preview}"
    );
}

#[test]
fn unscoped_preview_uses_the_primary_component_despite_missing_project_shadows() {
    for projects in [
        ["shadow-first", "shadow-second"],
        ["shadow-second", "shadow-first"],
    ] {
        let home = tempfile::tempdir().expect("home");
        let repository = tempfile::tempdir().expect("repository");
        let primary = repository.path().join("primary");
        initialize_git_repository(&primary);

        run_homeboy(
            home.path(),
            [
                "component",
                "create",
                "--local-path",
                primary.to_str().expect("primary path"),
            ],
        );
        run_homeboy(
            home.path(),
            [
                "component",
                "set",
                "primary",
                "--json",
                r#"{"aliases":["primary-alias"],"remote_url":"https://github.com/example/primary-repository.git"}"#,
            ],
        );
        for project in projects {
            let shadow = repository.path().join(project);
            std::fs::create_dir_all(&shadow).expect("create project shadow");
            std::fs::write(shadow.join("homeboy.json"), r#"{"id":"primary"}"#)
                .expect("write project shadow component");
            run_homeboy(home.path(), ["project", "create", project]);
            run_homeboy(
                home.path(),
                [
                    "project",
                    "components",
                    "set",
                    project,
                    "--json",
                    &format!(
                        r#"[{{"id":"primary","local_path":"{}"}}]"#,
                        shadow.display()
                    ),
                ],
            );
            std::fs::remove_file(shadow.join("homeboy.json"))
                .expect("remove project shadow component");
            std::fs::remove_dir(shadow).expect("remove project shadow");
        }

        for repo in ["primary", "primary-alias", "primary-repository"] {
            let output_path = home.path().join("preview.json");
            let output = Command::new(homeboy_bin())
                .args([
                    "agent-task",
                    "cook",
                    "--repo",
                    repo,
                    "--task-url",
                    "https://example.test/issues/14591",
                    "--head",
                    "fix/14591-primary-selection",
                    "--base",
                    "main",
                    "--backend",
                    "fixture",
                    "--prompt",
                    "Preserve the primary component selection.",
                    "--preview",
                    "--no-finalize",
                    "--output",
                    output_path.to_str().expect("output path"),
                ])
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path().join(".config"))
                .env("XDG_DATA_HOME", home.path().join(".local/share"))
                .env("HOMEBOY_NO_UPDATE_CHECK", "1")
                .output()
                .expect("run Cook preview");

            assert_eq!(
                output.status.code(),
                Some(0),
                "repo {repo}; stdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let preview: Value =
                serde_json::from_slice(&std::fs::read(&output_path).expect("preview output"))
                    .expect("preview JSON");
            assert_eq!(
                preview["data"]["resolved"]["repository_identity"]["component_cwd"],
                "."
            );
            assert_eq!(
                preview["data"]["resolved"]["repository_identity"]["component_id"],
                "primary"
            );
        }
    }
}

fn run_homeboy<I, S>(home: &std::path::Path, args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let output = Command::new(homeboy_bin())
        .args(args)
        .env("HOME", home)
        .env("HOMEBOY_CONFIG_ROOT", home.join(".config/homeboy"))
        .env("HOMEBOY_DATA_DIR", home.join(".local/share/homeboy"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("HOMEBOY_NO_UPDATE_CHECK", "1")
        .output()
        .expect("run Homeboy setup command");
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(super) fn initialize_git_repository(path: &std::path::Path) {
    std::fs::create_dir_all(path).expect("create primary repository");
    for args in [
        vec!["init", "--quiet"],
        vec!["config", "user.email", "fixture@example.test"],
        vec!["config", "user.name", "Fixture"],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(path)
            .output()
            .expect("run git setup");
        assert!(output.status.success(), "git setup failed");
    }
    std::fs::write(path.join("README.md"), "fixture\n").expect("write fixture");
    let output = Command::new("git")
        .args(["add", "README.md"])
        .current_dir(path)
        .output()
        .expect("stage fixture");
    assert!(output.status.success(), "stage fixture failed");
    let output = Command::new("git")
        .args(["commit", "--quiet", "-m", "fixture"])
        .current_dir(path)
        .output()
        .expect("commit fixture");
    assert!(output.status.success(), "commit fixture failed");
    let output = Command::new("git")
        .args(["branch", "-M", "main"])
        .current_dir(path)
        .output()
        .expect("name fixture branch");
    assert!(output.status.success(), "name fixture branch failed");
}

#[cfg(unix)]
#[test]
fn cook_ship_rearms_after_feedback() {
    use homeboy::core::test_support::{HermeticTestContext, TestBinary};
    use serde_json::json;
    use std::time::{Duration, Instant};

    let context = HermeticTestContext::new();
    let source = context.root().join("ship-source");
    initialize_git_repository(&source);
    let origin = context.home().join("origin.git");
    let worktree = context.root().join("ship-worktree");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&source)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "--bare", origin.to_str().unwrap()]);
    let remote = "https://github.com/example/ship-fixture.git";
    git(&["remote", "add", "origin", remote]);
    git(&["push", origin.to_str().unwrap(), "main"]);
    git(&[
        "worktree",
        "add",
        "-b",
        "cook/ship",
        worktree.to_str().unwrap(),
        "main",
    ]);
    let path = super::fake_pi::offline_github(context.home());
    let git_program = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .expect("git executable");
    homeboy_test_support::write_executable(
        &context.home().join("bin/git"),
        format!(r#"#!/bin/sh
case " $* " in
  *' push '*|*' fetch '*|*' ls-remote '*) exec {git_program:?} -c 'url.{origin}.insteadOf={remote}' "$@" ;;
  *) exec {git_program:?} "$@" ;;
esac
"#, origin = origin.display()),
        0o755,
    ).unwrap();
    homeboy_test_support::write_executable(
        &context.home().join("bin/gh"),
        r#"#!/bin/sh
set -eu
url=https://github.com/example/ship-fixture/pull/1
origin="$HOME/origin.git"
[ "$1" != --version ] || exit 0
case "$1 $2" in
  'auth status') exit 0 ;;
  'repo view') echo '{"nameWithOwner":"example/ship-fixture","defaultBranchRef":{"name":"main"}}' ;;
  'pr list')
    if [ -f "$HOME/published" ]; then
      printf '[{"number":1,"title":"feat: exercise automatic landing","url":"%s","state":"OPEN","isDraft":true,"baseRefName":"main","headRefName":"cook/ship"}]\n' "$url"
    else echo '[]'; fi ;;
  'pr create') touch "$HOME/published"; echo "$url" ;;
  'api -X') [ "$3" = PATCH ]; printf '{"html_url":"%s","number":1}\n' "$url" ;;
  'pr view')
    test -f "$HOME/published"
    head=$(git --git-dir="$origin" rev-parse refs/heads/cook/ship)
    printf '{"number":1,"title":"feat: exercise automatic landing","body":"fixture","url":"%s","state":"OPEN","isDraft":true,"headRefName":"cook/ship","baseRefName":"main","headRefOid":"%s","headRepository":{"name":"ship-fixture","nameWithOwner":"example/ship-fixture"},"headRepositoryOwner":{"login":"example"},"mergeStateStatus":"CLEAN","statusCheckRollup":[{"name":"ci","status":"IN_PROGRESS"}]}\n' "$url" "$head" ;;
  'api repos/example/ship-fixture/compare/'*)
    printf '{"base_commit":{"sha":"%s"},"behind_by":0}\n' "$(git --git-dir="$origin" rev-parse refs/heads/main)" ;;
  *) echo "unexpected gh command: $*" >&2; exit 1 ;;
esac
"#,
        0o755,
    ).unwrap();
    let command = || {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command
            .current_dir(&worktree)
            .env("PATH", &path)
            // A loaded machine can hold local admission past the default 30s.
            .env("HOMEBOY_COOK_DETACH_HANDOFF_TIMEOUT_MS", "120000")
            .args(["--placement", "local"]);
        command
    };
    let run = |args: &[&str]| {
        let output = command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"].clone()
    };
    let provider = json!({"append_change": true, "outputs": {"review_form": {
        "pr_title": "feat: exercise automatic landing", "summary": "A fixture change for the landing lifecycle.",
        "what_changed": ["Append a line to the fixture."], "completion": "complete", "used_for": "Write the fixture change."
    }}}).to_string();
    let cooked = command()
        .args([
            "--wait",
            "agent-task",
            "cook",
            "--run-id",
            "ship-fixture",
            "--ship",
            "--repo",
            "ship-fixture",
            "--cwd",
            worktree.to_str().unwrap(),
            "--head",
            "cook/ship",
            "--base",
            "main",
            "--backend",
            "fixture",
            "--model",
            "fixture-model",
            "--prompt",
            "Append a line to the fixture.",
            "--verify",
            "true",
            "--max-attempts",
            "1",
            "--provider-config",
            &provider,
        ])
        .output()
        .unwrap();
    assert!(
        cooked.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&cooked.stdout),
        String::from_utf8_lossy(&cooked.stderr)
    );
    let wait_for_ship = |previous: Option<&Value>| {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let status = run(&["agent-task", "status", "ship-fixture"]);
            let ship = &status["ship"];
            if ship["state"] == "waiting_on_ci"
                && previous.is_none_or(|previous| previous != &ship["intent_id"])
            {
                assert_eq!(ship["reason"], "checks pending: ci", "{status}");
                assert_eq!(
                    ship["pr"], "https://github.com/example/ship-fixture/pull/1",
                    "{status}"
                );
                break ship["intent_id"].clone();
            }
            assert_ne!(ship["state"], "failed", "{status}");
            assert!(Instant::now() < deadline, "ship did not start: {status}");
            std::thread::sleep(Duration::from_millis(500));
        }
    };
    let initial = wait_for_ship(None);
    let feedback = run(&[
        "agent-task",
        "cook-feedback",
        "ship-fixture",
        "--text",
        "Append another line.",
    ]);
    assert_eq!(feedback["state"], "queued", "{feedback}");
    wait_for_ship(Some(&initial));
    let _ = command().args(["daemon", "stop"]).output();
}

fn replay_has_flag(argv: &[Value], flag: &str) -> bool {
    argv.iter().any(|value| {
        value
            .as_str()
            .is_some_and(|argument| argument == flag || argument.starts_with(&format!("{flag}=")))
    })
}

fn homeboy_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_homeboy").expect("CARGO_BIN_EXE_homeboy"))
}
