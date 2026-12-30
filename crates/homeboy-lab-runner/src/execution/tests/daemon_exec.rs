//! Daemon `/exec` end-to-end tests that require the real runner exec driver.
//!
//! The daemon `/exec` endpoint routes command execution through the
//! `RunnerExecDriver` hook, whose real implementation lives in this runner
//! crate. These tests register the real driver, so the command runs for real
//! and the result events, exit codes, captured stdout/stderr, and patch
//! artifacts are exercised end to end.

use homeboy_core::api_jobs::{Job, JobEventKind, JobStatus, JobStore};
use homeboy_core::daemon::route_with_body;
use homeboy_core::observation::ObservationStore;
use homeboy_core::test_support::{direct_exec_body, HomeGuard};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod adopted_output;

use crate::runner_staging_operation::SourceArtifactTransfer;
use crate::runner_staging_store::RemoteRunnerStagingRequest;

/// Register the runner-side exec driver the daemon `/exec` route drives.
/// Production wires this at CLI startup; the registration is an idempotent
/// process-global slot, so registering per test is safe.
fn register_driver() {
    crate::register_runner_daemon_exec_driver();
}

fn write_runner_config(id: &str, value: &serde_json::Value) {
    let dir = homeboy_core::paths::homeboy()
        .expect("homeboy dir")
        .join("runners");
    std::fs::create_dir_all(&dir).expect("create runners dir");
    std::fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_string_pretty(value).expect("serialize runner"),
    )
    .expect("write runner config");
}

fn create_lab_local_runner() -> HomeGuard {
    let home = HomeGuard::new();
    write_runner_config(
        "lab-local",
        &serde_json::json!({"id": "lab-local", "kind": "local"}),
    );
    home
}

