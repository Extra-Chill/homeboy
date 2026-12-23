#![cfg(test)]

use std::sync::{Arc, Barrier};

use serde_json::json;

use super::store::RecoveredTerminalJob;
use super::*;
use crate::observation::{ArtifactRecord, RunRecord};

fn direct_local_runner(runner_id: &str) -> LocalRunnerJob {
    LocalRunnerJob {
        runner_id: runner_id.to_string(),
        command: vec!["homeboy".to_string(), "test".to_string()],
        cwd: Some("/srv/extrachill".to_string()),
        lifecycle: None,
        workspace_owner_lease: None,
    }
}

fn staged_runner_request(runner_id: &str) -> RemoteRunnerJobRequest {
    let mut request = remote_runner_request(runner_id, None);
    request.operation = "runner_staged_execution".to_string();
    request.metadata = Some(json!({
        "staged_source_artifact": { "id": "sealed:test" },
        "staged_workspace_materialization": { "workspace": "test" },
    }));
    request
}

#[test]
fn exact_staged_adoption_retains_uuid_and_replays() {
    let store = JobStore::default();
    let original = store
        .submit_runner_api_fixture(staged_runner_request("homeboy-lab"))
        .expect("queue original staged job");
    let expected = store
        .queued_staged_execution(original.id, "homeboy-lab")
        .expect("read authoritative staged envelope")
        .expect("queued staged envelope");
    assert_eq!(
        store
            .select_staged_direct_execution(original.id, "homeboy-lab")
            .expect("select direct execution"),
        Some(expected.clone())
    );
    let (adopted, created) = store
        .adopt_queued_staged_execution_for_local_runner(
            original.id,
            &expected,
            direct_local_runner("homeboy-lab"),
            None,
            json!({ "runner_id": "homeboy-lab" }),
            None,
        )
        .expect("adopt exact staged job");
    assert!(created);
    assert_eq!(adopted.id, original.id);
    assert!(store
        .queued_staged_execution(original.id, "homeboy-lab")
        .expect("inspect adopted job")
        .is_none());

    let replay = store
        .adopt_queued_staged_execution_for_local_runner(
            original.id,
            &expected,
            direct_local_runner("homeboy-lab"),
            None,
            json!({ "runner_id": "homeboy-lab" }),
            None,
        )
        .expect("replay adoption");
    assert_eq!(replay.0.id, original.id);
    assert!(!replay.1);
}

#[test]
fn concurrent_exact_staged_adoption_creates_one_local_executor() {
    let store = JobStore::default();
    let job = store
        .submit_runner_api_fixture(staged_runner_request("homeboy-lab"))
        .expect("queue staged job");
    let expected = store
        .queued_staged_execution(job.id, "homeboy-lab")
        .expect("read authoritative staged envelope")
        .expect("queued staged envelope");
    store
        .select_staged_direct_execution(job.id, "homeboy-lab")
        .expect("select direct execution");
    let barrier = Arc::new(Barrier::new(2));
    let first_store = store.clone();
    let first_expected = expected.clone();
    let first_barrier = Arc::clone(&barrier);
    let first = std::thread::spawn(move || {
        first_barrier.wait();
        first_store
            .adopt_queued_staged_execution_for_local_runner(
                job.id,
                &first_expected,
                direct_local_runner("homeboy-lab"),
                None,
                json!({}),
                None,
            )
            .expect("first adoption")
            .1
    });
    barrier.wait();
    let second = store
        .adopt_queued_staged_execution_for_local_runner(
            job.id,
            &expected,
            direct_local_runner("homeboy-lab"),
            None,
            json!({}),
            None,
        )
        .expect("second adoption")
        .1;
    assert_ne!(first.join().expect("join adoption"), second);
}

#[test]
fn selected_staged_execution_survives_restart() {
    let directory = tempfile::tempdir().expect("temporary durable store");
    let path = directory.path().join(crate::paths::OBSERVATION_DB_FILENAME);
    let store = JobStore::open_without_reconciliation(&path).expect("durable store");
    let job = store
        .submit_runner_api_fixture(staged_runner_request("homeboy-lab"))
        .expect("queue staged job");
    let selected = store
        .select_staged_direct_execution(job.id, "homeboy-lab")
        .expect("select direct execution")
        .expect("selected envelope");
    drop(store);

    let restarted = JobStore::open_without_reconciliation(&path).expect("restart store");
    assert_eq!(
        restarted
            .select_staged_direct_execution(job.id, "homeboy-lab")
            .expect("replay selection"),
        Some(selected)
    );
}

