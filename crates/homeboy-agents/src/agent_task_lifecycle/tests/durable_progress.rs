//! Durable progress writes, replay, and canonical reads.

use super::*;
use crate::orchestration::{
    action_event_idempotency_key, prepare_control_plane_event_append, LifecycleStoreLookup,
    OrchestrationService,
};
use base64::Engine;
use homeboy_control_plane_contract::{
    ControlPlaneErrorClass, ControlPlaneEventAppendRequest, ControlPlaneEventSource, RunId,
    CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA,
};

#[test]
fn annotation_cannot_replace_sealed_promotion_progress() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "sealed-promotion-progress";
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .unwrap();
    record_promotion_progress_in_store(&store, run_id, "gate", Some("true"), None, None).unwrap();
    let before = store.read_record(run_id).unwrap();
    store
        .mutate_record(run_id, |record| {
            record.set_promotion_progress_for_test(None);
            record.metadata["test_annotation"] = json!(true);
            true
        })
        .unwrap();
    let after = store.read_record(run_id).unwrap();
    assert_eq!(after.promotion_progress(), before.promotion_progress());
    assert!(after.promotion_progress().unwrap().active);
    assert_eq!(after.metadata["test_annotation"], true);
}

/// Persist a snapshot directly, bypassing the owning writer so no progress
/// events are minted for it.
fn persist_record_without_writer(store: &AgentTaskLifecycleStore, record: &AgentTaskRunRecord) {
    store
        .open_observation_initialized()
        .expect("observation")
        .upsert_imported_run(&homeboy_core::observation::RunRecord {
            id: record.run_id.clone(),
            kind: "agent-task".to_string(),
            component_id: Some(record.plan_id.clone()),
            started_at: record.submitted_at.clone(),
            finished_at: record.lifecycle.execution.finished_at.clone(),
            status: if record.state().is_terminal() {
                "pass".to_string()
            } else {
                "running".to_string()
            },
            command: Some("homeboy agent-task".to_string()),
            cwd: None,
            homeboy_version: None,
            git_sha: None,
            rig_id: None,
            metadata_json: json!({
                "schema": "homeboy/agent-task-observation-record/v1",
                "agent_task_run": record,
            }),
        })
        .expect("historical run");
}

fn append_ledger_event(
    store: &AgentTaskLifecycleStore,
    record: &AgentTaskRunRecord,
    request: ControlPlaneEventAppendRequest,
) {
    let run = RunId::new(&record.run_id).expect("run");
    let prepared = prepare_control_plane_event_append(&run, record, &request).expect("prepare");
    store
        .open_observation_initialized()
        .expect("observation")
        .append_control_plane_event(
            &run,
            &prepared.request,
            &prepared.idempotency_digest,
            &prepared.request_digest,
        )
        .expect("append");
}

fn action_append_request(
    operation_key: &str,
    kind: &str,
    data: Value,
) -> ControlPlaneEventAppendRequest {
    ControlPlaneEventAppendRequest {
        schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
        idempotency_key: action_event_idempotency_key(operation_key, kind),
        actor: "test".to_string(),
        kind: kind.to_string(),
        source: ControlPlaneEventSource {
            component: "control-plane".to_string(),
            instance: None,
        },
        occurred_at: Some("2026-07-24T00:00:01Z".to_string()),
        task: None,
        attempt: None,
        execution: None,
        data,
        artifacts: Vec::new(),
        evidence: Vec::new(),
    }
}

fn durable_events(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
) -> Vec<homeboy_control_plane_contract::ControlPlaneEvent> {
    let run = RunId::new(run_id).expect("run");
    store
        .open_observation_readonly()
        .expect("readonly observations")
        .control_plane_event_stream(&run)
        .expect("read durable stream")
        .expect("run exists")
}

#[test]
fn lab_handoff_replayed_transport_snapshot_has_content_scoped_events() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "lab-handoff-transport-replay";
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .unwrap();
    for (timestamp, phase) in [(1000, "pressure_wait"), (2000, "lab_handoff")] {
        store
            .mutate_record(run_id, |record| {
                record.observe_runner_job_events(&[homeboy_core::api_jobs::JobEvent {
                    job_id: uuid::Uuid::from_u128(1),
                    sequence: 1,
                    kind: homeboy_core::api_jobs::JobEventKind::Progress,
                    timestamp_ms: timestamp,
                    message: None,
                    data: Some(json!({ "phase": phase })),
                }]);
                true
            })
            .expect("rebuilt transport evidence must not collide");
    }
    let events = durable_events(&store, run_id);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "runner.progress")
            .count(),
        2
    );
    store.mutate_record(run_id, |_| true).unwrap();
    assert_eq!(durable_events(&store, run_id), events);
}

#[test]
fn pre_provider_event_collision_is_retryable_not_invalid_input() {
    let error = Error::validation_invalid_argument(
        "idempotency_key",
        "control-plane event idempotency key was already used for different input (kind: runner.progress, key digest: fixture)",
        None,
        None,
    );
    assert!(super::super::failure_recording::pre_execution_failure_is_retryable(&error));
    assert_eq!(
        super::super::failure_recording::pre_execution_failure_classification(&error),
        AgentTaskFailureClassification::Transient
    );
    let invalid = Error::validation_invalid_argument("plan", "invalid plan", None, None);
    assert!(!super::super::failure_recording::pre_execution_failure_is_retryable(&invalid));

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    let run_id = "pre-provider-event-collision";
    store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .unwrap();
    let record =
        record_pre_execution_failure_in_store(&store, run_id, &plan, "lab_handoff", &error)
            .unwrap();
    assert_eq!(record.runner_phase().failure()["retryable"], true);
    assert_eq!(
        record.runner_phase().failure()["provider_executions_consumed"],
        0
    );
    assert!(crate::agent_task_service::retryable_pre_execution_failure(
        &record
    ));
}