fn wait_for_job(store: &JobStore, job_id: &str) -> Job {
    let id = uuid::Uuid::parse_str(job_id).expect("uuid");
    // 30s covers patch/diff capture under host contention; the loop returns
    // as soon as the job is terminal.
    for _ in 0..1500 {
        let job = store.get(id).expect("job");
        if matches!(
            job.status,
            JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled
        ) {
            return job;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    store.get(id).expect("job")
}

fn staged_envelope(
    source: &std::path::Path,
    command: Vec<String>,
    run_id: &str,
) -> crate::runner_staging_operation::RemoteRunnerStagingEnvelope {
    let mut envelope = crate::runner_staging_operation::tests_support::envelope();
    envelope.handoff.run_id = run_id.to_string();
    envelope.handoff.idempotency_key = run_id.to_string();
    envelope.handoff.runner_id = "lab-local".to_string();
    envelope.handoff.recipe.run_id = run_id.to_string();
    envelope.handoff.recipe.runner_id = "lab-local".to_string();
    envelope.handoff.recipe.placement_decision =
        homeboy_core::lab_routing::compatibility_placement_decision(
            homeboy_lab_contract::Placement::Lab,
            Some("lab-local"),
            false,
        );
    envelope.handoff.recipe.normalized_args = command;
    envelope.materialization.authority_id = format!("authority-{run_id}");
    envelope.materialization.workspace_key = run_id.to_string();
    envelope.materialization.source_artifact = Some(
        SourceArtifactTransfer::from_directory(format!("source-{run_id}"), source)
            .expect("bounded source package"),
    );
    envelope.validate().expect("staged envelope");
    envelope
}

fn stage_request(
    store: &JobStore,
    path: &str,
    envelope: &crate::runner_staging_operation::RemoteRunnerStagingEnvelope,
) -> serde_json::Value {
    let response = route_with_body(
        "POST",
        path,
        Some(
            serde_json::to_value(RemoteRunnerStagingRequest::new(envelope.clone()))
                .expect("serialize staging request"),
        ),
        store,
    );
    assert_eq!(response.status_code, 200, "{}", response.body);
    response.body["body"].clone()
}

fn staged_job_id(response: &serde_json::Value) -> String {
    response["receipt"]["handoff"]["runner_job_id"]
        .as_str()
        .expect("staged runner job id")
        .to_string()
}

fn direct_submission(command: Vec<&str>, submission_key: &str) -> serde_json::Value {
    direct_exec_body(
        serde_json::json!({
            "runner_id": "lab-local",
            "cwd": std::env::current_dir().expect("cwd").display().to_string(),
            "command": command,
        }),
        submission_key,
    )
}

#[cfg(target_os = "linux")]
#[test]
fn resource_metrics_cpu_modes_through_daemon_exec() {
    homeboy_core::job_cgroup::test_support::run_in_delegated_scope(
        "execution::tests::daemon_exec::delegated_cpu_modes_through_daemon_exec",
        &[],
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "inner half of resource_metrics_cpu_modes_through_daemon_exec"]
fn delegated_cpu_modes_through_daemon_exec() {
    use serde_json::json;
    use std::time::{Duration, Instant};

    if !homeboy_core::job_cgroup::test_support::inside_delegated_scope() {
        return;
    }
    let jobs = crate::initialize_job_cgroups().expect("delegated job tree");
    let subtree = std::fs::read_to_string(jobs.join("cgroup.subtree_control")).unwrap();
    let host = std::thread::available_parallelism().unwrap().get();
    if !subtree.split_whitespace().any(|name| name == "cpu") {
        eprintln!("skipping CPU modes test: needs CPU delegation");
        return;
    }
    let _home = create_lab_local_runner();
    let workspace = tempfile::tempdir().unwrap();
    let _pressure = homeboy_core::test_support::EnvVarGuard::set(
        homeboy_core::runner_pressure::SAMPLE_ENV,
        "{}",
    );
    register_driver();
    let store = JobStore::default();
    let executable = std::env::current_exe().unwrap();
    let submit = |key: &str, command: serde_json::Value, cpus: Option<usize>| {
        let mut payload = direct_exec_body(
            json!({
                "runner_id": "lab-local", "cwd": workspace.path(), "command": command,
            }),
            key,
        );
        payload["submission"]["envelope"]["lifecycle"] = json!({"kind": "gate"});
        if let Some(cpus) = cpus {
            payload["submission"]["envelope"]["dispatch"]["cpus"] = json!(cpus);
        }
        let reply = route_with_body("POST", "/exec", Some(payload), &store);
        assert_eq!(reply.status_code, 200, "{}", reply.body);
        reply.body["body"]["job"]["id"].as_str().unwrap().to_owned()
    };
    let poll = |condition: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "timed out observing CPU admission"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let status = |id: &str| {
        let reply = route_with_body("GET", &format!("/jobs/{id}"), None, &store);
        assert_eq!(reply.status_code, 200, "{}", reply.body);
        reply.body["body"].clone()
    };
    let assert_grant = |grant: &serde_json::Value, mode, cpus| {
        assert_eq!(grant["mode"], mode, "{grant}");
        assert_eq!(grant["cpus"], json!(cpus), "{grant}");
        assert_eq!(grant["enforced"], true);
        assert!(grant["nr_throttled"].is_number());
        assert!(grant["throttled_usec"].is_number());
    };
    let mut held = Vec::new();
    for (mode, cpus, expected_quota) in [("max", Some(1), "100000"), ("weight", None, "max")] {
        let ready = workspace.path().join(format!("{mode}-ready"));
        let release = workspace.path().join(format!("{mode}-release"));
        let probe = if cpus.is_some() {
            format!(
                "'{}' --ignored --exact execution::tests::daemon_exec::cpu_worker_probe --nocapture || exit; ",
                executable.display(),
            )
        } else {
            String::new()
        };
        let script = format!(
            "{probe}touch '{}'; for i in $(seq 1200); do [ ! -e '{}' ] || exit 0; sleep 0.1; done; exit 1",
            ready.display(), release.display(),
        );
        let id = submit(mode, json!(["/bin/sh", "-c", script]), cpus);
        poll(&mut || ready.exists());
        let dir = jobs.join(&id);
        let quota = std::fs::read_to_string(dir.join("cpu.max")).unwrap();
        let weight = std::fs::read_to_string(dir.join("cpu.weight")).unwrap();
        assert_eq!(quota.split_whitespace().next(), Some(expected_quota));
        if cpus.is_some() {
            assert_eq!(quota.trim(), "100000 100000");
        }
        assert_eq!(weight.trim(), "100");
        let grant = &status(&id)["cpu_grant"];
        assert_grant(grant, mode, cpus);
        eprintln!(
            "CPU admission evidence: host={host}, cgroup={}, cpu.max={}, cpu.weight={}, status={grant}",
            dir.display(), quota.trim(), weight.trim(),
        );
        held.push((id, mode, cpus, release));
    }

    let queued = submit("cpu-full-host", json!(["/bin/true"]), Some(host));
    poll(&mut || status(&queued)["admission"]["pending_admission_reason"] == "cpu_capacity");
    assert_eq!(status(&queued)["job"]["status"], "queued");
    assert!(!jobs.join(&queued).exists());
    let weighted_id = &held[1].0;
    for (id, mode, cpus, release) in &held {
        let (mode, cpus) = (*mode, *cpus);
        std::fs::write(release, "").unwrap();
        assert_eq!(wait_for_job(&store, id).status, JobStatus::Succeeded);
        let events = route_with_body("GET", &format!("/jobs/{id}/events"), None, &store);
        assert_eq!(events.status_code, 200, "{}", events.body);
        let result = events.body["body"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["kind"] == "result")
            .expect("result event");
        let grant = &result["data"]["metrics"]["usage"]["cpu_grant"];
        assert_grant(grant, mode, cpus);
        assert_eq!(&status(id)["cpu_grant"], grant);
        if cpus.is_some() {
            let stdout = result["data"]["stdout"].as_str().unwrap();
            assert!(stdout.contains("self-sized workers=1"), "{stdout}");
            // The full-host grant fits as soon as the capped job exits, even
            // though the weighted job is still running.
            assert_eq!(wait_for_job(&store, &queued).status, JobStatus::Succeeded);
            assert_eq!(status(weighted_id)["job"]["status"], "running");
            eprintln!("Full-host grant waited for cpu_capacity, then ran alongside the weighted job; capped child self-sized to one worker");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "runs as a self-sizing child inside a runner job"]
fn cpu_worker_probe() {
    let count = std::thread::available_parallelism().unwrap().get();
    let workers = (0..count)
        .map(|_| std::thread::spawn(|| ()))
        .collect::<Vec<_>>();
    for worker in workers {
        worker.join().unwrap();
    }
    println!("self-sized workers={count}");
}

#[test]
fn typed_daemon_exec_resubmission_reuses_the_active_job() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    let _home = create_lab_local_runner();
    let store = JobStore::default();
    // Hold the first execution open until the retry has been answered, so the
    // retry deterministically observes an active execution under any load.
    let gate = tempfile::tempdir().expect("gate root");
    let gate_path = gate.path().join("release");
    let script = format!(
        "n=0; while [ ! -e '{}' ] && [ $n -lt 2400 ]; do sleep 0.05; n=$((n+1)); done; printf typed",
        gate_path.display()
    );
    let payload = direct_submission(vec!["sh", "-c", &script], "typed-daemon-run");

    let response = route_with_body("POST", "/exec", Some(payload.clone()), &store);
    assert_eq!(response.status_code, 200);
    let job_id = response.body["body"]["job"]["id"]
        .as_str()
        .expect("job id")
        .to_string();
    let retry = route_with_body("POST", "/exec", Some(payload), &store);
    assert_eq!(retry.status_code, 200);
    assert_eq!(retry.body["body"]["job"]["id"], job_id);
    assert_eq!(retry.body["body"]["idempotent_resubmission"], true);
    std::fs::write(&gate_path, "").expect("release the first execution");
    assert_eq!(wait_for_job(&store, &job_id).status, JobStatus::Succeeded);
}

#[test]
fn typed_daemon_exec_rejects_submitted_authority_before_owner_registration() {
    if crate::test_support::isolated_process() {
        return;
    }
    let _home = create_lab_local_runner();
    let store = JobStore::default();
    let mut payload = direct_submission(vec!["sh", "-c", "printf no"], "typed-authority");
    payload["workspace_owner_request"] = serde_json::json!({
        "workspace": {
            "schema": homeboy_core::workspace_claim::WORKSPACE_IDENTITY_SCHEMA,
            "kind": "test",
            "locator": "typed-authority",
        },
        "owner_id": "owner",
        "ttl_ms": 1000,
    });
    // Keep the submitted authority well-formed so this reaches the admission
    // policy rather than failing earlier during JSON deserialization.
    payload["submission"]["workspace_claim_binding"] = serde_json::json!({
        "workspace": payload["workspace_owner_request"]["workspace"].clone(),
        "lifecycle_revision": 1,
    });

    let response = route_with_body("POST", "/exec", Some(payload), &store);
    assert_eq!(response.status_code, 400);
    assert!(response
        .body
        .to_string()
        .contains("not submitted workspace authority"));
}

#[test]
fn typed_daemon_exec_rejects_inline_secret_before_execution() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    let _home = create_lab_local_runner();
    let store = JobStore::default();
    let marker = std::path::PathBuf::from(std::env::var("HOME").expect("isolated HOME"))
        .join("inline-secret-executed");
    let mut payload = direct_submission(
        vec!["sh", "-c", &format!("printf ran > {}", marker.display())],
        "typed-inline-secret",
    );
    payload["submission"]["envelope"]["dispatch"]["env"]["TOKEN"] =
        serde_json::json!("inline-secret");
    payload["submission"]["envelope"]["secret_env"] = serde_json::to_value(
        homeboy_core::secret_env_plan::SecretEnvPlan::from_secret_env_names(["TOKEN".to_string()]),
    )
    .expect("serialize secret plan");

    let response = route_with_body("POST", "/exec", Some(payload), &store);
    assert_eq!(response.status_code, 400);
    assert!(response
        .body
        .to_string()
        .contains("cannot accept inline secret env values"));
    assert!(response.body["body"]["job"].is_null());
    assert!(!marker.exists());
}

#[test]
fn direct_staging_concurrent_replays_preserve_source_mutations_and_environment() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    crate::register_runner_staging_provider();
    let _home = create_lab_local_runner();
    let source = tempfile::tempdir().expect("source");
    let marker_root = tempfile::tempdir().expect("marker");
    let marker = marker_root.path().join("executed");
    std::fs::write(source.path().join("input.txt"), "sealed input\n").expect("source input");
    let run_id = format!("direct-staged-{}", uuid::Uuid::new_v4());
    let mut envelope = staged_envelope(
        source.path(),
        vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "set -e; test \"$STAGED_PUBLIC\" = preserved; test \"$(cat input.txt)\" = 'sealed input'; printf 'sealed stdout'; printf changed > input.txt; sleep 0.1; test \"$(cat input.txt)\" = changed; printf x >> '{}'",
                marker.display()
            ),
        ],
        &run_id,
    );
    envelope
        .handoff
        .recipe
        .job_override_env
        .insert("STAGED_PUBLIC".to_string(), "preserved".to_string());
    let store = JobStore::default();

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let submissions = (0..2)
        .map(|_| {
            let store = store.clone();
            let envelope = envelope.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                stage_request(&store, "/runner/staging/direct", &envelope)
            })
        })
        .collect::<Vec<_>>();
    let responses = submissions
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(responses[0]["receipt"], responses[1]["receipt"]);
    let direct = &responses[0];
    let job_id = staged_job_id(direct);
    let terminal = wait_for_job(&store, &job_id);
    assert_eq!(terminal.status, JobStatus::Succeeded);
    let result = store
        .events(terminal.id)
        .expect("events")
        .into_iter()
        .find(|event| event.kind == JobEventKind::Result)
        .and_then(|event| event.data)
        .expect("execution result");
    assert_eq!(result["stdout"], "sealed stdout");
    assert_eq!(std::fs::read_to_string(&marker).expect("marker"), "x");

    let replay = stage_request(&store, "/runner/staging/direct", &envelope);
    assert_eq!(replay["receipt"], direct["receipt"]);
    assert_eq!(staged_job_id(&replay), job_id);
    assert_eq!(wait_for_job(&store, &job_id).status, JobStatus::Succeeded);
    assert_eq!(std::fs::read_to_string(&marker).expect("marker"), "x");
}

