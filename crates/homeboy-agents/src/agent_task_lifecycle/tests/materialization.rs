//! The typed materialization and its conversion from metadata.

use super::*;

/// Runs stored before the typed materialization keep the checkout the
/// controller recorded, in the shapes real stores hold.
#[test]
fn runs_recorded_before_typed_materialization_keep_it() {
    use rusqlite::{params, Connection};

    const CHECKOUT: &str = "source_checkout";
    const IDS: &str = "materialization_execution_ids";
    const OWNER: &str = "materialization_owner";
    const RESUME: &str = "materialization_resume";
    const OLD_KEYS: [&str; 4] = [CHECKOUT, IDS, OWNER, RESUME];

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let seen = "2020-01-01T00:00:00Z";
    let observed = json!({
        "schema": LAB_SOURCE_CHECKOUT_SCHEMA, "local_path": "/repo", "git_branch": "main",
        "git_sha": "abc", "git_remote": "https://example.test/repo.git", "dirty": false,
    });
    // Git could not answer for this checkout.
    let ungit = json!({
        "schema": LAB_SOURCE_CHECKOUT_SCHEMA, "local_path": "/repo", "git_branch": null,
        "git_sha": null, "git_remote": null, "dirty": null,
    });
    let synced = json!({
        "runner_id": "lab", "local_path": "/repo", "remote_path": "/lab/repo",
        "workspace_root": "/lab", "git_branch": "main", "git_sha": "abc", "dirty": true,
        "sync_mode": "lab_offload", "workspace_snapshot_identity": "snapshot",
        "snapshot_hash": "hash", "synced_at": seen, "sync_excludes": [".git/"],
    });
    let mut approved = synced.clone();
    approved["repository_integrity_evidence"] = json!({
        "origin": "https://example.test/repo.git", "sha256": "digest",
        "symlink_exceptions": [{ "path": "link", "reason": "kept", "target_base64": "Li4=" }],
    });
    let mut bad_evidence = approved.clone();
    bad_evidence["repository_integrity_evidence"]["symlink_exceptions"][0]["reason"] = json!(1);
    let mut bad_excludes = synced.clone();
    bad_excludes["sync_excludes"] = json!([1]);
    let resume = "resume reuses the controller proxy and recorded completed staging";
    let running = json!({
        CHECKOUT: observed, IDS: ["runner-job-1"], OWNER: "controller_job", RESUME: resume,
    });
    let old = [
        ("observed", running.clone()),
        ("ungit", json!({ CHECKOUT: ungit })),
        (
            "synced",
            json!({ CHECKOUT: synced, IDS: [], RESUME: resume }),
        ),
        ("approved", json!({ CHECKOUT: approved })),
        ("staged", json!({ IDS: [], RESUME: resume })),
        ("running", running.clone()),
        (
            "unreadable-shape",
            json!({ CHECKOUT: { "path": "/repo" }, IDS: [] }),
        ),
        ("unreadable-evidence", json!({ CHECKOUT: bad_evidence })),
        ("unreadable-excludes", json!({ CHECKOUT: bad_excludes })),
        ("unknown-owner", json!({ OWNER: "someone" })),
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
        assert!(run.get("materialization").is_none());
        for (key, value) in keys.as_object().expect("keys") {
            run["metadata"][key] = value.clone();
        }
        write(id, &document);
    }
    let running_before = raw("running");
    let plain_before = raw("plain");
    db.pragma_update(None, "user_version", 11)
        .expect("data version");

    let read = |id: &str| store.read_record(id).expect("record");
    let materialization = |id: &str| json!(read(id).materialization());
    let keys = |id: &str| {
        let document = raw(id);
        let metadata = &document["agent_task_run"]["metadata"];
        OLD_KEYS
            .into_iter()
            .filter(|key| metadata.get(key).is_some())
            .collect::<Vec<_>>()
    };

    // The checkout serializes as it was stored: the Lab circuit hashes it.
    for (id, expected) in [
        ("observed", json!({ CHECKOUT: observed })),
        ("ungit", json!({ CHECKOUT: ungit })),
        ("synced", json!({ CHECKOUT: synced })),
        ("approved", json!({ CHECKOUT: approved })),
        ("staged", json!({})),
    ] {
        assert_eq!(materialization(id), expected, "{id}");
        assert!(read(id).has_materialization(), "{id}");
        assert!(keys(id).is_empty(), "{id}");
    }
    assert_eq!(raw("plain"), plain_before);
    // An older process may still read the keys of a run in flight.
    assert_eq!(materialization("running"), json!({ CHECKOUT: observed }));
    assert_eq!(keys("running"), OLD_KEYS);
    load_plan_for_execution_in_store(&store, "running").expect("the run continues");
    // A value that cannot be read stays put and is refused, never guessed.
    for (id, kept, refused) in [
        ("unreadable-shape", vec![CHECKOUT, IDS], CHECKOUT),
        ("unreadable-evidence", vec![CHECKOUT], CHECKOUT),
        ("unreadable-excludes", vec![CHECKOUT], CHECKOUT),
        ("unknown-owner", vec![OWNER], OWNER),
    ] {
        assert_eq!(keys(id), kept, "{id}");
        assert!(!read(id).has_materialization(), "{id}");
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
    assert_eq!(materialization("running"), json!({ CHECKOUT: observed }));
    let mut older = running_before;
    older["agent_task_run"]["metadata"][CHECKOUT] = synced.clone();
    write("running", &older);
    assert_eq!(materialization("running"), json!({ CHECKOUT: synced }));
    // It also drops the typed field from a run it read after the repair.
    let mut older = raw("approved");
    older["agent_task_run"]
        .as_object_mut()
        .expect("run")
        .remove("materialization");
    write("approved", &older);
    assert_eq!(materialization("approved"), json!({ CHECKOUT: approved }));

    // Only a typed transition changes it afterwards.
    let error = store
        .mutate_record("synced", |record| {
            record.materialization_for_test().source_checkout = None;
            true
        })
        .expect_err("an annotation cannot change it");
    assert!(error.message.contains("materialization"), "{error:?}");
}