#[test]
fn replacement_gate_retry_with_changed_results_gets_distinct_events() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "replacement-event-retry";
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .unwrap();
    for command in ["false", "true"] {
        store.mutate_record(run_id, |record| {
            record.metadata["cook_delivery"] = json!({"schema": "homeboy/cook-delivery/v2", "artifacts": {"promotions": [{
                "status": "gate_failed",
                "deterministic_gates": [{"command": [command], "status": "failed"}]
            }]}});
            true
        }).expect("changed replacement gate evidence must append");
    }
    let events = durable_events(&store, run_id);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "gate.result")
            .count(),
        2
    );
}

#[test]
fn failed_action_retry_and_distinct_cooks_have_distinct_event_identities() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    for run_id in ["first-cook", "second-cook"] {
        store
            .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
            .unwrap();
        let key = "control-plane-action:retry:https://github.com/example/repo/issues/1";
        // Exercise action-event projection independently of Cook ownership.
        // Historical action evidence still projects through write_record_guarded.
        for attempt in 1..=3 {
            store
                .mutate_record(run_id, |record| {
                    record.metadata["cook_operation_claims"] = json!([{
                        "operation_key": key,
                        "event_identity": format!("attempt-{attempt}"),
                        "leased_at": record.submitted_at,
                        "result": {"outcome": if attempt == 3 { "succeeded" } else { "failed" }},
                    }]);
                    true
                })
                .unwrap();
        }
        let before = durable_events(&store, run_id);
        store.mutate_record(run_id, |_| true).unwrap();
        assert_eq!(
            durable_events(&store, run_id),
            before,
            "identical projection replays stored events"
        );
        assert_eq!(
            before
                .iter()
                .filter(|event| event.kind == "action.accepted")
                .count(),
            3
        );
    }
    let observation = store.open_observation_readonly().unwrap();
    let first_receipts = observation
        .control_plane_event_receipt_digests(&RunId::new("first-cook").unwrap())
        .unwrap();
    let second_receipts = observation
        .control_plane_event_receipt_digests(&RunId::new("second-cook").unwrap())
        .unwrap();
    assert!(first_receipts
        .iter()
        .all(|key| !second_receipts.contains(key)));
    let first = durable_events(&store, "first-cook");
    let second = durable_events(&store, "second-cook");
    for event in first
        .iter()
        .filter(|event| event.kind.starts_with("action."))
    {
        assert!(second.iter().all(|other| other.event != event.event));
    }
}

#[test]
fn reserve_provider_execution_appends_running_progress_once() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "durable-provider-running";
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");

    reserve_provider_execution_in_store(&lifecycle_store, run_id, &plan.tasks[0], 1)
        .expect("reserved");
    reserve_provider_execution_in_store(&lifecycle_store, run_id, &plan.tasks[0], 1)
        .expect("replayed reservation");

    let events = durable_events(&lifecycle_store, run_id);
    assert_eq!(
        events
            .iter()
            .map(|event| event.data["state"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        ["queued", "running"]
    );
    assert_eq!(events[1].sequence, 2);
    assert_eq!(events[1].data["state"], "running");
    assert!(events[1].data["message"]
        .as_str()
        .is_some_and(|message| message.contains("provider execution running")));

    let logs = logs_in_store(&lifecycle_store, run_id).expect("canonical logs");
    assert!(logs.events.iter().any(|event| event.data["message"]
        .as_str()
        .is_some_and(|message| message.contains("provider execution running"))));
}

/// The generic observation reconciler must not prevent a long-running provider
/// from persisting its eventual terminal state.
#[test]
fn provider_terminal_survives_observation_reconcile_of_a_long_run() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "durable-provider-long-run";
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");
    reserve_provider_execution_in_store(&lifecycle_store, run_id, &plan.tasks[0], 1)
        .expect("reserved");

    let observation = lifecycle_store
        .open_observation_initialized()
        .expect("observation");
    let mut row = observation
        .get_run(run_id)
        .expect("row")
        .expect("row exists");
    row.started_at = (chrono::Utc::now() - chrono::Duration::minutes(45)).to_rfc3339();
    homeboy_core::observation::runs_service::reconcile_orphaned_running_runs(
        &observation,
        vec![row],
        false,
        |_| true,
    )
    .expect("observation reconcile");

    record_provider_execution_terminal_in_store(
        &lifecycle_store,
        run_id,
        &plan.tasks[0].task_id,
        1,
        "succeeded",
    )
    .expect("terminal");

    let record = lifecycle_store.read_record(run_id).expect("record");
    assert_eq!(
        record.metadata["provider_executions"][0]["state"],
        "succeeded"
    );
}