#[test]
fn direct_staging_preserves_nonzero_child_failure() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    crate::register_runner_staging_provider();
    let _home = create_lab_local_runner();
    let source = tempfile::tempdir().expect("source");
    std::fs::write(source.path().join("input.txt"), "failure input\n").expect("source input");
    let run_id = format!("direct-staged-failure-{}", uuid::Uuid::new_v4());
    let envelope = staged_envelope(
        source.path(),
        vec![
            "sh".to_string(),
            "-c".to_string(),
            "test \"$(cat input.txt)\" = 'failure input' && printf staged-out; printf staged-err >&2; exit 23".to_string(),
        ],
        &run_id,
    );
    let store = JobStore::default();
    let response = stage_request(&store, "/runner/staging/direct", &envelope);
    let job_id = staged_job_id(&response);
    let terminal = wait_for_job(&store, &job_id);
    assert_eq!(terminal.status, JobStatus::Failed);
    let result = store
        .events(terminal.id)
        .expect("events")
        .into_iter()
        .find(|event| event.kind == JobEventKind::Result)
        .and_then(|event| event.data)
        .expect("execution result");
    assert_eq!(result["exit_code"], 23);
    assert_eq!(result["stdout"], "staged-out");
    assert_eq!(result["stderr"], "staged-err");
}