#[test]
fn new_daemon_lease_recovers_adopted_pre_worker_job_once() {
    let directory = tempfile::tempdir().expect("temporary durable store");
    let path = directory.path().join(crate::paths::OBSERVATION_DB_FILENAME);
    let old = JobStore::open_without_reconciliation(&path)
        .expect("durable store")
        .with_daemon_lease("old-daemon".to_string());
    let job = old
        .submit_runner_api_fixture(staged_runner_request("homeboy-lab"))
        .expect("queue staged job");
    let expected = old
        .select_staged_direct_execution(job.id, "homeboy-lab")
        .expect("select staged job")
        .expect("selected envelope");
    old.adopt_queued_staged_execution_for_local_runner(
        job.id,
        &expected,
        direct_local_runner("homeboy-lab"),
        Some(crate::source_snapshot::existing_remote(
            "homeboy-lab",
            "/prepared/workspace",
            Some("/prepared"),
        )),
        json!({}),
        None,
    )
    .expect("durably adopt without spawning worker");
    let old_worker_store = old.clone();
    drop(old);

    let recovered_store = JobStore::open_without_reconciliation(&path)
        .expect("reopen store")
        .with_daemon_lease("new-daemon".to_string());
    assert_eq!(
        recovered_store
            .staged_direct_execution_envelope(job.id, "homeboy-lab")
            .expect("read retained sealed envelope"),
        Some(expected.clone())
    );
    let recovered = recovered_store
        .recover_proven_dead_adopted_staged_direct_execution(job.id, "homeboy-lab", "old-daemon")
        .expect("recover abandoned handoff")
        .expect("new generation owns recovery");
    assert_eq!(recovered.id, job.id);
    assert_eq!(
        recovered
            .source_snapshot
            .as_ref()
            .expect("prepared snapshot")
            .remote_path,
        Some("/prepared/workspace".to_string())
    );
    assert!(recovered_store
        .recover_proven_dead_adopted_staged_direct_execution(job.id, "homeboy-lab", "old-daemon",)
        .expect("same generation observes recovery")
        .is_none());
    assert!(old_worker_store
        .reserve_local_child_with_runner_capacity(job.id, "homeboy-lab", 1)
        .is_err());

    let request = LocalRunnerJobRequest {
        operation: "runner.exec".to_string(),
        source_snapshot: recovered.source_snapshot.clone(),
        metadata: None,
        path_materialization_plan: None,
        local_runner: Some(direct_local_runner("homeboy-lab")),
        admission_idempotency_key: None,
    };
    let runner = recovered_store
        .try_run_capacity_queued_local_child_background_with_existing_job(
            request,
            1,
            Some((recovered, true)),
            None,
            |handle, _| {
                handle.start_with_reserved_child_identity(
                    std::process::id(),
                    None,
                    LocalChildStartDiscriminator::Unsupported {
                        evidence: "state-level recovery fixture".to_string(),
                    },
                )?;
                Ok(json!({ "recovered": true }))
            },
        )
        .expect("run recovered job");
    runner.0.handle.join().expect("join recovered worker");
    assert_eq!(
        recovered_store.get(job.id).expect("recovered job").status,
        JobStatus::Succeeded
    );
}