/// A verified live provider owner can supersede an externally stamped stale row.
#[test]
fn provider_terminal_survives_a_foreign_stale_stamp_on_a_live_run() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "durable-provider-foreign-stale";
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");
    reserve_provider_execution_in_store(&lifecycle_store, run_id, &plan.tasks[0], 1)
        .expect("reserved");

    // Stamp the observation row without changing the typed lifecycle record.
    let observation = lifecycle_store
        .open_observation_initialized()
        .expect("observation");
    let mut metadata = observation
        .get_run(run_id)
        .expect("row")
        .expect("row exists")
        .metadata_json;
    metadata["homeboy_reconciled"] = json!({
        "status": "stale",
        "reason": "owner_metadata_missing",
        "owner_pid": null,
    });
    observation
        .finish_run(
            run_id,
            homeboy_core::observation::RunStatus::Stale,
            Some(metadata),
        )
        .expect("foreign stale stamp");

    record_provider_execution_terminal_in_store(
        &lifecycle_store,
        run_id,
        &plan.tasks[0].task_id,
        1,
        "succeeded",
    )
    .expect("terminal");

    let record = lifecycle_store.read_record(run_id).expect("record");
    assert_eq!(
        record.metadata["provider_executions"][0]["state"],
        "succeeded"
    );
    let row = observation
        .get_run(run_id)
        .expect("row")
        .expect("row exists");
    assert_eq!(row.status, "running");
    assert!(row.finished_at.is_none());
    assert!(row.metadata_json.get("homeboy_reconciled").is_none());
}

#[test]
fn cancel_appends_terminal_provider_progress_and_resumes_from_cursor() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "durable-provider-cancelled";
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");
    reserve_provider_execution_in_store(&lifecycle_store, run_id, &plan.tasks[0], 1)
        .expect("reserved");

    let service = OrchestrationService::new(LifecycleStoreLookup::new(
        AgentTaskLifecycleStore::new(context.path_roots()),
    ));
    let run = RunId::new(run_id).expect("run");
    let first = service.events(&run, None).expect("running page");
    assert_eq!(first.events.len(), 2);
    assert_eq!(first.events[0].data["state"], "queued");
    assert_eq!(first.events[1].data["state"], "running");
    let cursor = first.next_cursor.clone();

    cancel_run_in_store(&lifecycle_store, run_id, Some("durable progress cancel"))
        .expect("cancelled");

    let resumed = service
        .events(&run, cursor.as_ref())
        .expect("resume after cancel");
    // Cancellation records its provenance event alongside the task's terminal
    // state transition, so resuming past the running cursor sees both.
    assert_eq!(resumed.events.len(), 2);
    assert_eq!(resumed.events[0].kind, "task.state_changed");
    assert_eq!(resumed.events[0].data["state"], "cancelled");
    assert_eq!(resumed.events[0].sequence, 3);
    assert_eq!(resumed.events[1].kind, "run.cancelled");
    assert_eq!(resumed.events[1].data["state"], "cancelled");
    assert_eq!(resumed.events[1].sequence, 4);

    let replayed = service
        .events(&run, cursor.as_ref())
        .expect("cursor replay");
    assert_eq!(replayed.events.len(), 2);
    assert_eq!(replayed.events[0].sequence, 3);
    assert_eq!(replayed.events[1].sequence, 4);
}

#[test]
fn logs_read_does_not_append_historical_metadata_progress() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "historical-metadata-only";
    lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    rewrite_record_in_store(&lifecycle_store, run_id, |record| {
        record.metadata["provider_executions"] = json!([{
            "key": "task-a:1",
            "task_id": "task-a",
            "attempt": 1,
            "backend": "pi",
            "state": "running",
            "started_at": "2026-07-24T00:00:00Z"
        }]);
    })
    .expect("rewrote historical metadata");

    let after_write = durable_events(&lifecycle_store, run_id).len();
    assert!(after_write > 0, "record writes mint owned progress");
    let logs = logs_in_store(&lifecycle_store, run_id).expect("synthetic historical logs");
    assert!(logs.events.iter().any(|event| event.data["message"]
        .as_str()
        .is_some_and(|message| message.contains("provider execution running"))));
    assert_eq!(
        durable_events(&lifecycle_store, run_id).len(),
        after_write,
        "logs reads must not mint ledger events"
    );
}

#[test]
fn promotion_heartbeat_truncates_large_gate_output_before_event_append() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "durable-large-promotion-output";
    lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");

    record_promotion_progress_in_store(
        &lifecycle_store,
        run_id,
        "gate",
        Some("gate-1"),
        Some("gate heartbeat"),
        Some(&"x".repeat(128 * 1024)),
    )
    .expect("large heartbeat remains persistable");

    let logs = logs_in_store(&lifecycle_store, run_id).expect("heartbeat logs");
    let event = logs
        .events
        .iter()
        .find(|event| event.kind == "gate.heartbeat")
        .expect("heartbeat event");
    let output = event.data["output_tail"]
        .as_str()
        .expect("bounded output tail");
    assert!(output.starts_with("[output truncated]\n"));
    assert!(output.len() <= 8 * 1024 + "[output truncated]\n".len());
}

