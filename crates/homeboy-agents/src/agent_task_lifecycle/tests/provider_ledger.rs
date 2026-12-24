//! The typed ledger of provider runs and its conversion from metadata.

use super::*;

const LEDGER: &str = "provider_executions";
const SEEN: &str = "2020-01-01T00:00:00Z";

/// An entry as builds before the typed ledger stored it, and as it is now.
fn recorded_entry(run_id: &str, attempt: u32, state: &str) -> (Value, Value) {
    let typed = json!({
        "task_id": "task-a", "attempt": attempt, "backend": "pi", "model": "openai/model",
        "route": "openai/model", "state": state, "started_at": SEEN, "finished_at": SEEN,
        "owner_identity": format!("{run_id}:task-a:{attempt}"),
        "execution_identity": format!("{run_id}:task-a:{attempt}:execution"),
        "heartbeat_at": SEEN, "heartbeat_source": "workspace_activity",
        "runtime_evidence": { "stdout": "file:///out", "stderr": "file:///err",
            "structured_progress": "file:///progress" },
        "launch_context": {
            "schema": "homeboy/agent-task-provider-launch-context/v1", "plan_id": "plan",
            "run_id": run_id, "task_id": "task-a", "attempt": attempt, "provider_id": "pi.executor",
            "backend": "pi", "workspace_root": "/repo", "execution_cwd": "/repo",
            "inherited_env_names": ["PATH"], "public_env": { "MODE": "test" },
            "secret_env_plan": {
                "schema": "homeboy/secret-env-plan/v1", "secret_env_names": ["TOKEN"],
                "status": [{ "name": "TOKEN", "configured": false, "source": "missing" }],
            },
            "portable": false, "portability_blockers": ["needs TOKEN"],
        },
    });
    let mut stored = typed.clone();
    for (field, value) in [
        ("key", json!(format!("task-a:{attempt}"))),
        ("owner_pid", json!(1)),
        ("owner_linux_starttime_ticks", json!(null)),
        ("owner_state", json!("dead")),
        ("workspace_activity_observed_at", json!(SEEN)),
        ("post_provider_cleanup_elapsed_ms", json!(5)),
        ("post_provider_cleanup_finished_at", json!(SEEN)),
    ] {
        stored[field] = value;
    }
    stored["runtime_evidence"]["capture"] = json!("bounded_incremental");
    (stored, typed)
}

