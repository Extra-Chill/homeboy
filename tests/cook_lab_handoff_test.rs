use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use homeboy::agents::agent_task_lifecycle::{self, AgentTaskLifecycleStore};
use homeboy_core::api_jobs::JobStore;
use homeboy_core::observation::{ObservationStore, RunListFilter};
use homeboy_core::test_support::{bounded_output, HermeticTestContext, TestBinary};

/// Run the fixture binary through the shared hermetic harness.
///
/// Every case in this file asserts what an invocation settles *before* any
/// worktree or provider resolution: a contradictory combination is rejected,
/// and a locally-detached Cook either materializes executable ownership or
/// reports an honest rejection (#11476, #12290).
///
/// `HermeticTestContext::command` owns the complete isolation contract — HOME,
/// XDG config and data roots, artifact root, runtime and temp dirs — and strips
/// the Lab transport variables. Overriding only HOME on a hand-rolled `Command`
/// leaves that leak open (#10717, #10718). The transport variables are injected
/// explicitly only by the case that asserts they cannot change a validation
/// outcome (#10917); the Lab-route case likewise opts into CI resource admission
/// so live host pressure cannot preempt the routing diagnostic.
/// Cook cases name the test-support `fixture` backend explicitly: test HOME is
/// intentionally empty, so backend selection must never depend on an operator
/// default provider policy.
///
/// `controller_runtime_command` adds the controller-runtime pins on top of that
/// contract. Every `agent-task cook` invocation is sealed into an immutable
/// controller runtime by `delegate_agent_task_cook_to_pinned_runtime` *before*
/// routing reaches validation, so a case that survives clap pays a cold pin —
/// hash, 666 MB copy, re-exec — against a fresh `HOME`. The pins are immutable
/// and content-addressed, so sharing them costs no isolation (#10687, #11185).
///
/// `bounded_output` replaces `Command::output`, which waits on pipe EOF with no
/// ceiling and cannot be interrupted by libtest (#10687).
fn homeboy(args: &[&str]) -> Output {
    let context = HermeticTestContext::new();
    let mut command = context.command(TestBinary::HomeboyFixture);
    command.args(args);
    bounded_output(command)
}

/// Register a fixture checkout and create the task checkout through the native
/// lifecycle, so Cook exercises the same destination authority as production.
fn native_task_worktree(
    context: &HermeticTestContext,
    component_id: &str,
    checkout: &Path,
    branch: &str,
) -> (String, PathBuf) {
    let mut register = context.command(TestBinary::HomeboyFixture);
    register.args([
        "component",
        "create",
        "--local-path",
        checkout.to_str().expect("checkout path"),
    ]);
    let registered = bounded_output(register);
    assert!(
        registered.status.success(),
        "register component: {}",
        String::from_utf8_lossy(&registered.stdout)
    );

    let handle = format!("{component_id}@{branch}");
    let mut create = context.command(TestBinary::HomeboyFixture);
    create.args([
        "worktree",
        "create",
        component_id,
        "--branch",
        branch,
        "--from",
        "HEAD",
    ]);
    let created = bounded_output(create);
    assert!(
        created.status.success(),
        "create native task worktree: {}",
        String::from_utf8_lossy(&created.stdout)
    );
    let path = checkout
        .parent()
        .expect("fixture checkout parent")
        .join(&handle);
    assert!(
        path.is_dir(),
        "native task worktree exists: {}",
        path.display()
    );
    (handle, path)
}

#[test]
fn contradictory_cook_arguments_survive_controller_transport_context() {
    // The routing bail-outs skip *routing*, not validation. Injecting the exact
    // transport context that used to suppress these rejections must not change
    // the outcome: a contradictory flag combination is contradictory wherever
    // the process runs.
    //
    // Before #10917 this context sent both invocations past validation into
    // real worktree and provider work, where they blocked indefinitely instead
    // of failing fast.
    // #11185 moved this case onto the shared controller-runtime pins; #11191
    // reverted it while rebasing an unrelated broker fixture, restoring a cold
    // 666 MB pin per invocation on a gate that was already at its ceiling.
    let cook = |args: &[&str]| {
        let context = HermeticTestContext::new();
        let mut command = context.command(TestBinary::HomeboyFixture);
        command
            .env(
                homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV,
                r#"{"runner_id":"homeboy-lab"}"#,
            )
            .args(args);
        bounded_output(command)
    };

    // The runner already owns this attempt. Default handoff must not intercept
    // it: execution reaches ordinary input validation instead.
    let detach = cook(&[
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--backend",
        "fixture",
        "--prompt",
        "implement the fix",
        "--to-worktree",
        "missing@worktree",
        "--verify",
        "true",
    ]);
    assert!(!detach.status.success());
    let detach_stdout = String::from_utf8_lossy(&detach.stdout);
    assert!(
        detach_stdout.contains("--repo <repo> is required"),
        "{detach_stdout}"
    );
    assert!(!detach_stdout.contains("handoff/v1"), "{detach_stdout}");

    let queue_only = cook(&[
        "agent-task",
        "cook",
        "--backend",
        "fixture",
        "--prompt",
        "implement the fix",
        "--to-worktree",
        "missing@worktree",
        "--verify",
        "true",
        "--queue-only",
    ]);
    assert!(!queue_only.status.success());
    let queue_only_stdout = String::from_utf8_lossy(&queue_only.stdout);
    assert!(
        queue_only_stdout.contains("cannot queue its controller-owned lifecycle"),
        "{queue_only_stdout}"
    );
    assert!(
        !queue_only_stdout.contains("worktree provider"),
        "{queue_only_stdout}"
    );
}

#[test]
fn explicit_wait_and_runner_owned_cooks_return_terminal_failure() {
    let runner_owned = std::thread::spawn(|| assert_cook_returns_terminal_failure(true));
    assert_cook_returns_terminal_failure(false);
    runner_owned.join().unwrap();
}

fn assert_cook_returns_terminal_failure(runner_owned: bool) {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("wait-terminal-failure");
    std::fs::create_dir_all(checkout.join("docs")).unwrap();
    std::fs::write(checkout.join("docs/agent-task-smoke.md"), "before\n").unwrap();
    homeboy_core::test_support::run_git_fixture_command(
        &checkout,
        &["add", "docs/agent-task-smoke.md"],
    );
    homeboy_core::test_support::run_git_fixture_command(
        &checkout,
        &["commit", "-m", "seed patch input"],
    );
    let (_task_handle, task_worktree) = native_task_worktree(
        &context,
        "wait-terminal-failure",
        &checkout,
        "terminal-failure",
    );
    let started_file = context.root().join("provider-started");
    let mut command = context.command(TestBinary::HomeboyFixture);
    command
        .env("GITHUB_ACTIONS", "true")
        .env("HOMEBOY_FIXTURE_PROVIDER_STARTED_FILE", &started_file)
        .env("HOMEBOY_FIXTURE_PROVIDER_DELAY_MS", "1000");
    if runner_owned {
        command
            .env("HOMEBOY_RUNNER_HOSTED_EXEC", "1")
            .env("HOMEBOY_RUNNER_PLACEMENT_RESOLVED", "1")
            .env("HOMEBOY_RUNNER_ID", "fixture-runner");
    } else {
        command.arg("--wait");
    }
    command.args([
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--backend",
        "fixture",
        "--repo",
        "wait-terminal-failure",
        "--model",
        "fixture-model",
        "--prompt",
        "exercise terminal failure",
        "--base",
        "main",
        "--cwd",
        task_worktree.to_str().unwrap(),
        "--to-worktree",
        task_worktree.to_str().unwrap(),
        "--verify",
        // Pass on the pinned base, then reject the fixture provider's edit.
        "test \"$(cat docs/agent-task-smoke.md)\" = before",
        "--max-attempts",
        "1",
        "--no-finalize",
    ]);
    let started = Instant::now();
    let output = bounded_output(command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        started_file.exists(),
        "provider must execute: {stdout}\n{stderr}"
    );
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("Cook terminal") || stderr.contains("Cook terminal"),
        "{stdout}\n{stderr}"
    );
    assert!(!stdout.contains("handoff/v1"), "{stdout}");
}