#[test]
fn live_runner_snapshot_projects_logs_and_appends_progress_once() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let mut record = record_detached_lab_run_with_submission_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "durable-live-runner",
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
        &stub_lab_offload_submission,
    )
    .expect("running proxy");
    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.job.status = homeboy_core::api_jobs::JobStatus::Running;
    snapshot.events = vec![homeboy_core::api_jobs::JobEvent {
        sequence: 1,
        job_id: snapshot.job.id,
        kind: homeboy_core::api_jobs::JobEventKind::Progress,
        timestamp_ms: 42,
        message: Some("provider started".to_string()),
        data: Some(json!({
            "provider": "openai/gpt-5.6-terra",
            "phase": "implementing",
            "activity": "editing lifecycle projection",
            "metadata": {"provider_activity": {
                "sampled_at": "2026-01-01T00:00:00Z",
                "last_activity": "tool started",
                "last_tool_call": "edit src/foo.php",
                "sub_phase": "tool",
                "elapsed_ms": 500,
                "tool_call_count": 1,
                "turn_count": 0,
                "files_changed": 2,
                "phase_elapsed_ms": {"tool": 500},
            }},
        })),
    }];

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("live reconciliation");
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("replayed live reconciliation");

    let log = logs_in_store(&lifecycle_store, &record.run_id).expect("live runner logs");
    let mut progress_events = log
        .events
        .iter()
        .filter(|event| event.kind == "runner.progress");
    let progress = progress_events.next().expect("runner progress");
    assert!(
        progress_events.next().is_none(),
        "snapshot replay adds no progress"
    );
    assert_eq!(progress.data["provider"], "openai/gpt-5.6-terra");
    assert_eq!(progress.data["phase"], "implementing");
    assert_eq!(progress.data["activity"], "editing lifecycle projection");
    assert_eq!(progress.data["heartbeat_at_ms"], 42);
    assert!(progress.data["message"]
        .as_str()
        .is_some_and(|message| message.contains("provider started")));
    assert_eq!(
        progress.data["transport"]["provider"],
        "openai/gpt-5.6-terra"
    );

    assert_eq!(
        record
            .provider_activity
            .as_ref()
            .unwrap()
            .last_tool_call
            .as_deref(),
        Some("edit src/foo.php")
    );
    snapshot.events[0].sequence = 2;
    snapshot.events[0].data = Some(json!({"phase": "heartbeat"}));
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot).unwrap();
    assert_eq!(record.runner_phase().phase.as_deref(), Some("implementing"));
    assert_eq!(
        record.provider_activity.as_ref().unwrap().files_changed,
        Some(2)
    );

    let before = durable_events(&lifecycle_store, &record.run_id).len();
    record.runner_phase_for_test().phase = Some("awaiting_runner_synchronization".into());
    record.provider_handles.clear();
    record.tasks.clear();
    lifecycle_store
        .write_record(&record)
        .expect("later mutation with the same runner event identity");
    assert_eq!(
        durable_events(&lifecycle_store, &record.run_id).len(),
        before,
        "mutable phase, handles, and tasks must not conflict with the first receipt"
    );
}

#[test]
fn oversize_pre_execution_failure_preserves_cause_and_terminal_record() {
    // Exercise message and details independently, plus JSON escaping expansion.
    for (case, message, details) in [
        (
            "message",
            format!("gate probe failed: {}", "é".repeat(48 * 1024)),
            json!({}),
        ),
        (
            "details",
            "gate probe failed: missing toolchain".to_string(),
            json!({"probe_output": "x".repeat(96 * 1024)}),
        ),
        (
            "escaped",
            format!("gate probe failed: {}", "\u{01}".repeat(96 * 1024)),
            json!({}),
        ),
    ] {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let run_id = format!("oversize-pre-execution-{case}");
        let plan = test_plan();
        store
            .submit_plan_with_runtime_admission(&plan, &run_id, |_| Ok(json!({})))
            .expect("submitted");
        let mut error = Error::internal_unexpected(&message);
        error.details = details.clone();
        record_pre_execution_failure_in_store(
            &store,
            &run_id,
            &plan,
            "admit.gate_toolchains",
            &error,
        )
        .expect("original failure must terminalize, not fail event validation");
        let record = store.read_record(&run_id).expect("durable record");
        assert_eq!(record.state(), RunExecutionState::Failed);
        assert_eq!(record.runner_phase().failure()["message"], message);
        assert_eq!(record.runner_phase().failure()["details"], details);
        let aggregate = store.read_aggregate(&run_id).expect("aggregate");
        let full_message = aggregate.events[0]
            .message
            .as_deref()
            .expect("full message");
        assert!(full_message.ends_with(&message));
        assert_eq!(aggregate.outcomes[0].outputs["details"], details);
        let (snapshot, mirrored) = store
            .read_record_with_aggregate_bounded(&run_id)
            .expect("status snapshot resolves externalized evidence");
        assert_eq!(snapshot.state(), RunExecutionState::Failed);
        assert_eq!(
            mirrored.expect("mirrored aggregate").events[0].message,
            aggregate.events[0].message
        );
        let events = durable_events(&store, &run_id);
        let failed = events
            .iter()
            .find(|event| event.kind == "task.state_changed" && event.data["state"] == "failed")
            .expect("failed event");
        let projected = failed.data["message"].as_str().expect("projected message");
        assert!(projected.starts_with(
            "agent-task pre-execution admit.gate_toolchains failed: gate probe failed:"
        ));
        assert!(!projected.contains("append input exceeds its bound"));
        assert!(serde_json::to_vec(&failed.data).expect("event data").len() < 32 * 1024);
        if case != "details" {
            assert!(projected.contains(&format!("{} bytes", full_message.len())));
            assert!(
                projected.contains(&homeboy_engine_primitives::content_hash::sha256_hex(
                    full_message.as_bytes()
                ))
            );
        }
    }
}