#[test]
fn active_runner_jobs_report_unprojected_daemon_jobs_as_daemon_sourced() {
    let store = JobStore::default();
    let job = store.create("runner.exec");

    let active = store.active_runner_jobs();

    assert_eq!(active.len(), 1);
    assert_eq!(active[0].job_id, job.id.to_string());
    assert_eq!(active[0].source, "daemon");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn active_runner_jobs_report_only_recoverable_restart_handoffs() {
    let store = JobStore::default().with_daemon_lease("old-daemon".to_string());
    let queued_exec = store
        .create_or_reuse_active_local_runner_job(LocalRunnerJobRequest {
            operation: "runner.exec".to_string(),
            source_snapshot: None,
            metadata: Some(json!({
                "pending_execution_envelope": remote_runner_request("homeboy-lab", None)
                    .execution_envelope(),
            })),
            path_materialization_plan: None,
            local_runner: Some(direct_local_runner("homeboy-lab")),
            admission_idempotency_key: None,
        })
        .0;
    let queued_without_request = store.create("runner.exec");
    for job in [&queued_exec, &queued_without_request] {
        store
            .set_direct_pending_admission(job.id, Some("pressure".to_string()))
            .unwrap();
    }

    let live_child = store.create("runner.exec");
    let pid = std::process::id();
    let identity = crate::process::process_start_identity(pid)
        .unwrap()
        .unwrap();
    store
        .reserve_local_child_at_with_runner_capacity(live_child.id, timestamp_ms(), None)
        .unwrap();
    store
        .start_with_reserved_child_identity(
            live_child.id,
            pid,
            None,
            LocalChildStartDiscriminator::ProcessStartIdentity { identity },
        )
        .unwrap();
    let running_without_recovery = store.create("runner.exec");
    store.start(running_without_recovery.id).unwrap();

    let summaries = store.active_runner_jobs();
    let evidence = store.active_daemon_job_recovery_evidence(Some("old-daemon"));
    for (job, restart_safe) in [
        (queued_exec.id, true),
        (live_child.id, true),
        (running_without_recovery.id, false),
        (queued_without_request.id, false),
    ] {
        let summary = summaries
            .iter()
            .find(|item| item.job_id == job.to_string())
            .unwrap();
        let recovery = evidence.iter().find(|item| item.job_id == job).unwrap();
        assert_eq!(summary.re_adoptable, restart_safe, "{summary:?}");
        assert_eq!(
            !recovery.disposition.blocks_daemon_replacement(),
            restart_safe,
            "{recovery:?}"
        );
    }
    store.reconcile_dead_generation_jobs("new-daemon").unwrap();
    assert_eq!(
        store.get(queued_without_request.id).unwrap().status,
        JobStatus::Failed
    );
}

#[test]
fn daemon_exec_projection_survives_event_retention_and_separates_run_identity() {
    let store = JobStore::default();
    let job = store.create_with_source_snapshot_and_metadata(
        "runner.exec",
        None,
        Some(json!({
            "runner_job_projection": {
                "runner_id": "homeboy-lab",
                "command": "homeboy agent-task status durable-run-8341",
                "cwd": "/runner/homeboy",
                "source": "runner-daemon",
                "kind": "runner.exec",
                "lifecycle": {
                    "source": "runner-daemon",
                    "kind": "runner.exec",
                    "durable_run_id": "durable-run-8341"
                }
            }
        })),
    );

    let active = store.active_runner_jobs();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].job_id, job.id.to_string());
    assert_eq!(active[0].runner_id, "homeboy-lab");
    assert_eq!(
        active[0].durable_run_id.as_deref(),
        Some("durable-run-8341")
    );
    assert_eq!(
        active_runner_job_run_summary_if_durable(active[0].clone())
            .expect("durable run projection")
            .id,
        "durable-run-8341"
    );

    store
        .inner
        .lock()
        .expect("job store")
        .jobs
        .get_mut(&job.id)
        .expect("job")
        .events
        .clear();
    let retained = store.active_runner_jobs();
    assert_eq!(retained[0].runner_id, "homeboy-lab");
    assert_eq!(
        retained[0].durable_run_id.as_deref(),
        Some("durable-run-8341")
    );
}

#[test]
fn reservation_expiry_is_a_typed_pre_spawn_terminal_result() {
    let payload = json!({
        "reason": "local_child_reservation_expired",
        "reservation_expires_at_ms": 1794449078922_u64,
        "reservation_id": "bc9a7c9e-0000-0000-0000-000000000000",
        "retryable": true,
        "status": "failed"
    });
    let terminal: RemoteRunnerTerminalResult = serde_json::from_value(payload.clone())
        .expect("reservation expiry decodes without exit_code");
    let RemoteRunnerTerminalResult::PreSpawnFailure(failure) = terminal else {
        panic!("reservation expiry must not be treated as a completed process");
    };
    assert!(failure.retryable());
    assert_eq!(failure.reason(), "local_child_reservation_expired");
    assert_eq!(serde_json::to_value(failure).unwrap(), payload);
    assert!(matches!(
        serde_json::from_value::<RemoteRunnerTerminalResult>(json!({"exit_code": 0})).unwrap(),
        RemoteRunnerTerminalResult::Completed(_)
    ));
    assert!(
        serde_json::from_value::<RemoteRunnerTerminalResult>(json!({"status": "failed"})).is_err()
    );
}

#[test]
fn remote_runner_result_observation_details_are_additive() {
    let legacy: RemoteRunnerJobResult = serde_json::from_value(json!({ "exit_code": 0 }))
        .expect("old result payload remains readable");
    assert!(legacy.observation_run_details.is_empty());

    let run = RunRecord {
        id: "run-1".to_string(),
        kind: "fuzz".to_string(),
        started_at: "2026-01-01T00:00:00Z".to_string(),
        finished_at: Some("2026-01-01T00:01:00Z".to_string()),
        status: "succeeded".to_string(),
        metadata_json: json!({}),
        ..Default::default()
    };
    let artifact = ArtifactRecord {
        id: "report".to_string(),
        run_id: run.id.clone(),
        kind: "report".to_string(),
        artifact_type: "file".to_string(),
        path: "/runner/report.json".to_string(),
        url: None,
        public_url: None,
        viewer_url: None,
        viewer_links: Vec::new(),
        sha256: Some("abc123".to_string()),
        size_bytes: Some(42),
        mime: Some("application/json".to_string()),
        metadata_json: json!({ "complete": true }),
        created_at: "2026-01-01T00:01:00Z".to_string(),
    };
    let result = RemoteRunnerJobResult {
        exit_code: 0,
        stdout: None,
        stderr: None,
        patch: None,
        mutation_artifacts: None,
        data: None,
        observation_run_ids: vec![run.id.clone()],
        observation_run_details: vec![RemoteRunnerObservationRunDetail::v1(run, vec![artifact])],
        observation_run_details_compatibility_degraded: false,
        artifacts: Vec::new(),
        artifact_refs: Vec::new(),
        metrics: None,
        capture: None,
    };
    let serialized = serde_json::to_value(&result).expect("serialize result");
    assert_eq!(
        serialized["observation_run_details"][0]["schema"],
        RemoteRunnerObservationRunDetail::SCHEMA_V1
    );
}

