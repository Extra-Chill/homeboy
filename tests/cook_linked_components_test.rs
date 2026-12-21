//! Managed-worktree Cook through the public CLI: derive a destination from a
//! registered primary checkout, and bind repeated `--repo` worktrees in gates.

use std::path::Path;

use homeboy_core::test_support::{
    bounded_output, git_fixture_output, run_git_fixture_command, shared_committed_git_repo_fixture,
    HermeticTestContext, TestBinary,
};

fn homeboy(context: &HermeticTestContext, args: &[&str]) -> std::process::Output {
    let mut command = context.command(TestBinary::HomeboyFixture);
    command.args(args);
    bounded_output(command)
}

fn register(context: &HermeticTestContext, checkout: &Path) {
    let output = homeboy(
        context,
        &[
            "component",
            "create",
            "--local-path",
            checkout.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "register component: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn cook_derives_a_managed_worktree_from_primary_cwd() {
    let context = HermeticTestContext::new();
    let (fixture, primary) = shared_committed_git_repo_fixture("primary-source");
    let remote = fixture.path().join("upstream/primary-source.git");
    run_git_fixture_command(&primary, &["init", "--bare", remote.to_str().unwrap()]);
    // Keep transport local while using the same canonical host and path as
    // the registered GitHub identity.
    let origin = format!("file://github.com{}", remote.display());
    run_git_fixture_command(&primary, &["remote", "add", "origin", &origin]);
    run_git_fixture_command(&primary, &["push", "-u", "origin", "main"]);
    register(&context, &primary);
    let config =
        serde_json::json!({"remote_url": format!("https://github.com{}", remote.display())});
    let output = homeboy(
        &context,
        &[
            "component",
            "set",
            "primary-source",
            "--json",
            &config.to_string(),
        ],
    );
    assert!(output.status.success(), "{output:?}");
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");

    let branch = "from-primary";
    let base = [
        "--wait",
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--backend",
        "fixture",
        "--model",
        "fixture-model",
        "--base",
        "main",
        "--prompt",
        "work from the component source",
        "--verify",
        "test -f README.md",
        "--max-attempts",
        "1",
        "--no-finalize",
    ];
    let cwd = format!("--cwd={}", primary.display());
    let run = |extra: &[&str]| {
        let output = homeboy(&context, &[base.as_slice(), extra].concat());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {output:?}"));
        (output.status, report)
    };
    let (status, refusal) = run(&[&cwd, "--preview"]);
    assert!(!status.success(), "{refusal}");
    let command = refusal["diagnostics"]["details"]["next_action_command"]
        .as_str()
        .unwrap_or_else(|| panic!("missing replacement: {refusal}"));
    assert_eq!(command, "homeboy --wait --placement local agent-task cook --backend fixture --model fixture-model --base main --prompt 'work from the component source' --verify 'test -f README.md' --max-attempts 1 --no-finalize --preview --repo primary-source --head '<branch>'");
    let human = homeboy(&context, &[base.as_slice(), &[&cwd, "--human"]].concat());
    let human_text = [human.stdout, human.stderr].concat();
    assert!(
        String::from_utf8_lossy(&human_text).contains("--repo primary-source --head '<branch>'")
    );

    let (status, preview) = run(&[&cwd, "--head", branch, "--preview"]);
    assert!(status.success(), "{preview}");
    let workspace = &preview["data"]["resolved"]["workspace"];
    assert_eq!(workspace["primary_source_cwd"], primary.to_str().unwrap());
    assert_eq!(workspace["action"], "planned_create");
    let (_, repo_preview) = run(&["--repo", "primary-source", "--head", branch, "--preview"]);
    assert_eq!(
        workspace["path"],
        repo_preview["data"]["resolved"]["workspace"]["path"]
    );
    let destination = Path::new(workspace["path"].as_str().unwrap());
    assert!(!destination.exists());
    let output = homeboy(
        &context,
        &[
            base.as_slice(),
            &[&cwd, "--head", branch, "--run-id", "from-primary"],
        ]
        .concat(),
    );
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(destination.join(".git").is_file());
    assert_eq!(
        git_fixture_output(destination, &["branch", "--show-current"]),
        branch
    );
    assert_eq!(
        git_fixture_output(&primary, &["branch", "--show-current"]),
        "main"
    );
}

#[test]
fn cook_binds_linked_component_worktrees_into_verify_gates() {
    let context = HermeticTestContext::new();
    let (_primary_guard, primary) = shared_committed_git_repo_fixture("linked-consumer");
    let (_producer_guard, producer) = shared_committed_git_repo_fixture("linked-producer");
    run_git_fixture_command(
        &primary,
        &["remote", "add", "origin", primary.to_str().unwrap()],
    );
    register(&context, &primary);
    register(&context, &producer);
    let branch = "linked-contract";
    let created = homeboy(
        &context,
        &[
            "worktree",
            "create",
            "linked-consumer",
            "--branch",
            branch,
            "--from",
            "HEAD",
        ],
    );
    assert!(
        created.status.success(),
        "create primary worktree: {}",
        String::from_utf8_lossy(&created.stdout)
    );
    let task_worktree = primary
        .parent()
        .unwrap()
        .join(format!("linked-consumer@{branch}"));
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");

    // Passes only when the placeholder names the producer's managed worktree
    // on the Cook branch; the unbound literal is not a directory.
    let gate = format!(
        "test \"$(git -C {{workspace:linked-producer}} branch --show-current)\" = {branch} && test -f {{workspace:linked-consumer}}/README.md"
    );
    let task = task_worktree.to_str().unwrap();
    let output = homeboy(
        &context,
        &[
            "--wait",
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--run-id",
            "linked-components",
            "--repo",
            "linked-consumer",
            "--repo",
            "linked-producer",
            "--backend",
            "fixture",
            "--model",
            "fixture-model",
            "--prompt",
            "change the contract in both components",
            "--base",
            "main",
            "--cwd",
            task,
            "--to-worktree",
            task,
            "--verify",
            &gate,
            "--max-attempts",
            "1",
            "--no-finalize",
        ],
    );
    let text = format!(
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    let linked = producer
        .parent()
        .unwrap()
        .join(format!("linked-producer@{branch}"));
    assert!(linked.join(".git").exists(), "linked worktree: {text}");

    let status = homeboy(
        &context,
        &["agent-task", "status", "linked-components", "--json"],
    );
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(status["data"]["state"], "succeeded", "{status}");
}