#[test]
fn oversize_runner_transport_appends_a_bounded_projection() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let mut record = record_detached_lab_run_with_submission_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "durable-oversize-runner-transport",
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
        &stub_lab_offload_submission,
    )
    .expect("running proxy");
    // A staged execution adoption carries the whole source package manifest,
    // which grows with the repository past the control-plane event bound.
    let entries: Vec<Value> = (0..2_000)
        .map(|index| json!({ "path": format!("cli/src/module-{index:04}.ts"), "sha256": "a".repeat(64) }))
        .collect();
    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.job.status = homeboy_core::api_jobs::JobStatus::Running;
    snapshot.events = vec![homeboy_core::api_jobs::JobEvent {
        sequence: 1,
        job_id: snapshot.job.id,
        kind: homeboy_core::api_jobs::JobEventKind::Progress,
        timestamp_ms: 42,
        message: Some("queued staged execution adopted for direct daemon execution".to_string()),
        data: Some(json!({
            "phase": "staged_execution_adopted",
            "staged_execution_envelope": { "metadata": { "staged_source_artifact": { "package": { "entries": entries } } } },
        })),
    }];

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("oversize runner event still reconciles");
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("replayed oversize runner event keeps the same receipt");

    let events = durable_events(&lifecycle_store, &record.run_id);
    let progress: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "runner.progress")
        .collect();
    assert_eq!(progress.len(), 1, "the bounded projection appends once");
    let progress = progress[0];
    assert_eq!(progress.data["phase"], "staged_execution_adopted");
    let transport = &progress.data["transport"];
    assert!(transport["omitted"].is_string());
    assert!(transport["bytes"]
        .as_u64()
        .is_some_and(|bytes| bytes > 64 * 1024));
    assert_eq!(transport["sha256"].as_str().map(str::len), Some(64));
    assert_eq!(
        transport["fields"],
        json!(["phase", "staged_execution_envelope"])
    );
    assert!(serde_json::to_vec(&progress.data).expect("data").len() < 16 * 1024);
}

#[test]
fn oversize_runner_message_appends_a_bounded_projection() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let mut record = record_detached_lab_run_with_submission_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "durable-oversize-runner-message",
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
        &stub_lab_offload_submission,
    )
    .expect("running proxy");
    // A remote `run-plan` prints its whole aggregate as one stdout event; an
    // outcome with a large patch artifact grows it past the event bound.
    let stdout = format!(
        "{{\"command\":\"agent-task\",\"data\":{{\"changed_files\":\"{}\"}}}}",
        "é".repeat(48 * 1024)
    );
    assert!(stdout.len() > 64 * 1024);
    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.job.status = homeboy_core::api_jobs::JobStatus::Running;
    snapshot.events = vec![homeboy_core::api_jobs::JobEvent {
        sequence: 1,
        job_id: snapshot.job.id,
        kind: homeboy_core::api_jobs::JobEventKind::Stdout,
        timestamp_ms: 42,
        message: Some(stdout.clone()),
        data: None,
    }];

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("oversize runner stdout still reconciles");
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("replayed oversize runner stdout keeps the same receipt");

    let events = durable_events(&lifecycle_store, &record.run_id);
    let stdout_events: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "runner.stdout")
        .collect();
    assert_eq!(
        stdout_events.len(),
        1,
        "the bounded projection appends once"
    );
    let message = stdout_events[0].data["message"].as_str().expect("message");
    assert!(message.starts_with("{\"command\":\"agent-task\""));
    assert!(message.contains(&format!("{} bytes", stdout.len())));
    assert!(
        message.contains(&homeboy_engine_primitives::content_hash::sha256_hex(
            stdout.as_bytes()
        ))
    );
    assert!(
        serde_json::to_vec(&stdout_events[0].data)
            .expect("data")
            .len()
            < 32 * 1024
    );
}

#[test]
fn changed_runner_event_content_is_recorded_and_replays_idempotently() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let mut record = record_detached_lab_run_with_submission_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "durable-runner-conflict",
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        },
        &stub_lab_offload_submission,
    )
    .expect("running proxy");
    let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
    snapshot.job.status = homeboy_core::api_jobs::JobStatus::Running;
    snapshot.events = vec![homeboy_core::api_jobs::JobEvent {
        sequence: 1,
        job_id: snapshot.job.id,
        kind: homeboy_core::api_jobs::JobEventKind::Progress,
        timestamp_ms: 42,
        message: Some("provider started".to_string()),
        data: Some(json!({ "phase": "implementing" })),
    }];
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("live reconciliation");

    snapshot.events[0].message = Some("mutated progress".to_string());
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("changed transport content gets a distinct receipt");
    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("identical changed content replays idempotently");

    let events = durable_events(&lifecycle_store, &record.run_id);
    assert!(events.iter().any(|event| event.kind == "runner.progress"
        && event.data["message"]
            .as_str()
            .is_some_and(|message| message.contains("provider started"))));
    assert!(events.iter().any(|event| event.kind == "runner.progress"
        && event.data["message"]
            .as_str()
            .is_some_and(|message| message.contains("mutated progress"))));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "runner.progress")
            .count(),
        2,
        "changed content appends once, while identical replay adds no event"
    );
    let persisted = lifecycle_store
        .read_record(&record.run_id)
        .expect("updated record");
    assert_eq!(
        persisted
            .runner_job_terminal()
            .expect("runner job terminal")
            .event_count,
        1
    );
}

#[test]
fn provider_success_and_enrichment_keep_stable_receipts() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "durable-provider-success";
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");
    reserve_provider_execution_in_store(&lifecycle_store, run_id, &plan.tasks[0], 1)
        .expect("reserved");
    rewrite_record_in_store(&lifecycle_store, run_id, |record| {
        record.metadata["provider_executions"][0]["heartbeat_at"] = json!("2026-07-24T00:00:30Z");
        record.metadata["provider_executions"][0]["launch_context"] = json!({"ok": true});
    })
    .expect("enriched running execution");
    rewrite_record_in_store(&lifecycle_store, run_id, |record| {
        record.metadata["provider_executions"][0]["state"] = json!("succeeded");
        record.metadata["provider_executions"][0]["finished_at"] = json!("2026-07-24T00:01:00Z");
    })
    .expect("succeeded");
    rewrite_record_in_store(&lifecycle_store, run_id, |record| {
        record.metadata["provider_executions"][0]["model"] = json!("openai/gpt-5.6-terra");
    })
    .expect("corrected terminal model");
    let states: Vec<_> = durable_events(&lifecycle_store, run_id)
        .into_iter()
        .filter_map(|event| event.data["state"].as_str().map(str::to_string))
        .collect();
    assert_eq!(states, ["queued", "running", "succeeded"]);
    assert!(durable_events(&lifecycle_store, run_id)
        .iter()
        .filter(|event| event.kind == "task.state_changed")
        .all(|event| event.data["task_id"] == "task-a"
            && event.task.as_ref().map(|task| task.as_str()) == Some("task-a")));
}