#[test]
fn dead_daemon_recovery_preserves_queued_and_recovers_running_remote_work() {
    let store = JobStore::default().with_daemon_lease("lease-dead".to_string());
    let first = store
        .submit_runner_api_fixture(remote_runner_request("homeboy-lab", None))
        .expect("remote job queues");
    let second = store
        .submit_runner_api_fixture(remote_runner_request("homeboy-lab", None))
        .expect("second remote job queues");
    let running = store
        .submit_runner_api_fixture(remote_runner_request("homeboy-lab", None))
        .expect("third remote job queues");
    store.start(running.id).expect("third remote job starts");

    let diagnostics = store
        .reconcile_dead_generation_jobs_with_child_liveness_and_terminal_result(
            "successor-lease",
            |_| false,
            |_| {
                Some(RecoveredTerminalJob::test_result(
                    JobStatus::Succeeded,
                    "run-linked",
                    json!({ "exit_code": 0 }),
                    Vec::new(),
                ))
            },
        )
        .expect("remote jobs never block daemon replacement");
    assert_eq!(
        diagnostics.preserved_remote_job_ids,
        vec![first.id, second.id]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );
    for job in [first.id, second.id] {
        assert_eq!(
            store.get(job).expect("preserved job").status,
            JobStatus::Queued
        );
    }
    assert_eq!(
        store.get(running.id).expect("recovered job").status,
        JobStatus::Succeeded
    );
}

#[test]
fn remote_runner_job_enqueue_persists_run_ref_metadata() {
    let store = JobStore::default();
    let mut request = remote_runner_request("homeboy-lab", Some("extrachill"));
    request.lifecycle = Some(RunnerJobLifecycleMetadata {
        source: Some("runner-daemon".to_string()),
        kind: Some("runner.exec".to_string()),
        durable_run_id: Some("agent-task-run-123".to_string()),
        active_child_count: None,
        active_cell_count: None,
        setup_step: None,
    });

    let job = store
        .submit_runner_api_fixture(request)
        .expect("job queued");
    let events = store.events(job.id).expect("job events");

    assert!(events.iter().any(|event| {
        event.data.as_ref().is_some_and(|data| {
            data["durable_run_id"] == "agent-task-run-123"
                && data["agent_task_run_id"] == "agent-task-run-123"
        })
    }));
}

#[test]
fn live_worker_slower_than_the_reservation_lease_still_spawns() {
    // #18318: under load, pre-spawn preparation outlived the fixed 60s lease
    // and this daemon's own reconciler failed the live worker's job as
    // `local child reservation lease expired before spawn`.
    let store = JobStore::default();
    let request = LocalRunnerJobRequest {
        operation: "runner.exec".to_string(),
        source_snapshot: None,
        metadata: None,
        path_materialization_plan: None,
        local_runner: Some(direct_local_runner("homeboy-lab")),
        admission_idempotency_key: None,
    };
    let (reserved_tx, reserved_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (runner, created) = store
        .try_run_capacity_queued_local_child_background_with_existing_job(
            request,
            1,
            None,
            None,
            move |handle, _| {
                reserved_tx.send(()).expect("signal reserved");
                // Pre-spawn preparation stalls here, past the lease.
                release_rx.recv().expect("release worker");
                handle.start_with_reserved_child_identity(
                    std::process::id(),
                    None,
                    LocalChildStartDiscriminator::Unsupported {
                        evidence: "slow pre-spawn fixture".to_string(),
                    },
                )?;
                Ok(json!({ "spawned": true }))
            },
        )
        .expect("admit worker");
    assert!(created);
    reserved_rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("worker reserved its child");

    // Several lease periods pass with no progress while the worker is alive.
    let far_future = crate::api_jobs::timestamp_ms() + 10 * 60_000;
    assert!(store
        .reconcile_expired_local_child_reservations_at(far_future)
        .expect("reconcile live worker")
        .is_empty());
    assert_eq!(
        store.get(runner.job_id).expect("job").status,
        JobStatus::Queued
    );

    release_tx.send(()).expect("release worker");
    runner.handle.join().expect("join worker");
    assert_eq!(
        store.get(runner.job_id).expect("job").status,
        JobStatus::Succeeded
    );
}