#[test]
#[cfg(unix)]
fn direct_staging_cancels_through_the_job_endpoint_and_reaps_the_child() {
    register_driver();
    crate::register_runner_staging_provider();
    let _home = create_lab_local_runner();
    let source = tempfile::tempdir().expect("source");
    std::fs::write(source.path().join("input"), "sealed").unwrap();
    let evidence = tempfile::tempdir().expect("child evidence");
    let pid_path = evidence.path().join("pid");
    let late_path = evidence.path().join("late");
    let envelope = staged_envelope(
        source.path(),
        vec![
            "sh".to_string(),
            "-c".to_string(),
            format!(
                "printf '%s' $$ > '{}'; sleep 30; printf late > '{}'",
                pid_path.display(),
                late_path.display()
            ),
        ],
        "direct-cancel",
    );
    let store = JobStore::default();
    let accepted = stage_request(&store, "/runner/staging/direct", &envelope);
    let id = staged_job_id(&accepted);
    // The shell creates the file before `printf` writes the PID, so wait for
    // parseable content rather than mere existence.
    let mut pid = None;
    for _ in 0..1500 {
        pid = std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|content| content.parse::<i32>().ok());
        if pid.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let pid = pid.expect("child started and recorded its PID");
    let cancelled = route_with_body("POST", &format!("/jobs/{id}/cancel"), None, &store);
    assert_eq!(cancelled.status_code, 200, "{}", cancelled.body);
    assert_eq!(wait_for_job(&store, &id).status, JobStatus::Cancelled);
    for _ in 0..100 {
        if unsafe { libc::kill(pid, 0) } != 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "cancelled child still exists"
    );
    assert!(!late_path.exists());
    let replay = stage_request(&store, "/runner/staging/direct", &envelope);
    assert_eq!(replay["receipt"], accepted["receipt"]);
    assert_eq!(wait_for_job(&store, &id).status, JobStatus::Cancelled);
}

