//! The typed provider execution and its conversion from metadata.

use super::*;

/// Runs stored before the typed provider execution keep what the controller
/// recorded about their provider, in the shapes real stores hold.
#[test]
fn runs_recorded_before_typed_provider_execution_keep_it() {
    use homeboy_core::runner_job_execution_context::RunnerJobExecutionContext;
    use rusqlite::{params, Connection};

    const STATE: &str = "provider_state";
    const QUEUE: &str = "runner_queue";
    const PROVIDER: &str = "active_provider";
    const SEEN: &str = "runner_job_last_seen_at";
    const OWNERSHIP: &str = "local_provider_ownership";
    const CONTEXT: &str = "runner_execution_context";
    const RUNTIME: &str = "runner_execution_runtime";
    const ROTATION: &str = "provider_rotation";
    const IDS: &str = "provider_run_ids";
    const OLD_KEYS: [&str; 9] = [
        STATE, QUEUE, PROVIDER, SEEN, OWNERSHIP, CONTEXT, RUNTIME, ROTATION, IDS,
    ];

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let queue = |state: &str, owner: Value| {
        json!({
            "state": state, "ordering": "fifo",
            "dispatch_eligibility": "runner_capacity_lease", "owner_runner_id": owner,
        })
    };
    let route = json!({ "backend": "pi", "model": "openai/gpt" });
    let seen = "2020-01-01T00:00:00Z";
    let active = json!({
        STATE: "active", QUEUE: queue("claimed", Value::Null), PROVIDER: route,
        SEEN: seen, ROTATION: { "entries": [route] }, IDS: [],
    });
    let ownership = json!({
        "state": "owner_dead", "reconciled_at": seen, "recovery_identity": ["run:0", null],
    });
    let evidence = RunnerJobExecutionContext::local("homeboy")
        .evidence_record()
        .expect("evidence");
    let old = [
        ("active", active.clone()),
        (
            "waiting",
            json!({ STATE: "queued", QUEUE: queue("waiting_for_capacity", json!("lab")) }),
        ),
        ("pending", json!({ STATE: "pending", IDS: [] })),
        ("synchronizing", json!({ STATE: "synchronizing" })),
        ("failed", json!({ STATE: "failed", IDS: [] })),
        ("lost", json!({ OWNERSHIP: ownership, IDS: [] })),
        (
            "remote",
            json!({ CONTEXT: evidence, RUNTIME: { "pin": "a" }, IDS: [] }),
        ),
        ("bare", json!({ IDS: [] })),
        ("running", active.clone()),
        (
            "unreadable-state",
            json!({ STATE: "paused", SEEN: seen, IDS: [] }),
        ),
        (
            "unreadable-queue",
            json!({ QUEUE: queue("lost", Value::Null) }),
        ),
        ("unknown-provider-run", json!({ IDS: ["provider-run-1"] })),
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
                if *id == "active" {
                    record.set_runner_status_for_test(homeboy_core::api_jobs::JobStatus::Running);
                }
            })
            .expect("state");
        let mut document = raw(id);
        let run = &mut document["agent_task_run"];
        assert!(run["runner_observation"]
            .get("provider_execution")
            .is_none());
        for (key, value) in keys.as_object().expect("keys") {
            run["metadata"][key] = value.clone();
        }
        write(id, &document);
    }
    let running_before = raw("running");
    let plain_before = raw("plain");
    db.pragma_update(None, "user_version", 10)
        .expect("data version");

    let read = |id: &str| store.read_record(id).expect("record");
    let execution = |id: &str| json!(read(id).provider_execution());
    let keys = |id: &str| {
        let document = raw(id);
        let metadata = &document["agent_task_run"]["metadata"];
        OLD_KEYS
            .into_iter()
            .filter(|key| metadata.get(key).is_some())
            .collect::<Vec<_>>()
    };

    let converted = json!({
        "state": "active", QUEUE: { "state": "claimed" }, PROVIDER: route, SEEN: seen,
    });
    for (id, expected) in [
        ("active", converted.clone()),
        (
            "waiting",
            json!({
                "state": "queued",
                QUEUE: { "state": "waiting_for_capacity", "owner_runner_id": "lab" },
            }),
        ),
        ("pending", json!({ "state": "pending" })),
        ("synchronizing", json!({ "state": "synchronizing" })),
        ("failed", json!({ "state": "failed" })),
        ("lost", json!({ "local_ownership": ownership })),
        (
            "remote",
            json!({ "execution_context": evidence, "execution_runtime": { "pin": "a" } }),
        ),
        ("bare", json!({})),
    ] {
        assert_eq!(execution(id), expected, "{id}");
        assert!(read(id).has_provider_execution(), "{id}");
        assert!(keys(id).is_empty(), "{id}");
    }
    assert!(read("waiting").waiting_for_runner_capacity());
    // The rest of the runner observation stays, and one the repair adds holds
    // every field an older process requires.
    assert_eq!(
        read("active").runner_job_status(),
        Some(homeboy_core::api_jobs::JobStatus::Running)
    );
    let added = &raw("pending")["agent_task_run"]["runner_observation"];
    assert_eq!(added["disconnected"], false);
    RunnerJobExecutionContext::from_evidence_record(
        read("remote")
            .provider_execution()
            .execution_context
            .as_ref()
            .expect("context"),
    )
    .expect("the evidence still verifies");
    assert_eq!(raw("plain"), plain_before);
    // An older process may still read the keys of a run in flight.
    assert_eq!(execution("running"), converted);
    assert_eq!(
        keys("running"),
        [STATE, QUEUE, PROVIDER, SEEN, ROTATION, IDS]
    );
    load_plan_for_execution_in_store(&store, "running").expect("the run continues");
    // A value that cannot be read stays put and is refused, never guessed.
    for (id, kept, refused) in [
        ("unreadable-state", vec![STATE, SEEN, IDS], STATE),
        ("unreadable-queue", vec![QUEUE], QUEUE),
        ("unknown-provider-run", vec![IDS], IDS),
    ] {
        assert_eq!(keys(id), kept, "{id}");
        assert!(!read(id).has_provider_execution());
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
    assert_eq!(execution("running"), converted);
    let mut older = running_before;
    older["agent_task_run"]["metadata"][STATE] = json!("synchronizing");
    write("running", &older);
    let mut stepped = converted;
    stepped["state"] = json!("synchronizing");
    assert_eq!(execution("running"), stepped);
    // It also drops the typed field from a run it read after the repair.
    let mut older = raw("lost");
    older["agent_task_run"]["runner_observation"]
        .as_object_mut()
        .expect("observation")
        .remove("provider_execution");
    write("lost", &older);
    assert_eq!(execution("lost"), json!({ "local_ownership": ownership }));

    // Only a typed transition changes it afterwards.
    let error = store
        .mutate_record("active", |record| {
            record.provider_execution_for_test().state = None;
            true
        })
        .expect_err("an annotation cannot change it");
    assert!(error.message.contains("provider execution"), "{error:?}");
}
