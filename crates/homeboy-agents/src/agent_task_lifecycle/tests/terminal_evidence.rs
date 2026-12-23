//! The typed `terminal_evidence` field and its conversion from metadata.

use super::*;

/// Runs stored before the typed `terminal_evidence` field keep what ending or
/// recovering them recorded, in the shapes real stores hold.
#[test]
fn runs_recorded_before_typed_terminal_evidence_keep_it() {
    use rusqlite::{params, Connection};

    const OWNER: &str = "interrupted_owner";
    const PROJECTION: &str = "artifact_projection";
    const CHILD: &str = "detached_cook_handoff_cancellation";
    const STALE: &str = "cancelled_stale_running";
    const RECOVERY: &str = "pre_execution_recovery";
    const DISCONNECT: &str = "recovered_controller_disconnect";
    const OLD_KEYS: [&str; 9] = [
        OWNER,
        "terminal_phase",
        "terminal_failure_classification",
        "stop_reason",
        PROJECTION,
        CHILD,
        STALE,
        RECOVERY,
        DISCONNECT,
    ];

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let owner = json!({
        "schema": "homeboy/agent-task-interrupted-owner/v1",
        "candidate_status": "unavailable",
        "cause": "observer_interrupted_during_provider_execution",
        "in_flight_work_may_be_duplicated": true,
        "provider_budget_consumed": true,
        "provider_executions_consumed": 1,
        "stop_reason": "the observer died",
    });
    let interrupted = json!({
        OWNER: owner,
        "terminal_phase": OWNER,
        "terminal_failure_classification": OWNER,
        "stop_reason": "the observer died",
        PROJECTION: { "status": "complete" },
    });
    let failed = json!({
        "status": "failed",
        "error": "conflicting patch",
        "recovery_action": { "kind": "fetch_and_reconcile", "command": "homeboy agent-task status x" },
    });
    let child = json!({
        "child_pid": 41, "signal": "SIGKILL",
        "signalled_pids": [41, 42], "killed_pids": [42], "surviving_pids": [],
    });
    let recovery = json!({
        "schema": "homeboy/pre-execution-recovery/v1",
        "reason": "retryable_pre_execution_failure",
        "recovered_at": "2020-01-01T00:00:00Z",
    });
    let disconnect = json!({
        "error_code": "runner.controller_disconnected",
        "details": { "job": { "id": "job-1", "exit": null } },
        "hints": ["reconnect"], "task_linkage": [{ "task_id": "task-a", "issue": null }],
        "retryable": null,
    });
    let with = |base: &Value, key: &str, value: Value| {
        let mut changed = base.clone();
        changed[key] = value;
        changed
    };
    let old = [
        ("complete", json!({ PROJECTION: { "status": "complete" } })),
        ("failed", json!({ PROJECTION: failed })),
        ("stale", json!({ STALE: true })),
        ("child", json!({ CHILD: child, STALE: true })),
        (
            "child-bare",
            json!({ CHILD: { "child_pid": 7, "signal": "SIGTERM", "signalled_pids": [7] } }),
        ),
        ("interrupted", interrupted.clone()),
        ("rearmed", json!({ RECOVERY: recovery })),
        ("reconnected", json!({ DISCONNECT: disconnect })),
        ("running", interrupted.clone()),
        (
            "unreadable-status",
            json!({ PROJECTION: { "status": "lost" }, STALE: true }),
        ),
        (
            "unreadable-pid",
            json!({ CHILD: with(&child, "killed_pids", json!([-1])) }),
        ),
        (
            "unreadable-owner",
            json!({ OWNER: with(&owner, "candidate_status", json!("lost")) }),
        ),
        (
            "conflicting-copy",
            with(&interrupted, "stop_reason", json!("something else")),
        ),
        (
            "orphan-copy",
            json!({ "terminal_phase": "gates", STALE: true }),
        ),
        ("plain", json!({})),
    ];

    let db = Connection::open(store.observation_db_path()).expect("database");
    let raw = |id: &str| -> Value {
        let sql = "SELECT metadata_json FROM runs WHERE id = ?1";
        let text: String = db.query_row(sql, [id], |row| row.get(0)).expect("row");
        serde_json::from_str(&text).expect("json")
    };
    let write = |id: &str, document: &Value| {
        let sql = "UPDATE runs SET metadata_json = ?1 WHERE id = ?2";
        db.execute(sql, params![document.to_string(), id])
            .expect("write");
    };
    for (id, keys) in &old {
        store
            .submit_plan_with_runtime_admission(&test_plan(), id, |_| Ok(json!({})))
            .expect("submitted");
        store
            .rewrite_record_for_test(id, |record| {
                record.set_state_for_test(if *id == "running" {
                    RunExecutionState::Running
                } else {
                    RunExecutionState::Failed
                });
                record.updated_at = Some("2020-01-01T00:00:00Z".to_string());
            })
            .expect("state");
        let mut document = raw(id);
        let run = &mut document["agent_task_run"];
        assert!(run.get("terminal_evidence").is_none());
        for (key, value) in keys.as_object().expect("keys") {
            run["metadata"][key] = value.clone();
        }
        write(id, &document);
    }
    let running_before = raw("running");
    let plain_before = raw("plain");
    db.pragma_update(None, "user_version", 9)
        .expect("data version");

    let evidence = |id: &str| {
        store
            .read_record(id)
            .expect("record")
            .terminal_evidence()
            .clone()
    };
    let keys = |id: &str| {
        let document = raw(id);
        let metadata = &document["agent_task_run"]["metadata"];
        OLD_KEYS
            .into_iter()
            .filter(|key| metadata.get(key).is_some())
            .collect::<Vec<_>>()
    };

    assert_eq!(
        json!(evidence("complete")),
        json!({ PROJECTION: { "status": "complete" } })
    );
    assert_eq!(json!(evidence("failed")), json!({ PROJECTION: failed }));
    assert!(run_owes_candidate_follow_up_in_store(&store, "failed").expect("read"));
    assert_eq!(json!(evidence("stale")), json!({ STALE: true }));
    assert_eq!(
        json!(evidence("child")),
        json!({ STALE: true, "detached_handoff_cancellation": child })
    );
    let bare = evidence("child-bare").detached_handoff_cancellation;
    assert!(bare.is_some_and(|child| child.killed_pids.is_empty()));
    // The three copies of the interruption are stored once.
    let interruption = json!({ OWNER: owner, PROJECTION: { "status": "complete" } });
    assert_eq!(json!(evidence("interrupted")), interruption);
    assert_eq!(json!(evidence("rearmed")), json!({ RECOVERY: recovery }));
    assert_eq!(
        json!(evidence("reconnected")),
        json!({ DISCONNECT: disconnect })
    );
    for id in [
        "complete",
        "failed",
        "stale",
        "child",
        "child-bare",
        "interrupted",
        "rearmed",
        "reconnected",
    ] {
        assert!(keys(id).is_empty(), "{id}");
    }
    assert_eq!(raw("plain"), plain_before);
    // An older process may still read the keys of a run in flight.
    let running = evidence("running");
    assert_eq!(json!(running), interruption);
    assert_eq!(keys("running"), OLD_KEYS[..5]);
    load_plan_for_execution_in_store(&store, "running").expect("the run continues");
    // Evidence that cannot be read stays put and is refused, never guessed.
    for (id, kept, refused) in [
        ("unreadable-status", vec![PROJECTION, STALE], PROJECTION),
        ("unreadable-pid", vec![CHILD], CHILD),
        ("unreadable-owner", vec![OWNER], OWNER),
        ("conflicting-copy", OLD_KEYS[..5].to_vec(), OWNER),
        (
            "orphan-copy",
            vec!["terminal_phase", STALE],
            "terminal_phase",
        ),
    ] {
        assert_eq!(keys(id), kept, "{id}");
        assert!(!store
            .read_record(id)
            .expect("record")
            .has_terminal_evidence());
        let error = load_plan_for_execution_in_store(&store, id).unwrap_err();
        assert!(error.message.contains(&format!("`{refused}`")), "{error:?}");
    }

    let writes = || -> i64 {
        db.pragma_query_value(None, "data_version", |row| row.get(0))
            .expect("data version")
    };
    let repaired = writes();
    store.open_observation_initialized().expect("second open");
    assert_eq!(writes(), repaired, "a second open must not write");

    // An older process commits a run it read before the repair.
    write("running", &running_before);
    assert_eq!(evidence("running"), running);
    // It also drops the typed field from a run it read after the repair, and
    // adds its own step.
    let mut older = raw("stale");
    let run = &mut older["agent_task_run"];
    run.as_object_mut()
        .expect("run")
        .remove("terminal_evidence");
    run["metadata"][PROJECTION] = failed.clone();
    write("stale", &older);
    assert_eq!(
        json!(evidence("stale")),
        json!({ STALE: true, PROJECTION: failed })
    );

    // Only a typed transition changes it afterwards.
    let error = store
        .mutate_record("stale", |record| {
            record.terminal_evidence_for_test().cancelled_stale_running = false;
            true
        })
        .expect_err("an annotation cannot change it");
    assert!(error.message.contains("terminal evidence"), "{error:?}");
}