#[test]
fn aggregate_progress_distinguishes_messages_and_reuses_receipts_on_replay() {
    with_isolated_home(|_| {
        let lifecycle_store = AgentTaskLifecycleStore::from_environment().unwrap();
        let plan = test_plan();
        let mut aggregate = succeeded_aggregate(&plan);
        aggregate.events = vec![
            AgentTaskProgressEvent {
                task_id: "task-a".to_string(),
                state: ControlPlaneState::Running,
                attempt: 1,
                message: Some("first".to_string()),
            },
            AgentTaskProgressEvent {
                task_id: "task-a".to_string(),
                state: ControlPlaneState::Running,
                attempt: 1,
                message: Some("second".to_string()),
            },
            AgentTaskProgressEvent {
                task_id: "task-a".to_string(),
                state: ControlPlaneState::Succeeded,
                attempt: 1,
                message: Some("ok".to_string()),
            },
        ];
        record_completed_run(&plan, &aggregate, Some("durable-aggregate-repeat"))
            .expect("completed");
        let events: Vec<_> = durable_events(&lifecycle_store, "durable-aggregate-repeat")
            .into_iter()
            .filter(|event| event.kind == "task.state_changed")
            .collect();
        aggregate.events.reverse();
        let mut record = lifecycle_store
            .read_record("durable-aggregate-repeat")
            .expect("record");
        lifecycle_store
            .import_record_with_aggregate(&mut record, &aggregate)
            .expect("reordered replay");
        let log = logs_in_store(&lifecycle_store, &record.run_id).expect("canonical logs");
        assert!(log
            .events
            .iter()
            .filter(|event| event.kind == "task.state_changed")
            .eq(events.iter()));
        assert_eq!(
            log.schema,
            homeboy_control_plane_contract::CONTROL_PLANE_EVENT_PAGE_SCHEMA
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.data["message"] == "task submitted")
                .count(),
            1
        );
        assert!(events
            .iter()
            .any(|event| event.data["state"] == "succeeded" && event.data["message"] == "ok"));
        let running: Vec<_> = events
            .into_iter()
            .filter(|event| event.data["state"] == "running")
            .collect();
        assert_eq!(running.len(), 2);
        assert_eq!(running[0].data["message"], "first");
        assert_eq!(running[1].data["message"], "second");
        assert_eq!(running[0].data["task_id"], "task-a");
        assert_ne!(running[0].sequence, running[1].sequence);
        assert_eq!(
            running[0].schema,
            homeboy_control_plane_contract::CONTROL_PLANE_EVENT_SCHEMA
        );
        assert_eq!(running[0].run.as_str(), record.run_id);
        assert_eq!(
            running[0].task.as_ref().map(|id| id.as_str()),
            Some("task-a")
        );
    });
}

#[test]
fn imported_aggregate_does_not_invent_submit_for_foreign_tasks() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "durable-imported-tasks", |_| Ok(json!({})))
        .expect("submitted");
    let mut aggregate = succeeded_aggregate(&plan);
    aggregate.outcomes[0].task_id = "task-b".to_string();
    aggregate.events = vec![AgentTaskProgressEvent {
        task_id: "task-b".to_string(),
        state: ControlPlaneState::Succeeded,
        attempt: 1,
        message: Some("imported".to_string()),
    }];
    let mut record = lifecycle_store
        .read_record("durable-imported-tasks")
        .expect("record");
    lifecycle_store
        .import_record_with_aggregate(&mut record.clone(), &aggregate)
        .expect("imported aggregate");
    record = lifecycle_store
        .read_record("durable-imported-tasks")
        .expect("updated");
    lifecycle_store
        .write_record(&record)
        .expect("later record write");
    let events = durable_events(&lifecycle_store, "durable-imported-tasks");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.data["message"] == "task submitted")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .find(|event| event.data["message"] == "task submitted")
            .and_then(|event| event.data["task_id"].as_str()),
        Some("task-a")
    );
    assert!(events
        .iter()
        .any(|event| event.data["task_id"] == "task-b" && event.data["message"] == "imported"));
    assert!(!events.iter().any(
        |event| event.data["message"] == "task submitted" && event.data["task_id"] == "task-b"
    ));
}

#[test]
fn queued_progress_is_emitted_once_across_record_rewrites() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "durable-age-queued";
    lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    let original = durable_events(&lifecycle_store, run_id);
    lifecycle_store
        .write_record(&lifecycle_store.read_record(run_id).expect("record"))
        .expect("replay submission write");
    rewrite_record_in_store(&lifecycle_store, run_id, |record| {
        record.submitted_at = "2020-01-01T00:00:00Z".to_string();
    })
    .expect("aged submitted_at");
    let events = durable_events(&lifecycle_store, run_id);
    assert_eq!(events, original);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data["state"], "queued");
    assert_eq!(
        events[0].task.as_ref().map(|task| task.as_str()),
        Some("task-a")
    );
    assert_eq!(events[0].data["message"], "task submitted");
}