#[test]
fn daemon_exec_does_not_require_runner_config_on_daemon_host() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    let _home = HomeGuard::new();
    let store = JobStore::default();
    let response = route_with_body(
        "POST",
        "/exec",
        Some(direct_exec_body(
            serde_json::json!({
                "runner_id": "homeboy-lab",
                "cwd": std::env::current_dir().expect("cwd"),
                "command": ["sh", "-c", "printf lab"]
            }),
            "daemon-host-without-runner-config",
        )),
        &store,
    );

    assert_eq!(response.status_code, 200);
    let job_id = response.body["body"]["job"]["id"]
        .as_str()
        .expect("job id")
        .to_string();
    let job = wait_for_job(&store, &job_id);
    let events = store.events(job.id).expect("events");
    assert_eq!(job.status, JobStatus::Succeeded, "job events: {events:#?}");

    assert!(events.iter().any(|event| {
        event
            .data
            .as_ref()
            .and_then(|data| data.get("execution_context"))
            .is_some_and(|evidence| {
                evidence["content_sha256"]
                    .as_str()
                    .is_some_and(|value| value.starts_with("sha256:"))
                    && evidence["context"]["runner_job_id"] == serde_json::json!(job.id.to_string())
            })
    }));
    let result = events
        .iter()
        .find(|event| event.kind == JobEventKind::Result)
        .and_then(|event| event.data.as_ref())
        .expect("result event");
    assert_eq!(result["runner_id"], "homeboy-lab");
    assert_eq!(result["stdout"], "lab");
    assert_eq!(result["source_snapshot"]["runner_id"], "homeboy-lab");
    assert_eq!(result["source_snapshot"]["sync_mode"], "existing_remote");
}