/// Runs stored before the typed ledger keep every provider run they reserved.
#[test]
fn runs_recorded_before_typed_provider_executions_keep_it() {
    use rusqlite::{params, Connection};

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let without = |(mut stored, mut typed): (Value, Value), fields: &[&str]| {
        for field in fields {
            stored.as_object_mut().unwrap().remove(*field);
            typed.as_object_mut().unwrap().remove(*field);
        }
        (stored, typed)
    };
    let mut readable: Vec<(&str, Vec<(Value, Value)>)> = [
        "succeeded",
        "candidate_recoverable",
        "failed",
        "cancelled",
        "timed_out",
        "admission_refused",
    ]
    .map(|state| (state, vec![recorded_entry(state, 1, state)]))
    .to_vec();
    let mut unknown_model = without(
        recorded_entry("unknown-model", 1, "failed"),
        &["model", "route"],
    );
    unknown_model.0["model"] = json!(null);
    unknown_model.0["route"] = json!(null);
    readable.extend([
        (
            "no-launch-context",
            vec![without(
                recorded_entry("no-launch-context", 1, "failed"),
                &["launch_context", "runtime_evidence"],
            )],
        ),
        (
            "no-route",
            vec![without(recorded_entry("no-route", 1, "failed"), &["route"])],
        ),
        ("unknown-model", vec![unknown_model]),
        (
            "retried",
            vec![
                recorded_entry("retried", 1, "failed"),
                recorded_entry("retried", 2, "succeeded"),
            ],
        ),
        ("empty", Vec::new()),
        (
            "running",
            vec![without(
                recorded_entry("running", 1, "running"),
                &["finished_at"],
            )],
        ),
    ]);
    let changed = |id: &str, field: &str, value: Value| {
        let mut entry = recorded_entry(id, 1, "failed").0;
        *entry.pointer_mut(field).expect("field") = value;
        json!([entry])
    };
    let entry = recorded_entry("bad-duplicate", 1, "failed").0;
    let unreadable = [
        ("bad-list", json!({ "state": "failed" })),
        ("bad-state", changed("bad-state", "/state", json!("paused"))),
        ("bad-attempt", changed("bad-attempt", "/attempt", json!(-1))),
        (
            "bad-owner",
            changed("bad-owner", "/owner_identity", json!(null)),
        ),
        (
            "bad-heartbeat",
            changed("bad-heartbeat", "/heartbeat_source", json!("pulse")),
        ),
        (
            "bad-context",
            changed("bad-context", "/launch_context/public_env", json!(["A=B"])),
        ),
        ("bad-duplicate", json!([entry, entry])),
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
    let old = readable
        .iter()
        .map(|(id, entries)| {
            let stored = entries.iter().map(|(stored, _)| stored).collect::<Vec<_>>();
            (*id, Some(json!(stored)))
        })
        .chain(
            unreadable
                .iter()
                .map(|(id, value)| (*id, Some(value.clone()))),
        )
        .chain([("plain", None)]);
    for (id, value) in old {
        store
            .submit_plan_with_runtime_admission(&test_plan(), id, |_| Ok(json!({})))
            .expect("submitted");
        store
            .rewrite_record_for_test(id, |record| {
                record.set_state_for_test(if id == "running" {
                    RunExecutionState::Running
                } else {
                    RunExecutionState::Failed
                });
                record.updated_at = Some(SEEN.to_string());
            })
            .expect("state");
        let mut document = raw(id);
        let run = &mut document["agent_task_run"];
        assert!(run.get(LEDGER).is_none());
        if let Some(value) = value {
            run["metadata"][LEDGER] = value;
        }
        write(id, &document);
    }
    let running_before = raw("running");
    let plain_before = raw("plain");
    db.pragma_update(None, "user_version", 13)
        .expect("data version");

    let read = |id: &str| store.read_record(id).expect("record");
    let ledger = |id: &str| json!(read(id).provider_executions());
    let keeps_key = |id: &str| raw(id)["agent_task_run"]["metadata"].get(LEDGER).is_some();
    for (id, entries) in &readable {
        let typed: Vec<_> = entries.iter().map(|(_, typed)| typed).collect();
        assert_eq!(ledger(id), json!(typed), "{id}");
        assert!(read(id).has_provider_execution_ledger(), "{id}");
        // An older process may still read the key of a run in flight.
        assert_eq!(keeps_key(id), *id == "running", "{id}");
    }
    assert_eq!(raw("plain"), plain_before);
    assert_eq!(read("admission_refused").provider_executions_consumed(), 0);
    assert_eq!(read("retried").provider_executions_consumed(), 2);
    load_plan_for_execution_in_store(&store, "running").expect("the run continues");
    // A ledger that cannot be read stays put and is refused, never guessed.
    for (id, _) in &unreadable {
        assert!(keeps_key(id), "{id}");
        assert_eq!(ledger(id), json!([]), "{id}");
        let error = load_plan_for_execution_in_store(&store, id).unwrap_err();
        assert!(error.message.contains(&format!("`{LEDGER}`")), "{error:?}");
    }

    let writes = || -> i64 {
        db.pragma_query_value(None, "data_version", |row| row.get(0))
            .expect("data version")
    };
    let repaired = writes();
    store.open_observation_initialized().expect("second open");
    assert_eq!(writes(), repaired, "a second open must not write");

    // An older process commits a run it read before the repair, and then the
    // provider run it ended and the one it reserved.
    let running = ledger("running");
    write("running", &running_before);
    assert_eq!(ledger("running"), running);
    let ended = recorded_entry("running", 1, "timed_out");
    let next = recorded_entry("running", 2, "succeeded");
    let mut older = running_before;
    older["agent_task_run"]["metadata"][LEDGER] = json!([ended.0, next.0]);
    write("running", &older);
    assert_eq!(ledger("running"), json!([ended.1, next.1]));
    // It also drops the typed field from a run it read after the repair.
    let mut older = raw("succeeded");
    let run = older["agent_task_run"].as_object_mut().expect("run");
    run.remove(LEDGER);
    write("succeeded", &older);
    assert_eq!(ledger("succeeded"), json!([readable[0].1[0].1]));

    // Only a typed transition changes it afterwards.
    let error = store
        .mutate_record("failed", |record| {
            record.set_provider_execution_for_test(ProviderExecutionState::Running);
            true
        })
        .expect_err("an annotation cannot change it");
    assert!(error.message.contains("provider executions"), "{error:?}");
}