#[test]
fn cli_and_service_events_agree_on_the_canonical_ledger() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "durable-reader-agreement";
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");
    reserve_provider_execution_in_store(&lifecycle_store, run_id, &plan.tasks[0], 1)
        .expect("reserved");

    let logs = logs_in_store(&lifecycle_store, run_id).expect("logs");
    let events =
        control_plane_events_in_store(&lifecycle_store, run_id, None).expect("service events");
    assert_eq!(logs.events, events.events);
    assert_eq!(logs.events, durable_events(&lifecycle_store, run_id));
    assert_eq!(
        logs.events
            .iter()
            .map(|event| event.data["state"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        ["queued", "running"]
    );
}

fn seed_historical_fixture(store: &AgentTaskLifecycleStore, run_id: &str) -> AgentTaskRunRecord {
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    let mut record = store.read_record(run_id).expect("record");
    record.metadata["provider_executions"] = json!([{
        "key": "task-a:1",
        "task_id": "task-a",
        "attempt": 1,
        "backend": "pi",
        "state": "running",
        "started_at": "2026-07-24T00:00:00Z"
    }]);
    record.metadata["cook_operation_claims"] = json!([
        {
            "operation_key": "control-plane-action:cancel:receipted",
            "leased_at": "2026-07-24T00:00:01Z",
            "completed_at": "2026-07-24T00:00:02Z",
            "intent": { "action": "cancel" },
            "result": { "outcome": "succeeded" }
        },
        {
            "operation_key": "control-plane-action:cancel:unreceipted",
            "leased_at": "2026-07-24T00:00:03Z",
            "completed_at": "2026-07-24T00:00:04Z",
            "intent": { "action": "cancel" },
            "result": { "outcome": "succeeded" }
        }
    ]);
    persist_record_without_writer(store, &record);
    let record = store.read_record(run_id).expect("persisted record");
    append_ledger_event(
        store,
        &record,
        action_append_request(
            "control-plane-action:cancel:receipted",
            "action.accepted",
            json!({
                "operation_key": "control-plane-action:cancel:receipted",
                "acknowledgement": "receipted"
            }),
        ),
    );
    append_ledger_event(
        store,
        &record,
        action_append_request(
            "control-plane-action:cancel:receipted",
            "action.succeeded",
            json!({
                "outcome": "succeeded",
                "acknowledgement": "receipted"
            }),
        ),
    );
    append_ledger_event(
        store,
        &record,
        ControlPlaneEventAppendRequest {
            schema: CONTROL_PLANE_EVENT_APPEND_REQUEST_SCHEMA.to_string(),
            idempotency_key: "external-progress-1".to_string(),
            actor: "broker:test".to_string(),
            kind: "run.progress".to_string(),
            source: ControlPlaneEventSource {
                component: "external".to_string(),
                instance: None,
            },
            occurred_at: Some("2026-07-24T00:00:05Z".to_string()),
            task: None,
            attempt: None,
            execution: None,
            data: json!({ "message": "external note" }),
            artifacts: Vec::new(),
            evidence: Vec::new(),
        },
    );
    record
}

#[test]
fn owning_write_migrates_historical_progress_twice_without_read_writes() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "owning-write-migration";
    seed_historical_fixture(&lifecycle_store, run_id);

    let before = durable_events(&lifecycle_store, run_id);
    let logs = logs_in_store(&lifecycle_store, run_id).expect("pre-migration logs");
    let service = control_plane_events_in_store(&lifecycle_store, run_id, None)
        .expect("pre-migration service");
    assert_eq!(logs.events, service.events);
    assert_eq!(logs.events, before);
    assert!(
        !before.iter().any(|event| event.data["state"] == "running"),
        "reads must not migrate provider progress"
    );
    assert_eq!(
        durable_events(&lifecycle_store, run_id).len(),
        before.len(),
        "reads must not mint ledger events"
    );

    lifecycle_store
        .write_record(&lifecycle_store.read_record(run_id).expect("record"))
        .expect("first owning migration");
    let first = durable_events(&lifecycle_store, run_id);
    lifecycle_store
        .write_record(&lifecycle_store.read_record(run_id).expect("record"))
        .expect("second owning migration");
    let second = durable_events(&lifecycle_store, run_id);
    assert_eq!(first, second, "migration is idempotent");
    let logs = logs_in_store(&lifecycle_store, run_id).expect("migrated logs");
    let service =
        control_plane_events_in_store(&lifecycle_store, run_id, None).expect("migrated service");
    assert_eq!(logs.events, service.events);
    assert_eq!(logs.events, first);
    assert!(first.iter().any(|event| event.data["state"] == "queued"));
    assert!(first.iter().any(|event| event.data["message"]
        .as_str()
        .is_some_and(|message| message.contains("provider execution running"))));
    assert!(first
        .iter()
        .any(|event| event.kind == "run.progress" && event.data["message"] == "external note"));
    assert!(first.iter().any(|event| {
        event.kind == "action.accepted" && event.data.get("acknowledgement").is_none()
    }));
    assert!(first
        .iter()
        .any(|event| event.kind == "action.succeeded"
            && event.data["acknowledgement"] == "receipted"));
}