#[test]
#[cfg(target_os = "linux")]
fn direct_ssh_lab_job_retains_runner_telemetry_even_on_command_failure() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    let _home = create_lab_local_runner();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().join("checkout");
    std::fs::create_dir(&cwd).unwrap();
    let store = JobStore::default();
    let key = homeboy_lab_contract::LAB_HOST_TELEMETRY_KEY;
    let mut payload = direct_exec_body(
        serde_json::json!({
            "runner_id": "lab-local",
            "cwd": cwd,
            "command": ["sh", "-c", "mkdir -p ../checkout-homeboy-artifacts; printf test > ../checkout-homeboy-artifacts/result; sleep 0.5; exit 7"]
        }),
        "lab-telemetry-failure",
    );
    payload["submission"]["envelope"]["metadata"][key] = serde_json::json!({
        "controller": "homeboy 1.0.0+controller",
        "command_build": "homeboy 1.1.0+command",
        "transport": "direct_ssh",
        "has_workspace_artifacts": true,
    });
    let response = route_with_body("POST", "/exec", Some(payload), &store);
    assert_eq!(response.status_code, 200, "{}", response.body);
    let job = wait_for_job(&store, response.body["body"]["job"]["id"].as_str().unwrap());
    assert_eq!(job.status, JobStatus::Failed);
    let events = store.events(job.id).unwrap();
    let sample = events
        .iter()
        .find_map(|event| {
            (event.kind == JobEventKind::Progress)
                .then(|| event.data.as_ref()?.get(key))
                .flatten()
        })
        .expect("daemon-owned telemetry progress event");
    assert_eq!(sample["transport"], "direct_ssh");
    assert_eq!(sample["identity"]["controller"], "homeboy 1.0.0+controller");
    assert_eq!(
        sample["identity"]["command"]["build"],
        "homeboy 1.1.0+command"
    );
    assert_eq!(
        sample["identity"]["active_daemon"],
        homeboy_core::build_identity::current().display
    );
    assert_eq!(sample["identity"]["collector"]["role"], "active_daemon");
    for metric in [
        "memory_available_bytes",
        "swap_available_bytes",
        "host_process_count",
        "collector_rss_bytes",
    ] {
        assert!(
            sample[metric]["before"].is_u64() && sample[metric]["after"].is_u64(),
            "{metric}: {sample}"
        );
    }
    assert!(sample["load_average_1m"]["after"].is_number());
    assert!(sample["peak_job_rss_bytes"].is_u64());
    assert!(sample["peak_job_child_process_count"].is_u64());
    assert_eq!(sample["process_group"]["live_members_after"], 0);
    assert_eq!(
        std::fs::read(workspace.path().join("checkout-homeboy-artifacts/result")).unwrap(),
        b"test"
    );
    // The bounded artifact scan can return no measurement on a busy host.
    // The telemetry event and command result must still survive the failure.
    match sample.get("artifact_dir_growth_bytes") {
        Some(serde_json::Value::Null) => (),
        Some(growth) => assert!(growth.as_i64().is_some_and(|bytes| bytes >= 4), "{sample}"),
        None => panic!("missing artifact growth field: {sample}"),
    }
    let result = events
        .iter()
        .find(|event| event.kind == JobEventKind::Result)
        .unwrap()
        .data
        .as_ref()
        .unwrap();
    assert_eq!(result["exit_code"], 7);
    assert_eq!(&result[key], sample);
}

#[test]
fn exec_applies_request_env_to_daemon_command() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    let _home = create_lab_local_runner();
    let store = JobStore::default();
    let response = route_with_body(
        "POST",
        "/exec",
        Some(direct_exec_body(
            serde_json::json!({
                "runner_id": "lab-local",
                "cwd": std::env::current_dir().expect("cwd"),
                "command": ["sh", "-c", "printf '%s' \"$HOMEBOY_TEST_DAEMON_ENV\""],
                "env": {
                    "HOMEBOY_TEST_DAEMON_ENV": "ok"
                }
            }),
            "daemon-request-env",
        )),
        &store,
    );

    assert_eq!(response.status_code, 200);
    let job_id = response.body["body"]["job"]["id"]
        .as_str()
        .expect("job id")
        .to_string();
    let job = wait_for_job(&store, &job_id);
    assert_eq!(job.status, JobStatus::Succeeded);

    let events = store.events(job.id).expect("events");
    let result = events
        .iter()
        .find(|event| event.kind == JobEventKind::Result)
        .and_then(|event| event.data.as_ref())
        .expect("result event");
    assert_eq!(result["runner_id"], "lab-local");
    assert_eq!(
        result["cwd"],
        std::env::current_dir()
            .expect("cwd")
            .to_string_lossy()
            .to_string()
    );
    assert_eq!(
        result["command"],
        serde_json::json!(["sh", "-c", "printf '%s' \"$HOMEBOY_TEST_DAEMON_ENV\""])
    );
    assert_eq!(result["stdout"], "ok");
    assert_eq!(result["source_snapshot"]["runner_id"], "lab-local");
    assert_eq!(result["source_snapshot"]["sync_mode"], "existing_remote");
    assert!(result["metrics"]["duration_ms"].as_u64().is_some());
    if cfg!(target_os = "linux") {
        assert_eq!(result["metrics"]["source"], "linux_procfs_process_tree");
        if result["metrics"]["sample_count"].as_u64().unwrap_or(0) > 0 {
            assert!(result["metrics"].get("peak_rss_bytes").is_some());
        }
    }
}