#[test]
fn admission_failure_persists_failed_cook_root() {
    for base in ["nonexistent-cook-base", "refs/heads/nonexistent-cook-base"] {
        let cook_id = "admission-failure";
        let context = HermeticTestContext::new();
        let (_checkout_guard, checkout) =
            homeboy_core::test_support::shared_committed_git_repo_fixture(cook_id);
        let (_handle, destination) = native_task_worktree(&context, cook_id, &checkout, "cook");
        let mut command = context.command(TestBinary::HomeboyFixture);
        command.env("GITHUB_ACTIONS", "true").args([
            "--wait",
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--run-id",
            cook_id,
            "--repo",
            cook_id,
            "--backend",
            "fixture",
            "--prompt",
            "must not reach provider execution",
            "--base",
            base,
            "--cwd",
            destination.to_str().unwrap(),
            "--to-worktree",
            destination.to_str().unwrap(),
            "--verify",
            "false",
            "--max-attempts",
            "1",
            "--no-finalize",
        ]);
        let output = bounded_output(command);
        assert!(!output.status.success(), "{cook_id}: {output:?}");
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let observation = store.open_observation_initialized().unwrap();
        // --wait observes the step exit; terminal delivery separately settles
        // the root. Wait for that durable write, not just the process exit.
        let deadline = Instant::now() + Duration::from_secs(15);
        let root = loop {
            let root = observation.get_run(cook_id).unwrap();
            if let Some(root) = root.filter(|row| row.status != "running") {
                break root;
            }
            assert!(
                Instant::now() < deadline,
                "root did not settle for {base}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(
            root.metadata_json["agent_task_run"]["state"], "failed",
            "{cook_id}"
        );
        assert_eq!(root.status, "fail", "{cook_id}");
        assert!(
            store.read_cook_index(cook_id).is_err(),
            "{cook_id} materialized"
        );
    }
}

#[test]
fn cook_id_is_reserved_for_the_daemon_step() {
    let context = HermeticTestContext::new();
    let mut command = context.command(TestBinary::HomeboyFixture);
    command.args([
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--cook-id",
        "outside-a-step",
        "--prompt",
        "unused",
        "--to-worktree",
        "repo@branch",
        "--verify",
        "true",
    ]);

    let output = bounded_output(command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{stdout}");
    assert!(stdout.contains("--cook-id is reserved"), "{stdout}");
}

/// Non-TTY `--human` output presents the queued receipt as text while
/// `--output` keeps the JSON receipt (#20476).
#[test]
fn cook_launch_renders_a_human_receipt_and_writes_json() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("early-detach");
    let (_, worktree) = native_task_worktree(&context, "early-detach", &checkout, "cook");
    let receipt_path = context.root().join("receipt.json");
    let mut command = context.command(TestBinary::HomeboyFixture);
    command.args([
        "--human",
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--output",
        receipt_path.to_str().unwrap(),
        "--backend",
        "fixture",
        "--prompt",
        "exercise detached admission",
        "--repo",
        "early-detach",
        "--base",
        "main",
        "--cwd",
        worktree.to_str().unwrap(),
        "--to-worktree",
        worktree.to_str().unwrap(),
        "--verify",
        "true",
        "--no-finalize",
    ]);
    let output = bounded_output(command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(receipt_path).unwrap())
            .expect("one JSON receipt");
    let task_id = receipt["run_id"].as_str().expect("Cook id");
    assert!(task_id.starts_with("agent-task-"));
    let status_command = format!("homeboy agent-task status {task_id}");
    assert_eq!(receipt["status_command"], status_command);
    assert_eq!(receipt["state"], "queued");
    // No wait is reported once the step's child has bound (#21192).
    let reason = receipt["reason"].as_str();
    let reason = reason.map_or(String::new(), |reason| format!("{reason} "));
    assert_eq!(
        stdout,
        format!("Cook {task_id} queued. {reason}Follow it: {status_command}\n")
    );
}

#[test]
fn detached_cook_validates_inputs_before_receipt() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("admission-validation");
    let (_, worktree) = native_task_worktree(&context, "admission-validation", &checkout, "cook");
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let gate_file = context.root().join("local-gate.sh");
    std::fs::write(&gate_file, "cat /Users/example/private.txt\n").unwrap();
    for (case, goal, gate_flag, gate, rejection) in [
        (
            "prose",
            "studio-session: drive WordPress Studio from any ref with prebaked deps",
            "--verify",
            "true",
            None,
        ),
        (
            "github-token",
            "fix this with ghp_abc0123456789TEST",
            "--verify",
            "true",
            Some("--goal: `ghp_abc…` is a GitHub token (rule: inline credential)"),
        ),
        (
            "repo-relative",
            "check the script",
            "--verify",
            "sh ./scripts/check.sh",
            None,
        ),
        (
            "rest-pattern",
            "check the route",
            "--verify",
            r#"grep -nE "'/actions/summary'" file.php"#,
            None,
        ),
        (
            "local-file",
            "check the file",
            "--verify-file",
            gate_file.to_str().unwrap(),
            Some("--verify-file: `/Users/example/private.txt` (rule: machine-local absolute path)"),
        ),
        (
            "missing-file",
            "check the file",
            "--verify-file",
            "missing-admission-gate.sh",
            Some("--verify-file: cannot read `missing-admission-gate.sh`"),
        ),
        (
            "local-repro",
            "check the repro",
            "--repro",
            "cat /Users/example/private.txt",
            Some("--repro: `/Users/example/private.txt` (rule: machine-local absolute path)"),
        ),
    ] {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command.args([
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--backend",
            "fixture",
            "--run-id",
            case,
            "--goal",
            goal,
            "--repo",
            "admission-validation",
            "--base",
            "main",
            "--cwd",
            worktree.to_str().unwrap(),
            "--to-worktree",
            worktree.to_str().unwrap(),
            gate_flag,
            gate,
            "--no-finalize",
        ]);
        let output = bounded_output(command);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let result: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        if let Some(summary) = rejection {
            assert!(!output.status.success(), "{case}: {stdout}");
            assert!(
                result["diagnostics"]["message"]
                    .as_str()
                    .is_some_and(|message| message.starts_with(summary)),
                "{case}: {stderr}\n{stdout}"
            );
            assert!(result.get("run_id").is_none(), "{case}: {stdout}");
            assert!(!stdout.contains("abc0123456789TEST") && !stderr.contains("abc0123456789TEST"));
            assert!(
                store.read_record_bounded(case).is_err(),
                "{case}: unexpected run"
            );
        } else {
            assert!(output.status.success(), "{case}: {stdout}\n{stderr}");
            assert_eq!(result["run_id"], case);
        }
        println!(
            "{case}: {}",
            stderr
                .lines()
                .next()
                .filter(|_| rejection.is_some())
                .unwrap_or(stdout.trim())
        );
    }
}