#[test]
fn obsolete_event_cursors_expire_with_reset_guidance() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "obsolete-cursor";
    lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    let numeric = homeboy_control_plane_contract::EventCursor::new("1").expect("numeric");
    let error = control_plane_events_in_store(&lifecycle_store, run_id, Some(&numeric))
        .expect_err("numeric cursor");
    assert_eq!(error.class, ControlPlaneErrorClass::CursorExpired);
    assert!(error.message.contains("retry without a cursor to reset"));
    let v1_bytes = serde_json::to_vec(&json!({
        "schema": "homeboy/control-plane-event-cursor/v1",
        "run_id": run_id,
        "sequence": 1,
    }))
    .expect("v1 payload");
    let v1 = homeboy_control_plane_contract::EventCursor::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v1_bytes),
    )
    .expect("v1 cursor");
    let error =
        control_plane_events_in_store(&lifecycle_store, run_id, Some(&v1)).expect_err("v1 cursor");
    assert_eq!(error.class, ControlPlaneErrorClass::CursorExpired);
    assert!(error.message.contains("retry without a cursor to reset"));
}

#[test]
fn canonical_already_satisfied_does_not_synthesize_a_claim_succeeded() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "canonical-action-no-duplicate-terminal";
    lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    let mut record = lifecycle_store.read_record(run_id).expect("record");
    append_ledger_event(
        &lifecycle_store,
        &record,
        action_append_request(
            "control-plane-action:reconcile:canonical",
            "action.accepted",
            json!({
                "acknowledgement": "canonical",
                "operation_digest": homeboy_engine_primitives::content_hash::sha256_hex(
                    b"control-plane-action:reconcile:canonical"
                )
            }),
        ),
    );
    append_ledger_event(
        &lifecycle_store,
        &record,
        action_append_request(
            "control-plane-action:reconcile:canonical",
            "action.already_satisfied",
            json!({
                "acknowledgement": "canonical",
                "outcome": "already_satisfied",
                "operation_digest": homeboy_engine_primitives::content_hash::sha256_hex(
                    b"control-plane-action:reconcile:canonical"
                )
            }),
        ),
    );
    record.metadata["cook_operation_claims"] = json!([
        {
            "operation_key": "control-plane-action:reconcile:canonical",
            "leased_at": "2026-07-24T00:00:01Z",
            "completed_at": "2026-07-24T00:00:02Z",
            "intent": { "action": "reconcile" },
            "result": { "outcome": "succeeded" }
        },
        {
            "operation_key": "control-plane-action:cancel:legacy",
            "leased_at": "2026-07-24T00:00:03Z",
            "completed_at": "2026-07-24T00:00:04Z",
            "intent": { "action": "cancel" },
            "result": { "outcome": "succeeded" }
        }
    ]);
    lifecycle_store
        .write_record(&record)
        .expect("backfill mixed claims");
    let actions: Vec<_> = durable_events(&lifecycle_store, run_id)
        .into_iter()
        .filter(|event| event.kind.starts_with("action."))
        .map(|event| event.kind)
        .collect();
    assert_eq!(
        actions
            .iter()
            .filter(|kind| *kind == "action.already_satisfied")
            .count(),
        1
    );
    assert_eq!(
        actions
            .iter()
            .filter(|kind| *kind == "action.succeeded")
            .count(),
        1,
        "legacy unreceipted claim may backfill succeeded; canonical already_satisfied must not"
    );
    assert_eq!(
        actions
            .iter()
            .filter(|kind| *kind == "action.accepted")
            .count(),
        2
    );
    assert!(!actions.iter().any(|kind| kind == "action.failed"));
}

#[test]
fn interrupted_canonical_accepted_does_not_synthesize_a_terminal() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "interrupted-canonical-accepted";
    lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    let mut record = lifecycle_store.read_record(run_id).expect("record");
    append_ledger_event(
        &lifecycle_store,
        &record,
        action_append_request(
            "control-plane-action:reconcile:interrupted",
            "action.accepted",
            json!({
                "acknowledgement": "in-flight",
                "operation_digest": homeboy_engine_primitives::content_hash::sha256_hex(
                    b"control-plane-action:reconcile:interrupted"
                )
            }),
        ),
    );
    record.metadata["cook_operation_claims"] = json!([{
        "operation_key": "control-plane-action:reconcile:interrupted",
        "leased_at": "2026-07-24T00:00:01Z",
        "completed_at": "2026-07-24T00:00:02Z",
        "intent": { "action": "reconcile" },
        "result": { "outcome": "succeeded" }
    }]);
    lifecycle_store
        .write_record(&record)
        .expect("recover interrupted action");
    let actions: Vec<_> = durable_events(&lifecycle_store, run_id)
        .into_iter()
        .filter(|event| event.kind.starts_with("action."))
        .map(|event| event.kind)
        .collect();
    assert_eq!(actions, ["action.accepted"]);
}

#[test]
fn run_state_reads_without_resolving_externalized_payloads() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "state-probe-with-externalized-promotion";
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    // A promotion report content-addressed out of the row, as a large one is.
    // Its payload file is absent, so only a read that resolves it can fail.
    let reference = json!({"metadata_payload": {"sha256": "0".repeat(64), "bytes": 1}});
    let db = rusqlite::Connection::open(paths::observation_db_in_root(context.path_roots().data()))
        .expect("observation db");
    db.execute(
        "UPDATE runs SET metadata_json = json_set(metadata_json, \
         '$.agent_task_run.metadata.cook_delivery', json(?2)) WHERE id = ?1",
        rusqlite::params![
            run_id,
            json!({"artifacts": {"promotion": reference}}).to_string()
        ],
    )
    .expect("externalize promotion");

    assert!(store.read_record_bounded(run_id).is_err());
    assert_eq!(
        store.read_run_state(run_id).expect("state probe"),
        RunExecutionState::Queued
    );
}