#[test]
fn daemon_exec_injects_extension_env_and_redacts_provider_secret() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    let _home = HomeGuard::new();
    let _config = homeboy_core::test_support::EnvVarGuard::set(
        "HOMEBOY_CONFIG_ROOT",
        homeboy_core::paths::home_root()
            .expect("fixture home")
            .join(".config/homeboy"),
    );
    write_runner_config(
        "lab-local",
        &serde_json::json!({"id": "lab-local", "kind": "local"}),
    );
    let extension = tempfile::tempdir().expect("extension");
    let secret = extension.path().join("fixture-secret");
    std::fs::write(&secret, "runner-secret\n").expect("secret");
    std::fs::write(
        extension.path().join("fixture.json"),
        r#"{"id":"fixture","name":"Fixture","version":"1.2.3","env_provider":{"script":"env.sh","secret_env":["FIXTURE_SECRET"]}}"#,
    )
    .expect("manifest");
    homeboy_test_support::write_executable(extension.path().join("env.sh"), "#!/bin/sh\ntest -n \"$HOMEBOY_ENV_PROVIDER_COMMAND_PAYLOAD\" || exit 23\nprintf '%s\\n' '{\"FIXTURE_RUNTIME\":\"runner-local\",\"HOMEBOY_ACTIVE_RUN_ID\":\"provider-active\",\"HOMEBOY_RUN_ID\":\"provider-homeboy\",\"WORKFLOW_BENCH_RUN_ID\":\"provider-workflow\"}'\n", 0o755)
    .expect("provider");

    homeboy_core::extension::lifecycle::install(
        &extension.path().display().to_string(),
        Some("fixture"),
    )
    .expect("install fixture extension");
    let store = JobStore::default();
    let mut body = direct_exec_body(
        serde_json::json!({
            "runner_id": "lab-local",
            "cwd": std::env::current_dir().expect("cwd"),
            "command": ["sh", "-c", "test \"$FIXTURE_RUNTIME\" = runner-local && test -n \"$FIXTURE_SECRET\" && printf '%s|%s|%s|%s' \"$FIXTURE_SECRET\" \"$HOMEBOY_ACTIVE_RUN_ID\" \"$HOMEBOY_RUN_ID\" \"${WORKFLOW_BENCH_RUN_ID-unset}\""],
            "extension_env_providers": ["fixture"]
        }),
        "daemon-explicit-run",
    );
    body["runner"] = serde_json::json!({
        "id": "lab-local",
        "kind": "local",
        "secret_env": { "FIXTURE_SECRET": { "file": secret } }
    });
    let response = route_with_body("POST", "/exec", Some(body), &store);

    assert_eq!(response.status_code, 200);
    assert_eq!(
        response.body["body"]["request"]["extension_env_providers"]["providers"],
        serde_json::json!(["fixture"]),
        "enqueue retains only provider declarations; resolved output is produced after authenticated execution"
    );
    let job_id = response.body["body"]["job"]["id"]
        .as_str()
        .expect("job id")
        .to_string();
    let job = wait_for_job(&store, &job_id);
    let events = store.events(job.id).expect("events");
    let errors: Vec<_> = events
        .iter()
        .filter(|event| event.kind == JobEventKind::Error)
        .filter_map(|event| event.message.as_ref())
        .map(|message| message.replace("runner-secret", "[REDACTED]"))
        .collect();
    assert_eq!(
        job.status,
        JobStatus::Succeeded,
        "daemon errors: {errors:?}"
    );

    let result = events
        .into_iter()
        .find(|event| event.kind == JobEventKind::Result)
        .and_then(|event| event.data)
        .expect("result");
    assert!(!result.to_string().contains("runner-secret"));
    assert_eq!(
        result["stdout"],
        "[REDACTED]|daemon-explicit-run|daemon-explicit-run|unset"
    );
    let hints = result["diagnostic_hints"]
        .as_array()
        .expect("daemon result carries precedence diagnostics");
    let hint = hints
        .iter()
        .filter_map(serde_json::Value::as_str)
        .find(|hint| hint.contains("runner exec --run-id took precedence"))
        .expect("precedence hint");
    for name in [
        "HOMEBOY_ACTIVE_RUN_ID",
        "HOMEBOY_RUN_ID",
        "WORKFLOW_BENCH_RUN_ID",
    ] {
        assert!(hint.contains(name), "{hint}");
    }
    assert!(!hint.contains("provider-active"), "{hint}");
    assert_eq!(
        result["extension_env_providers"][0]["extension_id"],
        "fixture"
    );
    assert_eq!(
        result["extension_env_providers"][0]["secret_env_names"],
        serde_json::json!(["FIXTURE_SECRET"])
    );
}

