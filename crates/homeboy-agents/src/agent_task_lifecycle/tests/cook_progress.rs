//! The typed Cook progress and attempt workspace and their conversion from
//! metadata.

use super::*;

/// Runs stored before the typed progress keep what their controller last
/// reported, in the shapes real stores hold.
#[test]
fn runs_recorded_before_typed_progress_keep_it() {
    use rusqlite::{params, Connection};

    const PROGRESS: &str = "cook_progress";
    const PROVISION: &str = "worktree_provision";
    const CLAIMS: &str = "cook_operation_claims";
    const RESET: &str = "fresh_attempt_workspace_reset";
    const OLD_KEYS: [&str; 4] = [PROGRESS, PROVISION, CLAIMS, RESET];

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let seen = "2020-01-01T00:00:00Z";
    let sampled = json!({
        "phase": "provider_start", "attempt": 2, "detail": "gate: cargo test",
        "updated_at": seen, "phase_started_at": seen, "elapsed_ms": 12, "wait_owner":
        "provider_execution", "activity": { "command": "cargo test", "files_changed": 0 },
        "activity_observed_at": seen,
    });
    // The earliest reports had neither a phase start nor an owner.
    let early = json!({ "phase": "terminal", "attempt": 1, "updated_at": seen });
    let mut ended = early.clone();
    ended["detail"] = json!(null);
    ended["terminal_status"] = json!("completed");
    ended["terminal_success"] = json!(true);
    ended["exit_code"] = json!(0);
    let provision = json!({ "handle": "repo@branch", "kind": "native", "action": "existing",
        "path": "/repo@branch" });
    let claim = |state: &str| {
        json!([{ "operation_key": "promote:cook", "state": state, "leased_at": seen,
            "result": { "code": "internal.io_error", "message": "IO error" } }])
    };
    let reset = json!({
        "schema": "homeboy/cook-attempt-workspace-reset/v1", "workspace": "/repo@branch",
        "base": "abc", "previous_head": "def", "dirty_paths": ["src/lib.rs"],
        "snapshot_ref": "refs/homeboy/attempt-reset/cook", "snapshot": "123",
    });
    let mut moved = reset.clone();
    moved.as_object_mut().expect("reset").remove("schema");
    let mut bad_reset = reset.clone();
    bad_reset["dirty_paths"] = json!([1]);
    let running = json!({
        PROGRESS: sampled, PROVISION: provision, CLAIMS: claim("completed"), RESET: reset,
    });
    let old = [
        ("sampled", running.clone()),
        ("early", json!({ PROGRESS: early })),
        ("ended", json!({ PROGRESS: ended, CLAIMS: claim("failed") })),
        ("provisioned", json!({ PROVISION: provision })),
        ("running", running),
        (
            "no-phase",
            json!({ PROGRESS: { "updated_at": seen }, PROVISION: provision }),
        ),
        (
            "bad-attempt",
            json!({ PROGRESS: { "phase": "retry", "attempt": -1, "updated_at": seen } }),
        ),
        ("bad-provision", json!({ PROVISION: "repo@branch" })),
        ("open-claim", json!({ CLAIMS: claim("running") })),
        ("bad-reset", json!({ RESET: bad_reset })),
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
                record.updated_at = Some(seen.to_string());
            })
            .expect("state");
        let mut document = raw(id);
        let run = &mut document["agent_task_run"];
        assert!(run.get("cook_progress").is_none());
        for (key, value) in keys.as_object().expect("keys") {
            run["metadata"][key] = value.clone();
        }
        write(id, &document);
    }
    let running_before = raw("running");
    let plain_before = raw("plain");
    db.pragma_update(None, "user_version", 12)
        .expect("data version");

    let read = |id: &str| store.read_record(id).expect("record");
    let progress = |id: &str| json!(read(id).cook_progress());
    let workspace = |id: &str| {
        json!(read(id)
            .cook_workspace_binding()
            .and_then(|binding| binding.attempt_workspace.clone()))
    };
    let keys = |id: &str| {
        let document = raw(id);
        let metadata = &document["agent_task_run"]["metadata"];
        OLD_KEYS
            .into_iter()
            .filter(|key| metadata.get(key).is_some())
            .collect::<Vec<_>>()
    };

    for (id, expected) in [
        ("sampled", sampled.clone()),
        ("early", early.clone()),
        // How the Cook ended is its delivery's to say.
        ("ended", early.clone()),
        ("provisioned", json!(null)),
    ] {
        assert_eq!(progress(id), expected, "{id}");
        assert!(read(id).has_cook_progress(), "{id}");
        assert!(keys(id).is_empty(), "{id}");
    }
    assert_eq!(workspace("sampled"), moved);
    assert_eq!(raw("plain"), plain_before);
    // An older process may still read the keys of a run in flight.
    assert_eq!(progress("running"), sampled);
    assert_eq!(workspace("running"), moved);
    assert_eq!(keys("running"), OLD_KEYS);
    load_plan_for_execution_in_store(&store, "running").expect("the run continues");
    // A value that cannot be read stays put and is refused, never guessed.
    for (id, kept, refused) in [
        ("no-phase", vec![PROGRESS, PROVISION], PROGRESS),
        ("bad-attempt", vec![PROGRESS], PROGRESS),
        ("bad-provision", vec![PROVISION], PROVISION),
        ("open-claim", vec![CLAIMS], CLAIMS),
        ("bad-reset", vec![RESET], RESET),
    ] {
        assert_eq!(keys(id), kept, "{id}");
        assert_eq!(progress(id), json!(null), "{id}");
        assert_eq!(workspace(id), json!(null), "{id}");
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

    // An older process commits a run it read before the repair, and then its
    // own step.
    write("running", &running_before);
    assert_eq!(progress("running"), sampled);
    assert_eq!(workspace("running"), moved);
    let mut older = running_before;
    older["agent_task_run"]["metadata"][PROGRESS] = ended.clone();
    write("running", &older);
    assert_eq!(progress("running"), early);
    // It also drops the typed fields from a run it read after the repair.
    let mut older = raw("sampled");
    let run = older["agent_task_run"].as_object_mut().expect("run");
    run.remove("cook_progress");
    run.remove("cook_workspace_binding");
    write("sampled", &older);
    assert_eq!(progress("sampled"), sampled);
    assert_eq!(workspace("sampled"), moved);

    // Only a typed transition changes it afterwards.
    let error = store
        .mutate_record("early", |record| {
            record.cook_progress_for_test().phase = "retry".to_string();
            true
        })
        .expect_err("an annotation cannot change it");
    assert!(error.message.contains("Cook progress"), "{error:?}");
}
