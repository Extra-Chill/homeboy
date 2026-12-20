use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PATCH: &str =
    "diff --git a/src.txt b/src.txt\n--- a/src.txt\n+++ b/src.txt\n@@ -1 +1 @@\n-old\n+new\n";

#[test]
fn promotion_provider_applies_a_typed_patch_request() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("materialized managed target");
    std::fs::create_dir(&workspace).expect("workspace");
    git(&workspace, &["init"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("src.txt"), "old\n").expect("source");
    git(&workspace, &["add", "src.txt"]);
    git(&workspace, &["commit", "-m", "initial"]);
    assert_eq!(
        git_output(&workspace, &["rev-parse", "--is-inside-work-tree"]),
        "true"
    );

    let patch = temp.path().join("changes.patch");
    std::fs::write(&patch, PATCH).expect("patch");
    let dry_run = promotion_provider(&workspace, &patch, true);
    assert_eq!(
        dry_run.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&dry_run.stdout),
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let dry_run = output(&dry_run);
    assert_eq!(
        dry_run["schema"],
        "homeboy/agent-task-promotion-apply-response/v1"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("src.txt")).unwrap(),
        "old\n"
    );

    let applied = promotion_provider(&workspace, &patch, false);
    assert_eq!(
        applied.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&applied.stdout),
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied = output(&applied);
    assert_eq!(applied["workspace_path"], workspace.display().to_string());
    assert_eq!(
        std::fs::read_to_string(workspace.join("src.txt")).unwrap(),
        "new\n"
    );
}

#[cfg(unix)]
#[test]
fn promotion_gate_binds_a_socket_in_the_short_invocation_tmpdir_for_a_long_run_id() {
    const SOCKET_HELPER_ENV: &str = "HOMEBOY_TEST_PROMOTION_SOCKET_HELPER";
    if std::env::var_os(SOCKET_HELPER_ENV).is_some() {
        let path = PathBuf::from(std::env::var_os("TMPDIR").expect("TMPDIR")).join("gate.sock");
        std::os::unix::net::UnixListener::bind(&path).expect("bind gate socket");
        println!("gate-socket={}", path.display());
        std::process::exit(0);
    }

    let _home = homeboy_core::test_support::HomeGuard::new();
    // Socket length depends on the actual data path as well as the lease ID.
    // Give this test a fixed, short runtime base even under a deep CI HOME.
    let scratch_root = tempfile::tempdir_in("/var/tmp").expect("short scratch root");
    let _scratch_root =
        homeboy_core::test_support::EnvVarGuard::set("HOMEBOY_RUNTIME_TMPDIR", scratch_root.path());
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).expect("workspace");
    git(&workspace, &["init"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("src.txt"), "old\n").expect("source");
    git(&workspace, &["add", "src.txt"]);
    git(&workspace, &["commit", "-m", "initial"]);
    // The Cook candidate is one immutable commit on the task base (#16303).
    let base = git_output(&workspace, &["rev-parse", "HEAD"]);
    std::fs::write(workspace.join("src.txt"), "new\n").expect("candidate edit");
    git(&workspace, &["commit", "-am", "candidate"]);
    let candidate_sha = git_output(&workspace, &["rev-parse", "HEAD"]);
    let tree_sha = git_output(&workspace, &["rev-parse", "HEAD^{tree}"]);
    git(&workspace, &["reset", "--hard", &base]);

    let helper = temp.path().join("bind_socket");
    // Gate toolchain preflight probes this command with `--version` in the same
    // environment the gate itself receives, so the helper must answer that probe
    // without side effects — exactly like a real toolchain. Binding on every
    // invocation would leave `gate.sock` behind and make the gate's own bind
    // fail with EADDRINUSE.
    let current_exe = homeboy_engine_primitives::shell::quote_path(
        &std::env::current_exe()
            .expect("current test executable")
            .display()
            .to_string(),
    );
    homeboy_test_support::write_executable(&helper, format!(
            "#!/bin/sh\nif [ \"${{1:-}}\" = \"--version\" ]; then\n  printf '%s\\n' 'bind_socket 1.0'\n  exit 0\nfi\n{SOCKET_HELPER_ENV}=1 exec {current_exe} promotion_gate_binds_a_socket_in_the_short_invocation_tmpdir_for_a_long_run_id --exact --nocapture\n"
        ), 0o755)
    .expect("socket helper script");

    let run_id = format!("promotion-run-{}", "semantic-id-".repeat(16));
    let source = serde_json::json!({
        "schema": "homeboy/agent-task-outcome/v1",
        "task_id": "socket-gate",
        "status": "succeeded",
        "candidate": { "base_sha": base, "candidate_sha": candidate_sha, "tree_sha": tree_sha },
        "artifacts": []
    })
    .to_string();

    let report = homeboy::agents::agent_task_promotion::promote(
        homeboy::agents::agent_task_promotion::AgentTaskPromotionRequest {
            source,
            source_run_id: Some(run_id.clone()),
            source_path: None,
            source_worktree_path: Some(workspace.clone()),
            repository_integrity_evidence: None,
            base_ref: None,
            task_base_sha: Some(base.clone()),
            candidate_ref: None,
            to_worktree: workspace.display().to_string(),
            task_id: None,
            artifact_id: None,
            dry_run: false,
            gates: homeboy::agents::agent_task_gate::VerifyGateOptions {
                verify: vec![helper.display().to_string()],
                private_verify: Vec::new(),
                private_gate_reveal:
                    homeboy::agents::agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence,
                ..Default::default()
            },
            provider_invocation: None,
        },
    )
    .expect("promotion and socket gate succeed");

    assert_eq!(
        report.status,
        homeboy::agents::agent_task_promotion::AgentTaskPromotionStatus::Applied,
        "promotion report: {report:#?}"
    );
    let socket_path = report.deterministic_gates[0]
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("gate-socket="))
        .expect("gate reported the bound socket path");
    assert_eq!(
        Path::new(socket_path).parent().and_then(Path::parent),
        Some(scratch_root.path())
    );
    assert!(socket_path.len() < 104, "socket path: {socket_path}");
    assert!(!socket_path.contains(&run_id));
}

fn promotion_provider(workspace: &Path, patch: &Path, dry_run: bool) -> std::process::Output {
    let binary = homeboy_bin();
    let mut process = Command::new(binary)
        .args(["agent-task", "promotion-provider", "--workspace"])
        .arg(workspace)
        .env("HOMEBOY_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start promotion provider");
    process
        .stdin
        .as_mut()
        .expect("provider stdin")
        .write_all(
            serde_json::json!({
                "schema": "homeboy/agent-task-promotion-apply-request/v1",
                "to_workspace": "fixture@promotion-provider",
                "patch_path": patch,
                "changed_files": ["src.txt"],
                "dry_run": dry_run,
            })
            .to_string()
            .as_bytes(),
        )
        .expect("write provider request");
    process.wait_with_output().expect("run promotion provider")
}

fn output(output: &std::process::Output) -> Value {
    let value: Value = serde_json::from_slice(&output.stdout).expect("promotion JSON");
    assert_eq!(value["success"], output.status.success());
    value["data"].clone()
}

fn homeboy_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_homeboy").expect("CARGO_BIN_EXE_homeboy"))
}

use homeboy_test_support::git::run as git;

fn git_output(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}