#[test]
fn exec_failed_command_marks_job_failed_after_result_event() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    let _home = create_lab_local_runner();
    let store = JobStore::default();
    let response = route_with_body(
        "POST",
        "/exec",
        Some(direct_exec_body(
            serde_json::json!({
                "runner_id": "lab-local",
                "cwd": std::env::current_dir().expect("cwd"),
                "command": ["sh", "-c", "printf out; printf err >&2; exit 7"]
            }),
            "daemon-failed-command",
        )),
        &store,
    );

    assert_eq!(response.status_code, 200);
    let job_id = response.body["body"]["job"]["id"]
        .as_str()
        .expect("job id")
        .to_string();
    let job = wait_for_job(&store, &job_id);
    assert_eq!(job.status, JobStatus::Failed);

    // The terminal job status can become visible before the event stream does.
    // Wait for both records, but still fail if the Result never arrives.
    let mut events = store.events(job.id).expect("events");
    for _ in 0..1500 {
        let has_result = events
            .iter()
            .any(|event| event.kind == JobEventKind::Result);
        let has_failed_status = events.iter().any(|event| {
            event.kind == JobEventKind::Status
                && event.data.as_ref().and_then(|data| data["status"].as_str()) == Some("failed")
        });
        if has_result && has_failed_status {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        events = store.events(job.id).expect("events");
    }
    let result = events
        .iter()
        .find(|event| event.kind == JobEventKind::Result)
        .and_then(|event| event.data.as_ref())
        .expect("result event after bounded wait");
    assert_eq!(result["exit_code"], 7);
    assert_eq!(result["stdout"], "out");
    assert_eq!(result["stderr"], "err");

    let status_events: Vec<_> = events
        .iter()
        .filter(|event| event.kind == JobEventKind::Status)
        .collect();
    assert!(status_events.iter().all(|event| {
        event.data.as_ref().and_then(|data| data["status"].as_str()) != Some("succeeded")
    }));
    let final_status = status_events.last().expect("final status event");
    assert_eq!(final_status.data.as_ref().unwrap()["status"], "failed");
    assert_ne!(final_status.message.as_deref(), Some("job succeeded"));
}

#[test]
fn exec_capture_patch_records_remote_delta_artifact() {
    if crate::test_support::isolated_process() {
        return;
    }
    register_driver();
    let _home = create_lab_local_runner();
    let workspace = tempfile::tempdir().expect("workspace");
    std::fs::write(workspace.path().join("file.txt"), "before\n").expect("seed file");
    let source_snapshot = homeboy_core::source_snapshot::existing_remote(
        "lab-local",
        &workspace.path().display().to_string(),
        Some(workspace.path().display().to_string().as_str()),
    );
    let store = JobStore::default();
    let response = route_with_body(
        "POST",
        "/exec",
        Some(direct_exec_body(
            serde_json::json!({
                "runner_id": "lab-local",
                "cwd": workspace.path(),
                "command": ["sh", "-c", "printf 'after\n' > file.txt"],
                "capture_patch": true,
                "source_snapshot": source_snapshot,
            }),
            "daemon-capture-patch",
        )),
        &store,
    );

    assert_eq!(response.status_code, 200);
    let job_id = response.body["body"]["job"]["id"]
        .as_str()
        .expect("job id")
        .to_string();
    let job = wait_for_job(&store, &job_id);
    assert_eq!(format!("{:?}", job.status), "Succeeded");

    let events = store.events(job.id).expect("events");
    let result = events
        .iter()
        .rev()
        .filter_map(|event| event.data.as_ref())
        .find(|data| data.get("patch").is_some())
        .expect("patch result");
    let patch = &result["patch"];
    assert_eq!(patch["runner_id"], "lab-local");
    assert_eq!(patch["remote_path"], workspace.path().display().to_string());
    assert_eq!(patch["modified_files"], serde_json::json!(["file.txt"]));
    assert_eq!(patch["dirty_snapshot"], false);
    assert_eq!(patch["baseline_missing"], false);
    assert!(patch["patch_artifact_id"].as_str().is_some());

    let observation_store = ObservationStore::open_initialized().expect("observation store");
    let run_id = format!("runner-exec-{job_id}");
    let artifacts = observation_store
        .list_artifacts(&run_id)
        .expect("patch artifacts");
    assert_eq!(artifacts.len(), 1);
    let patch_body = std::fs::read_to_string(&artifacts[0].path).expect("patch file");
    assert!(patch_body.contains("-before"));
    assert!(patch_body.contains("+after"));
}
