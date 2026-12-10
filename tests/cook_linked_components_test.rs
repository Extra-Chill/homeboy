//! Multi-component Cook through the public CLI (#20274): repeated `--repo`
//! provisions one managed worktree per linked component on the Cook branch,
//! and verify gates reach each candidate through `{workspace:<component>}`.

use std::path::Path;

use homeboy_core::test_support::{
    bounded_output, run_git_fixture_command, shared_committed_git_repo_fixture,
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