#[test]
fn daemon_materializes_an_executable_attempt_after_detached_launch() {
    assert_detached_cook_materializes_attempt(false);
}

#[test]
fn detached_cook_materializes_attempt_before_waiting_for_local_pressure() {
    assert_detached_cook_materializes_attempt(true);
}

fn assert_detached_cook_materializes_attempt(force_pressure: bool) {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("local-detach-acceptance");
    let (_task_handle, task_worktree) = native_task_worktree(
        &context,
        "local-detach-acceptance",
        &checkout,
        "local-detach-acceptance",
    );
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");
    let cook_id = "local-detach-materializes-attempt";
    let output_path = context.root().join("local-detach-handoff.json");
    let mut command = context.command(TestBinary::HomeboyFixture);
    // Hot pressure queues only behind a running local dispatch; this live
    // test process holds one for the Cook to wait behind.
    let _running_dispatch = force_pressure.then(|| {
        use homeboy_core::lab_capacity::{gate_weight::GateWeight, LabPriority};
        use homeboy_core::local_gate_admission::{
            LocalGateClaim, LocalGateQueueObservation, LocalWorkKind, Registry,
        };
        let permit = Registry::in_data_root(&context.data_dir())
            .unwrap()
            .enqueue(LocalGateClaim {
                owner: "running-local-dispatch".into(),
                cook_id: "running-local-dispatch".into(),
                run_id: None,
                kind: LocalWorkKind::Agent,
                gate: "provider".into(),
                priority: LabPriority::Normal,
                budget: Some(Duration::from_secs(600)),
                daemon_job: None,
                weight: GateWeight::derive(&[], Some(1), 1),
            })
            .unwrap();
        assert!(matches!(
            permit
                .wait_with_recheck(
                    || false,
                    |_, _| Ok(()),
                    None::<fn(LocalGateQueueObservation) -> Option<()>>,
                )
                .unwrap(),
            std::ops::ControlFlow::Continue(Some(_))
        ));
        permit
    });
    if force_pressure {
        command.env("HOMEBOY_TEST_LOAD_AVERAGES", "1000000,1000000,1000000");
    }
    command.args([
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--run-id",
        cook_id,
        "--repo",
        "local-detach-acceptance",
        "--backend",
        "fixture",
        "--prompt",
        "materialize a deterministic local attempt",
        "--base",
        "main",
        "--cwd",
        task_worktree.to_str().expect("task worktree path"),
        "--to-worktree",
        task_worktree.to_str().expect("task worktree path"),
        "--verify",
        "true",
        "--max-attempts",
        "1",
        "--no-finalize",
        "--output",
        output_path.to_str().expect("handoff output path"),
    ]);
    let output = bounded_output(command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    let receipt: serde_json::Value = serde_json::from_str(&stdout).expect("launch receipt");
    assert_eq!(receipt["run_id"], cook_id);
    assert_eq!(receipt["state"], "queued");
    assert_eq!(std::fs::read_to_string(&output_path).unwrap(), stdout);
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let deadline = Instant::now() + Duration::from_secs(30);
    let (attempt_id, supervisor_job_id) = loop {
        let parent = lifecycle_store
            .read_record(cook_id)
            .expect("read Cook parent");
        let handoff = parent.detached_handoff().expect("parent handoff");
        if handoff.admission == agent_task_lifecycle::DetachedAdmission::Materialized {
            break (
                handoff
                    .attempt_run_id
                    .clone()
                    .expect("materialized attempt"),
                uuid::Uuid::parse_str(handoff.supervisor_job_id.as_deref().expect("step job ID"))
                    .unwrap(),
            );
        }
        assert!(
            Instant::now() < deadline,
            "Cook did not materialize: {parent:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_ne!(attempt_id, cook_id);
    let mut status = context.command(TestBinary::HomeboyFixture);
    status.args(["agent-task", "status", &attempt_id, "--json"]);
    let status = bounded_output(status);
    let status_stdout = String::from_utf8_lossy(&status.stdout);
    let status_stderr = String::from_utf8_lossy(&status.stderr);
    assert!(status.status.success(), "{status_stdout}\n{status_stderr}");
    assert!(status_stdout.contains(&attempt_id), "{status_stdout}");
    assert!(!status_stdout.contains("\"tasks\": []"), "{status_stdout}");
    let mut diagnose = context.command(TestBinary::HomeboyFixture);
    diagnose.args(["agent-task", "diagnose", cook_id, "--json"]);
    let diagnose = bounded_output(diagnose);
    assert!(diagnose.status.success(), "{diagnose:?}");
    assert!(
        String::from_utf8_lossy(&diagnose.stdout).contains(cook_id),
        "{diagnose:?}"
    );
    let attempt_record = lifecycle_store
        .read_record(&attempt_id)
        .expect("read accepted attempt record");
    assert_eq!(
        attempt_record
            .execution_supervisor()
            .expect("supervisor binding")
            .job_id(),
        supervisor_job_id.to_string(),
        "the executable run and controller job are linked before acceptance"
    );
    let handoff_parent = lifecycle_store
        .read_record(cook_id)
        .expect("the requested Cook identity remains discoverable after handoff");
    assert_eq!(
        handoff_parent.detached_admission(),
        Some(&agent_task_lifecycle::DetachedAdmission::Materialized)
    );
    assert_eq!(
        handoff_parent
            .detached_handoff()
            .unwrap()
            .attempt_run_id
            .as_deref(),
        Some(attempt_id.as_str())
    );
    let job_store = JobStore::open_without_reconciliation(
        context
            .data_dir()
            .join(homeboy_core::paths::OBSERVATION_DB_FILENAME),
    )
    .expect("open controller job store");
    assert!(
        job_store
            .events(supervisor_job_id)
            .expect("read controller job events")
            .iter()
            .any(|event| event.data.as_ref().is_some_and(|data| {
                data["controller_job"]["linked_durable_run_id"].as_str() == Some(cook_id)
            })),
        "the Cook step admission must carry its durable Cook identity"
    );

    if force_pressure {
        // Acceptance and the queue record are separate publications. Wait for
        // the latter without assuming the child has run since the handoff.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let record = lifecycle_store
                .read_record(&attempt_id)
                .expect("read queued Cook attempt");
            if record.metadata["cook_progress"]["phase"] == "queued_local_pressure" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Cook never recorded its pressure wait"
            );
            std::thread::yield_now();
        }
        let mut status = context.command(TestBinary::HomeboyFixture);
        status.args(["agent-task", "status", cook_id, "--json"]);
        let status = bounded_output(status);
        let stdout = String::from_utf8_lossy(&status.stdout);
        assert!(status.status.success(), "{stdout}");
        assert!(stdout.contains("queued_local_pressure"), "{stdout}");
        let value: serde_json::Value = serde_json::from_str(&stdout).expect("status JSON");
        let wait = &value["data"]["local_admission"];
        assert_eq!(wait["queue_position"], 1, "{stdout}");
        assert_eq!(wait["holders"][0]["cook_id"], "running-local-dispatch");
        assert!(wait["eta_seconds"].as_u64().is_some(), "{stdout}");
    }

    // Cancel through the durable Cook alias, then wait on the returned attempt.
    // The controller job owns process-tree termination and reaping; this keeps
    // the fixture from leaking its detached child across hermetic teardown.
    let mut cancel = context.command(TestBinary::HomeboyFixture);
    cancel.args(["agent-task", "cancel", cook_id]);
    let cancelled = bounded_output(cancel);
    let cancelled_stdout = String::from_utf8_lossy(&cancelled.stdout);
    assert!(
        cancelled.status.success() || cancelled_stdout.contains("already terminal"),
        "cancel detached Cook: {cancelled_stdout}"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut status = context.command(TestBinary::HomeboyFixture);
        status.args(["agent-task", "status", &attempt_id, "--json"]);
        let status = bounded_output(status);
        let status_stdout = String::from_utf8_lossy(&status.stdout);
        assert!(status.status.success(), "{status_stdout}");
        let terminal = serde_json::from_str::<serde_json::Value>(&status_stdout)
            .ok()
            .is_some_and(|status| {
                [
                    "/data/state",
                    "/data/child_run_state",
                    "/data/lifecycle/execution/state",
                ]
                .iter()
                .filter_map(|pointer| status.pointer(pointer).and_then(serde_json::Value::as_str))
                // Cancellation can retain an already-harvested candidate.
                // That is terminal too; it must not keep this cleanup waiting.
                .any(|state| {
                    matches!(
                        state,
                        "succeeded" | "failed" | "cancelled" | "candidate_recoverable"
                    )
                })
            });
        if terminal {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "detached Cook did not terminalize after cancellation: {status_stdout}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Cancellation between controller start and the atomic child/supervisor
/// projection must leave the requested Cook terminal without admitting an
/// attempt. This drives the real launcher and cancellation CLI paths (#14528).
#[test]
fn cancelling_interrupted_pre_projection_launcher_leaves_no_admitted_orphan() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("pre-projection-cancel");
    let (_task_handle, task_worktree) = native_task_worktree(
        &context,
        "pre-projection-cancel",
        &checkout,
        "interrupted-launcher",
    );
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");
    let cook_id = "cancel-interrupted-pre-projection";
    let pause_marker = context.root().join("controller-started");
    let mut launcher = context.command(TestBinary::HomeboyFixture);
    launcher
        // Keep the blocked child bounded after its interrupted launcher cannot
        // publish the token that authorizes Cook materialization.
        .env("HOMEBOY_COOK_DETACH_HANDOFF_TIMEOUT_MS", "1000")
        .env(
            "HOMEBOY_TEST_LOCAL_COOK_PAUSE_AFTER_CONTROLLER_START_PATH",
            &pause_marker,
        )
        .args([
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--run-id",
            cook_id,
            "--repo",
            "pre-projection-cancel",
            "--backend",
            "fixture",
            "--prompt",
            "cancel before child projection",
            "--wait",
            "--base",
            "main",
            "--cwd",
            task_worktree.to_str().expect("task worktree path"),
            "--to-worktree",
            task_worktree.to_str().expect("task worktree path"),
            "--verify",
            "true",
            "--max-attempts",
            "1",
            "--no-finalize",
        ]);
    let mut launcher = launcher.spawn().expect("start detached Cook launcher");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pause_marker.exists() {
        assert!(
            Instant::now() < deadline,
            "launcher did not reach the controller-start/pre-projection boundary"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let claimed = lifecycle_store
        .read_record(cook_id)
        .expect("read paused launcher claim");
    let launcher_owner_pid = claimed
        .detached_handoff()
        .unwrap()
        .launcher_pid()
        .expect("persisted launcher owner PID");

    let mut cancel = context.command(TestBinary::HomeboyFixture);
    cancel.args(["agent-task", "cancel", cook_id]);
    let cancelled = bounded_output(cancel);
    assert!(
        cancelled.status.success(),
        "cancel interrupted launcher: {}",
        String::from_utf8_lossy(&cancelled.stdout)
    );
    let killed = unsafe { libc::kill(i32::try_from(launcher_owner_pid).unwrap(), libc::SIGKILL) };
    assert_eq!(killed, 0, "interrupt routed launcher owner");
    launcher.wait().expect("reap interrupted launcher");

    let mut status = context.command(TestBinary::HomeboyFixture);
    status.args(["agent-task", "status", cook_id, "--json"]);
    let status = bounded_output(status);
    let status_stdout = String::from_utf8_lossy(&status.stdout);
    assert!(status.status.success(), "{status_stdout}");
    let lifecycle: serde_json::Value =
        serde_json::from_str(&status_stdout).expect("terminal lifecycle status JSON");
    assert_eq!(lifecycle["data"]["state"], "cancelled", "{status_stdout}");
    assert!(
        lifecycle["data"]["run"].as_str() == Some(cook_id),
        "the requested durable parent remains the cancellation handle: {status_stdout}"
    );
    let crashed_parent = lifecycle_store
        .read_record(cook_id)
        .expect("read crashed launcher ownership");
    let launcher_pid = crashed_parent
        .detached_handoff()
        .unwrap()
        .launcher_pid()
        .expect("crashed launcher pid");
    let launcher_identity = crashed_parent
        .detached_handoff()
        .unwrap()
        .launcher
        .as_ref()
        .unwrap()
        .start_identity
        .clone()
        .expect("crashed launcher identity");
    let launcher_state = homeboy::core::process::process_identity_state_with_start_identity(
        launcher_pid,
        None,
        Some(&launcher_identity),
    );
    assert!(
        matches!(
            launcher_state,
            homeboy::core::process::ProcessIdentityState::Dead
                | homeboy::core::process::ProcessIdentityState::IdentityMismatch
        ),
        "crashed launcher {launcher_pid} remained {launcher_state:?}: {crashed_parent:?}"
    );
    assert!(
        !lifecycle_store.cook_index_exists(cook_id),
        "an interrupted pre-projection launcher must not admit an executable Cook"
    );
}

/// The orders in which a cancel and the daemon step's durable writes can
/// commit. The step or the cancel is held at the other side's commit, so each
/// order is exact rather than timed (#21148).
#[derive(Clone, Copy, Debug, PartialEq)]
enum CancelOrder {
    BeforeRecipeSave,
    AfterRecipeSave,
    BeforeAttemptRecord,
}

#[test]
fn a_cook_cancelled_before_its_recipe_is_saved_stays_cancelled() {
    assert_cancellation_is_final(CancelOrder::BeforeRecipeSave);
}

#[test]
fn a_cook_cancelled_after_its_recipe_is_saved_stays_cancelled() {
    assert_cancellation_is_final(CancelOrder::AfterRecipeSave);
}

#[test]
fn a_cook_cancelled_before_its_attempt_is_recorded_admits_no_attempt() {
    assert_cancellation_is_final(CancelOrder::BeforeAttemptRecord);
}

fn assert_cancellation_is_final(order: CancelOrder) {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("cancel-recipe-save");
    let (_task_handle, task_worktree) =
        native_task_worktree(&context, "cancel-recipe-save", &checkout, "race");
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");
    let cook_id = "cancel-around-recipe-save";
    let gate = |name: &str| context.root().join(format!("{name}.gate"));
    let (bind, save, saved, commit) = (gate("bind"), gate("save"), gate("saved"), gate("commit"));
    let reached = |gate: &Path| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !std::fs::read_to_string(gate).is_ok_and(|pid| !pid.is_empty()) {
            assert!(Instant::now() < deadline, "{} not reached", gate.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let release = |gate: &Path| std::fs::write(gate.with_extension("release"), "").unwrap();
    let before = order != CancelOrder::AfterRecipeSave;

    let mut launch = context.command(TestBinary::HomeboyFixture);
    if before {
        launch.env("HOMEBOY_TEST_COOK_ADMISSION_GATE", &bind).env(
            if order == CancelOrder::BeforeRecipeSave {
                "HOMEBOY_TEST_COOK_RECIPE_SAVE_GATE"
            } else {
                "HOMEBOY_TEST_COOK_ATTEMPT_COMMIT_GATE"
            },
            &save,
        );
    } else {
        launch.env("HOMEBOY_TEST_COOK_RECIPE_SAVED_GATE", &saved);
    }
    launch.args([
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--run-id",
        cook_id,
        "--repo",
        "cancel-recipe-save",
        "--backend",
        "fixture",
        "--prompt",
        "cancel around the recipe save",
        "--base",
        "main",
        "--cwd",
        task_worktree.to_str().expect("task worktree path"),
        "--to-worktree",
        task_worktree.to_str().expect("task worktree path"),
        "--verify",
        "true",
        "--max-attempts",
        "1",
        "--no-finalize",
    ]);
    let launched = bounded_output(launch);
    assert!(launched.status.success(), "{launched:?}");
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let job_id = store
        .read_record(cook_id)
        .expect("admitted Cook")
        .detached_handoff()
        .and_then(|handoff| handoff.supervisor_job_id.clone())
        .expect("admitted Cook step");
    let step_ended = || {
        let deadline = Instant::now() + Duration::from_secs(60);
        let job_id = job_id.parse().expect("step job id");
        loop {
            let jobs = JobStore::open_without_reconciliation(
                context
                    .data_dir()
                    .join(homeboy_core::paths::OBSERVATION_DB_FILENAME),
            )
            .expect("open controller job store");
            if jobs.get(job_id).expect("Cook step").status.is_terminal() {
                break;
            }
            assert!(Instant::now() < deadline, "the Cook step never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    // The step is held before it binds, so the cancel finds no process to
    // stop; or after its save, so the cancel stops it with the recipe durable.
    reached(if before { &bind } else { &saved });
    let mut cancel = context.command(TestBinary::HomeboyFixture);
    cancel
        .env("HOMEBOY_TEST_CANCEL_COMMIT_GATE", &commit)
        .args(["agent-task", "cancel", cook_id]);
    let cancelled = std::thread::spawn(move || bounded_output(cancel));
    if before {
        reached(&commit);
        release(&bind);
        reached(&save);
    } else {
        // The daemon settles the stopped step's exit before the cancel commits,
        // either while the cancel is held or before it gets that far.
        let deadline = Instant::now() + Duration::from_secs(60);
        while !store
            .read_record(cook_id)
            .expect("Cook")
            .state()
            .is_terminal()
        {
            assert!(Instant::now() < deadline, "the step's exit never settled");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    release(&commit);
    let cancelled = cancelled.join().expect("cancel");
    assert!(cancelled.status.success(), "{cancelled:?}");
    release(&save);
    step_ended();

    let run = |args: &[&str]| {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command.args(args);
        bounded_output(command)
    };
    let recipe: Option<serde_json::Value> = std::fs::read(
        context
            .data_dir()
            .join("agent-task-cooks")
            .join(cook_id)
            .join("recipe.json"),
    )
    .ok()
    .map(|raw| serde_json::from_slice(&raw).expect("durable recipe"));
    let mut ids = vec![cook_id.to_string()];
    ids.extend(recipe.iter().map(|recipe| {
        recipe["attempts"][0]["run_id"]
            .as_str()
            .unwrap()
            .to_string()
    }));
    let statuses = ids.iter().flat_map(|id| {
        [
            vec!["agent-task", "status", id, "--json"],
            vec!["agent-task", "status", id, "--exact", "--json"],
        ]
    });
    for args in statuses {
        let status = run(&args);
        let stdout = String::from_utf8_lossy(&status.stdout);
        assert!(status.status.success(), "{args:?}: {stdout}");
        let status: serde_json::Value = serde_json::from_str(&stdout).expect("status JSON");
        assert_eq!(status["data"]["state"], "cancelled", "{stdout}");
        assert!(!stdout.contains("agent-task recover"), "{stdout}");
    }
    let diagnose = run(&["agent-task", "diagnose", cook_id]);
    let diagnose = String::from_utf8_lossy(&diagnose.stdout);
    assert!(!diagnose.contains("agent-task recover"), "{diagnose}");
    // An operator who asks for the cancelled work anyway is refused too.
    for id in &ids {
        let recover = run(&["agent-task", "recover", id]);
        let stdout = String::from_utf8_lossy(&recover.stdout);
        assert!(!recover.status.success(), "{stdout}");
        let recover: serde_json::Value = serde_json::from_str(&stdout).expect("recover JSON");
        assert_eq!(recover["status"], "cancelled", "{stdout}");
    }
    assert_eq!(
        recipe.is_none(),
        order == CancelOrder::BeforeRecipeSave,
        "a cancelled Cook saved {recipe:?}"
    );
    assert!(!store.cook_index_exists(cook_id), "no attempt is admitted");
    for id in &ids[1..] {
        assert!(!store.record_exists(id).unwrap(), "{id} was admitted");
    }
}

/// A launcher that crashes after its Cook step was admitted leaves a
/// daemon-owned Cook, not an orphan, and no second launcher can start another
/// attempt for the same Cook id (#14528).
#[test]
fn launcher_crash_after_step_admission_leaves_the_cook_daemon_owned() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("pre-projection-crash");
    let (_task_handle, task_worktree) = native_task_worktree(
        &context,
        "pre-projection-crash",
        &checkout,
        "interrupted-launcher",
    );
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");
    let cook_id = "crash-interrupted-pre-projection";
    let stdout_path = context.root().join("launcher.stdout");
    let pause_marker = context.root().join("controller-started");
    let mut launcher = context.command(TestBinary::HomeboyFixture);
    launcher
        .env("HOMEBOY_COOK_DETACH_HANDOFF_TIMEOUT_MS", "1000")
        .env(
            "HOMEBOY_TEST_LOCAL_COOK_PAUSE_AFTER_CONTROLLER_START_PATH",
            &pause_marker,
        )
        .args([
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--base",
            "main",
            "--run-id",
            cook_id,
            "--repo",
            "pre-projection-crash",
            "--backend",
            "fixture",
            "--prompt",
            "crash before child projection",
            "--cwd",
            task_worktree.to_str().expect("task worktree path"),
            "--to-worktree",
            task_worktree.to_str().expect("task worktree path"),
            "--verify",
            "true",
            "--max-attempts",
            "1",
            "--no-finalize",
        ])
        .arg("--wait")
        .stdout(Stdio::from(std::fs::File::create(&stdout_path).unwrap()));
    let mut launcher = launcher.spawn().expect("start detached Cook launcher");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pause_marker.exists() {
        assert!(
            Instant::now() < deadline,
            "launcher did not reach the controller-start/pre-projection boundary"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let claimed = lifecycle_store
        .read_record(cook_id)
        .expect("read paused launcher claim");
    let launcher_owner_pid = claimed
        .detached_handoff()
        .unwrap()
        .launcher_pid()
        .expect("persisted launcher owner PID");
    assert_eq!(
        launcher_owner_pid as u32,
        launcher.id(),
        "the launcher itself holds durable pre-projection custody"
    );

    let killed = unsafe { libc::kill(i32::try_from(launcher_owner_pid).unwrap(), libc::SIGKILL) };
    assert_eq!(killed, 0, "crash routed launcher owner");
    launcher.wait().expect("reap crashed launcher");
    assert!(std::fs::read_to_string(stdout_path).unwrap().is_empty());

    // The step was admitted before the launcher died, so the daemon already
    // owns this Cook: the step child binds the handoff and the Cook runs to a
    // terminal state without its launcher.
    let deadline = Instant::now() + Duration::from_secs(180);
    let attempt_id = loop {
        let parent = lifecycle_store
            .read_record(cook_id)
            .expect("read handoff parent after launcher crash");
        let handoff = parent.detached_handoff().unwrap();
        if handoff.admission == agent_task_lifecycle::DetachedAdmission::Materialized {
            break handoff
                .attempt_run_id
                .clone()
                .expect("redirected handoff names its attempt");
        }
        assert!(
            Instant::now() < deadline,
            "Cook step did not materialize after its launcher died: {parent:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let parent = lifecycle_store
        .read_record(cook_id)
        .expect("read bound handoff parent");
    assert!(
        parent
            .detached_handoff()
            .unwrap()
            .supervisor_job_id
            .is_some(),
        "the step job owns the handoff: {parent:?}"
    );
    // Give execution its own budget after materialization has been observed.
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let attempt = lifecycle_store
            .read_record(&attempt_id)
            .expect("read step-owned attempt");
        if attempt.state().is_terminal() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "step-owned Cook did not terminalize: {attempt:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // A second launcher for the same Cook id cannot start another Cook.
    let mut replacement = context.command(TestBinary::HomeboyFixture);
    replacement
        .env("HOMEBOY_COOK_DETACH_HANDOFF_TIMEOUT_MS", "10000")
        .args([
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--base",
            "main",
            "--run-id",
            cook_id,
            "--repo",
            "pre-projection-crash",
            "--backend",
            "fixture",
            "--prompt",
            "crash before child projection",
            "--cwd",
            task_worktree.to_str().expect("task worktree path"),
            "--to-worktree",
            task_worktree.to_str().expect("task worktree path"),
            "--verify",
            "true",
            "--max-attempts",
            "1",
            "--no-finalize",
        ]);
    let replacement = bounded_output(replacement);
    assert!(
        !replacement.status.success(),
        "{}",
        String::from_utf8_lossy(&replacement.stdout)
    );
    assert_eq!(
        lifecycle_store
            .read_cook_index(cook_id)
            .expect("one durable Cook index")
            .latest_run_id,
        attempt_id,
        "the replacement launcher must not admit a second attempt"
    );
}

/// Piped stdio is not permission to turn an explicit local wait into a durable
/// handoff. This target fails during foreground resolution, which makes the
/// assertion bounded while proving the launcher did not emit a detach envelope.
#[test]
fn non_tty_local_wait_stays_foreground() {
    let output = homeboy(&[
        "--wait",
        "--placement",
        "local",
        "agent-task",
        "cook",
        "--backend",
        "fixture",
        "--prompt",
        "implement the fix",
        "--to-worktree",
        "missing@worktree",
        "--verify",
        "true",
    ]);

    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("homeboy/agent-task-cook-local-detach-handoff/v1"),
        "an explicit local wait must not return a detach handoff: {stdout}"
    );
    assert!(
        !stdout.contains("\"status\": \"in_flight\""),
        "an explicit local wait must not return an in-flight Cook report: {stdout}"
    );
}

/// A foreground client is an observer after acceptance, not the owner of local
/// provider work. Killing it must leave the daemon-supervised Cook to retain its
/// terminal artifacts (#12248).
#[test]
fn foreground_local_cook_survives_client_termination_with_artifacts() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("local-cook-durability");
    homeboy_core::test_support::run_git_fixture_command(
        &checkout,
        &[
            "remote",
            "add",
            "origin",
            checkout.to_str().expect("fixture checkout path"),
        ],
    );
    std::fs::create_dir_all(checkout.join("docs")).expect("create fixture docs directory");
    std::fs::write(checkout.join("docs/agent-task-smoke.md"), "before\n")
        .expect("seed fixture patch input");
    homeboy_core::test_support::run_git_fixture_command(
        &checkout,
        &["add", "docs/agent-task-smoke.md"],
    );
    homeboy_core::test_support::run_git_fixture_command(
        &checkout,
        &["commit", "-m", "seed fixture patch input"],
    );
    let component_id = "local-cook-durability";
    let (_task_handle, task_worktree) = native_task_worktree(
        &context,
        component_id,
        &checkout,
        "foreground-client-termination",
    );
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");
    let cook_id = "foreground-client-termination";
    let release_socket = context
        .invocation_runtime_dir()
        .join("provider-release.sock");
    let release = std::os::unix::net::UnixListener::bind(&release_socket)
        .expect("bind provider release socket");
    let client_stdout = context.root().join("foreground-client.stdout");
    let client_stderr = context.root().join("foreground-client.stderr");
    let mut client = context.command(TestBinary::HomeboyFixture);
    client
        .env("HOMEBOY_FIXTURE_PROVIDER_RELEASE_SOCKET", &release_socket)
        .env("GITHUB_ACTIONS", "true")
        .args([
            "--wait",
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--run-id",
            cook_id,
            "--repo",
            component_id,
            "--backend",
            "fixture",
            "--model",
            "fixture-model",
            "--prompt",
            "complete after the observing client exits",
            "--base",
            "main",
            "--cwd",
            task_worktree.to_str().expect("task worktree path"),
            "--to-worktree",
            task_worktree.to_str().expect("task worktree path"),
            "--verify",
            "true",
            "--max-attempts",
            "1",
            "--no-finalize",
        ])
        .stdout(Stdio::from(
            std::fs::File::create(&client_stdout).expect("create client stdout"),
        ))
        .stderr(Stdio::from(
            std::fs::File::create(&client_stderr).expect("create client stderr"),
        ));
    let mut client = client.spawn().expect("start foreground Cook client");

    // Prove actual provider execution through the public lifecycle resource,
    // independently of progress text and its output channel.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut status = context.command(TestBinary::HomeboyFixture);
        status.args(["agent-task", "status", cook_id, "--full"]);
        let provider_status = bounded_output(status);
        let provider_status_json =
            serde_json::from_slice::<serde_json::Value>(&provider_status.stdout)
                .expect("provider status JSON");
        if provider_status.status.success()
            && provider_status_json
                .pointer("/data/state")
                .and_then(serde_json::Value::as_str)
                == Some("running")
            && provider_status_json
                .pointer("/data/provider/state")
                .and_then(serde_json::Value::as_str)
                == Some("running")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Cook did not durably record running provider work: {provider_status_json}; client stdout={} stderr={}",
            std::fs::read_to_string(&client_stdout).unwrap_or_default(),
            std::fs::read_to_string(&client_stderr).unwrap_or_default(),
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    client.kill().expect("terminate observing client");
    client.wait().expect("reap observing client");
    // The provider cannot finish before the client is gone. This is a
    // synchronization barrier, not a timing window under CI load.
    use std::io::Write;
    let (mut provider, _) = release.accept().expect("accept running provider");
    provider
        .write_all(&[1])
        .expect("release provider after client exit");

    let deadline = Instant::now() + Duration::from_secs(60);
    let (output, completed, completed_json) = loop {
        let mut status = context.command(TestBinary::HomeboyFixture);
        status.args(["agent-task", "status", cook_id, "--json"]);
        let output = bounded_output(status);
        let completed = String::from_utf8_lossy(&output.stdout).into_owned();
        let completed_json =
            serde_json::from_str::<serde_json::Value>(&completed).expect("completed status JSON");
        if completed_json
            .pointer("/data/state")
            .and_then(serde_json::Value::as_str)
            == Some("succeeded")
        {
            break (output, completed, completed_json);
        }
        assert!(
            Instant::now() < deadline,
            "Cook did not terminalize after client termination: {completed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let terminal_provider_success = completed_json
        .pointer("/data/state")
        .and_then(serde_json::Value::as_str)
        == Some("succeeded")
        && completed_json
            .pointer("/data/artifacts")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|artifacts| {
                artifacts.iter().any(|artifact| {
                    artifact.get("kind").and_then(serde_json::Value::as_str) == Some("patch")
                })
            });
    assert!(
        output.status.success() && terminal_provider_success,
        "Cook did not complete after client termination: {completed}"
    );
    let completed_run_id = completed_json
        .pointer("/data/run")
        .and_then(serde_json::Value::as_str)
        .expect("completed run id");
    let mut artifacts = context.command(TestBinary::HomeboyFixture);
    artifacts.args(["runs", "artifacts", completed_run_id]);
    let artifacts = bounded_output(artifacts);
    assert!(
        artifacts.status.success()
            && String::from_utf8_lossy(&artifacts.stdout).contains("changes.patch"),
        "terminal patch retained: {}",
        String::from_utf8_lossy(&artifacts.stdout)
    );
}

/// Attached Cooks remain foreground observers. They must reach their normal
/// terminal execution path rather than returning deferred-admission output.
#[test]
fn attached_nonlocal_cook_observes_terminal_execution() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("attached-cook-terminal");
    let component_id = "attached-cook-terminal";
    let mut register = context.command(TestBinary::HomeboyFixture);
    register.args([
        "component",
        "create",
        "--local-path",
        checkout.to_str().expect("checkout path"),
    ]);
    let registered = bounded_output(register);
    assert!(
        registered.status.success(),
        "register Cook component failed"
    );
    let task_worktree = context.root().join("attached-cook-terminal-worktree");
    homeboy_core::test_support::run_git_fixture_command(
        &checkout,
        &[
            "worktree",
            "add",
            "-b",
            "attached-cook-terminal",
            task_worktree.to_str().expect("task worktree path"),
        ],
    );
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");
    let mut cook = context.command(TestBinary::HomeboyFixture);
    cook.env("GITHUB_ACTIONS", "true").args([
        "agent-task",
        "cook",
        "--wait",
        "--run-id",
        "attached-cook-terminal",
        "--repo",
        component_id,
        "--backend",
        "fixture",
        "--prompt",
        "complete while attached",
        "--base",
        "main",
        "--cwd",
        task_worktree.to_str().expect("task worktree path"),
        "--to-worktree",
        task_worktree.to_str().expect("task worktree path"),
        "--verify",
        "true",
        "--max-attempts",
        "1",
        "--no-finalize",
    ]);
    let output = bounded_output(cook);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("pending_resource_admission"),
        "attached Cook was deferred instead of observed: {stdout}"
    );
    assert!(
        stdout.contains("Cook terminal"),
        "attached Cook did not wait for terminal provider execution: {stdout}"
    );
}

/// `lab-or-local` authorizes the controller fallback when no Lab runner exists.
#[test]
fn no_runner_lab_or_local_cook_reaches_local_execution() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("lab-or-local-fallback");
    let (_task_handle, task_worktree) = native_task_worktree(
        &context,
        "lab-or-local-fallback",
        &checkout,
        "local-fallback",
    );
    let terminal_output = context.root().join("terminal.json");
    let mut cook = context.command(TestBinary::HomeboyFixture);
    cook.env("GITHUB_ACTIONS", "true");
    cook.args([
        "--placement",
        "lab-or-local",
        "--wait",
        "--output",
        terminal_output.to_str().unwrap(),
        "agent-task",
        "cook",
        "--backend",
        "fixture",
        "--prompt",
        "use the authorized local fallback",
        "--base",
        "main",
        "--repo",
        "lab-or-local-fallback",
        "--cwd",
        task_worktree.to_str().expect("task worktree path"),
        "--to-worktree",
        task_worktree.to_str().expect("task worktree path"),
        "--verify",
        "true",
        "--max-attempts",
        "1",
        "--no-finalize",
    ]);
    let output = bounded_output(cook);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let result: serde_json::Value =
        serde_json::from_slice(&std::fs::read(terminal_output).expect("terminal output"))
            .expect("Cook result JSON");

    assert!(
        !stdout.contains("pending_resource_admission"),
        "lab-or-local Cook was deferred instead of run locally: {stdout}"
    );
    assert!(
        result
            .pointer("/data/attempts/0/run_state")
            .and_then(serde_json::Value::as_str)
            == Some("Succeeded"),
        "routing did not reach local Cook execution: {stdout}"
    );
}

/// Historical runner recovery belongs to `runner exec`, never an unrelated
/// Cook admission. This invokes the actual detached Cook command path so the
/// ownership boundary remains observable.
#[test]
fn detached_cook_admission_does_not_schedule_unrelated_recovery_records() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) = homeboy_core::test_support::shared_committed_git_repo_fixture(
        "detached-recovery-admission",
    );
    let (_task_handle, task_worktree) = native_task_worktree(
        &context,
        "detached-recovery-admission",
        &checkout,
        "admission",
    );
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .expect("disable host-capacity admission for fixture worktree");
    let database = homeboy_core::paths::observation_db_in_root(&context.data_dir());
    let store = ObservationStore::open_initialized_at(&database).expect("open fixture store");
    for index in 0..100 {
        store
            .start_run_with_id(
                homeboy::core::observation::NewRunRecordBuilder::new("runner_execution")
                    .cwd_path(Path::new("/workspace"))
                    .metadata(serde_json::json!({
                        "kind": "runner_exec",
                        "runner_id": "unavailable-runner",
                        "runner_job_id": format!("stale-job-{index}"),
                    }))
                    .build(),
                format!("stale-runner-exec-{index}"),
            )
            .expect("seed stale runner execution");
    }
    drop(store);

    let mut command = context.command(TestBinary::HomeboyFixture);
    command
        .env("HOMEBOY_COOK_DETACH_HANDOFF_TIMEOUT_MS", "30000")
        .args([
            "--placement",
            "local",
            "agent-task",
            "cook",
            "--backend",
            "fixture",
            "--prompt",
            "admit despite stale runner records",
            "--base",
            "main",
            "--repo",
            "detached-recovery-admission",
            "--cwd",
            task_worktree.to_str().expect("task worktree path"),
            "--to-worktree",
            task_worktree.to_str().expect("task worktree path"),
            "--verify",
            "true",
            "--max-attempts",
            "1",
            "--no-finalize",
        ]);
    let started = Instant::now();
    let output = bounded_output(command);
    // The handoff itself is capped at thirty seconds above. Leave enough room for
    // concurrent controller-runtime pins in this integration binary; this
    // bound detects recovery blocking rather than host-local fixture startup.
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "Cook admission must not wait for stale daemon recovery"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    let receipt: serde_json::Value = serde_json::from_str(&stdout).expect("launch receipt");
    assert_eq!(receipt["state"], "queued", "{stdout}");

    let store = ObservationStore::open_initialized_at(&database).expect("reopen fixture store");
    assert!(store
        .list_runs(RunListFilter {
            kind: Some("runner_exec_recovery".to_string()),
            ..RunListFilter::default()
        })
        .expect("list recovery owners")
        .is_empty());
    assert!(store
        .list_runs(RunListFilter {
            kind: Some("runner_exec_recovery_child".to_string()),
            ..RunListFilter::default()
        })
        .expect("list recovery children")
        .is_empty());
}

/// Launching the same Cook for a task URL twice is idempotent: both launches
/// exit 0 with the same Cook ID. A launch with a different prompt is refused
/// before runner admission, naming the prompt and the in-flight Cook (#20476).
#[test]
fn identical_task_cook_relaunch_follows_the_pending_cook() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("duplicate-task-url");
    let gate = context.root().join("admission.gate");
    let submit = |prompt: &str| {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command
            .env("HOMEBOY_TEST_COOK_ADMISSION_GATE", &gate)
            .args([
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--backend",
                "fixture",
                "--repo",
            ])
            .arg(&checkout)
            .args([
                "--task-url",
                "https://tracker.example/tasks/20068",
                "--base",
                "main",
                "--head",
                "fix/duplicate",
                "--prompt",
                prompt,
                "--no-finalize",
            ]);
        bounded_output(command)
    };
    let first = submit("duplicate Cook");
    assert!(first.status.success(), "{first:?}");
    let first_stdout = std::str::from_utf8(&first.stdout).expect("Cook stdout");
    let receipt: serde_json::Value =
        serde_json::from_str(first_stdout.lines().next().expect("receipt line"))
            .expect("receipt JSON");
    let cook_id = receipt["run_id"].as_str().expect("pending Cook id");

    let again = submit("duplicate Cook");
    let stdout = std::str::from_utf8(&again.stdout).expect("Cook stdout");
    assert_eq!(again.status.code(), Some(0), "{stdout}");
    let envelope: serde_json::Value = serde_json::from_str(stdout).expect("Cook result JSON");
    assert_eq!(envelope["data"]["cook_id"], cook_id, "{stdout}");
    assert_eq!(envelope["data"]["deduplicated"], true, "{stdout}");

    let changed = submit("a different prompt");
    std::fs::write(gate.with_extension("release"), "").unwrap();
    let stderr = String::from_utf8_lossy(&changed.stderr);
    let stdout = std::str::from_utf8(&changed.stdout).expect("Cook stdout");
    assert_eq!(changed.status.code(), Some(2), "{stdout}\n{stderr}");
    assert!(
        !stderr.contains("checking runner resource admission"),
        "{stderr}"
    );
    assert!(
        stdout
            .lines()
            .next()
            .is_some_and(|line| line.contains(cook_id)),
        "{stdout}"
    );
    let envelope: serde_json::Value = serde_json::from_str(stdout).expect("Cook refusal JSON");
    let detail = &envelope["diagnostics"]["details"]["concurrent_task_cook"];
    assert_eq!(detail["cook_id"], cook_id, "{stdout}");
    assert_eq!(detail["differing_input"], "prompt", "{stdout}");
}

#[test]
fn duplicate_cook_admission_key_reuses_pending_cook() {
    let context = HermeticTestContext::new();
    let (_checkout_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("duplicate-admission-key");
    let gate = context.root().join("admission.gate");
    let submit = || {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command
            .env("HOMEBOY_TEST_COOK_ADMISSION_GATE", &gate)
            .args([
                "--placement",
                "local",
                "agent-task",
                "cook",
                "--backend",
                "fixture",
                "--repo",
            ])
            .arg(&checkout)
            .args([
                "--base",
                "main",
                "--head",
                "fix/key",
                "--prompt",
                "keyed Cook",
                "--no-finalize",
                "--admission-key",
                "fixture-key",
            ]);
        let output = bounded_output(command);
        assert!(output.status.success(), "{output:?}");
        output
    };
    let first = submit();
    let receipt: serde_json::Value = serde_json::from_slice(&first.stdout).expect("launch receipt");
    let cook_id = receipt["run_id"].as_str().expect("pending Cook id");
    assert_eq!(receipt["state"], "queued");

    let duplicate = submit();
    std::fs::write(gate.with_extension("release"), "").unwrap();
    let stderr = String::from_utf8_lossy(&duplicate.stderr);
    let stdout = std::str::from_utf8(&duplicate.stdout).expect("Cook stdout");
    assert!(
        !stderr.contains("checking runner resource admission"),
        "{stderr}"
    );
    assert!(
        stdout
            .lines()
            .next()
            .is_some_and(|line| line.contains(cook_id)),
        "{stdout}"
    );
    let envelope: serde_json::Value = serde_json::from_str(stdout).expect("keyed Cook result JSON");
    assert_eq!(envelope["data"]["cook_id"], cook_id);
}

#[test]
fn cook_list_pages_large_history_without_contacting_runner() {
    use homeboy_core::observation::NewRunRecordBuilder;

    let context = HermeticTestContext::new();
    let store =
        ObservationStore::open_initialized_for_lifecycle_in_roots(&context.path_roots()).unwrap();
    let servers = context.config_dir().join("servers");
    std::fs::create_dir_all(&servers).unwrap();
    std::fs::write(servers.join("lab.json"), r#"{"host":"fixture.invalid","user":"fixture","runner":{"workspace_root":"/fixture","homeboy_path":"/fixture/homeboy"}}"#).unwrap();
    let bin = context.root().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let marker = context.root().join("ssh-contacted");
    homeboy_test_support::write_executable(
        &bin.join("ssh"),
        "#!/bin/sh\ntouch \"$COOK_LIST_SSH_MARKER\"\nexit 1\n",
        0o755,
    )
    .unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    for i in 0..2_000 {
        let id = format!("agent-task-list-{i:04}");
        let record = agent_task_lifecycle::AgentTaskRunRecord::new_queued(
            &id,
            "test-plan",
            "",
            "2026-12-01T00:00:00Z",
        );
        store
            .start_run_with_id(
                NewRunRecordBuilder::new("agent-task")
                    .metadata(serde_json::json!({"agent_task_run": record}))
                    .build(),
                id,
            )
            .unwrap();
    }
    let page = |cursor: Option<&serde_json::Value>| {
        let mut command = context.command(TestBinary::HomeboyFixture);
        command
            .env("PATH", &path)
            .env("COOK_LIST_SSH_MARKER", &marker)
            .args(["--placement", "lab", "agent-task", "list", "--json"]);
        if let Some(cursor) = cursor {
            command.arg("--cursor").arg(cursor.to_string());
        }
        let started = Instant::now();
        let output = bounded_output(command);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "list exceeded its latency budget"
        );
        assert!(output.status.success(), "{output:?}");
        assert!(!marker.exists(), "list contacted the runner");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["data"].clone()
    };
    let first = page(None);
    assert_eq!(first["count"], 50, "{first}");
    assert!(first["next_cursor"].is_object(), "{first}");
    let second = page(Some(&first["next_cursor"]));
    assert_eq!(second["count"], 50, "{second}");
    assert!(first["entities"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| second["entities"]
            .as_array()
            .unwrap()
            .iter()
            .all(|other| row["cook_id"] != other["cook_id"])));
}

#[test]
fn required_lab_route_without_a_selected_runner_fails_deterministically() {
    let context = HermeticTestContext::new();
    let mut command = context.command(TestBinary::HomeboyFixture);
    command
        // Resource admission is tested independently. This routing test needs
        // the no-runner diagnostic even when the host is deliberately warm.
        .env("GITHUB_ACTIONS", "true")
        .args(["--placement", "lab", "review", "lint"]);
    let output = bounded_output(command);

    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("required Lab placement has no selected ready runner")
            || stderr.contains("required Lab placement has no selected ready runner"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(!stdout.contains("worktree provider"));
    assert!(!stderr.contains("worktree provider"));
}
