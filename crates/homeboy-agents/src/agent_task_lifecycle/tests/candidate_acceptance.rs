//! The typed `candidate_acceptance` field and its conversion from metadata.

use super::*;

/// Runs stored before the typed `candidate_acceptance` field keep the evidence
/// accepting their candidate depends on.
#[test]
fn runs_recorded_before_typed_acceptance_keep_it() {
    use rusqlite::{params, Connection};

    const REPLACEMENTS: &str = "candidate_adoption_replacements";
    const PRESERVED: &str = "candidate_preserved";
    const RECEIPTS: &str = "cook_dispatch_acceptance_receipts";

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let receipt = |id: &str| {
        json!({
            "schema": "homeboy/cook-dispatch-acceptance-receipt/v1",
            "operation_key": format!("dispatch:{id}"),
            "accepted_at": "2020-01-01T00:00:00Z",
            "receipt": {
                "accepted_by": "runner_daemon", "runner_id": "lab", "runner_job_id": "job-1",
            },
        })
    };
    let mut replaced = json!({
        "candidate_sha": "abc", "ai_model": "model", "active_gate": "cargo test",
        "phase": "terminal", "state": "failed", "terminal_error": "gate failed",
        "started_at": "2020-01-01T00:00:00Z", "updated_at": "2020-01-01T00:00:00Z",
        "heartbeat_at": "2020-01-01T00:00:00Z", "completed_at": "2020-01-01T00:00:00Z",
        "resume_count": 0,
    });
    let bare = replaced.clone();
    replaced["owner_pid"] = json!(4242);
    replaced["gate_last_progress_ms_ago"] = json!(17);
    let replacements = json!([replaced, bare]);
    let mut unreadable = receipt("unreadable-receipt");
    unreadable["receipt"]["runner_id"] = json!(7);
    let old = [
        ("dispatched", json!({ RECEIPTS: [receipt("dispatched")] })),
        ("preserved", json!({ PRESERVED: true })),
        ("replaced", json!({ REPLACEMENTS: replacements })),
        (
            "running",
            json!({
                RECEIPTS: [receipt("running")], PRESERVED: true, REPLACEMENTS: replacements,
            }),
        ),
        (
            "unreadable-receipt",
            json!({ RECEIPTS: [receipt("unreadable-receipt"), unreadable], PRESERVED: true }),
        ),
        ("unreadable-flag", json!({ PRESERVED: "yes" })),
        (
            "unreadable-list",
            json!({ REPLACEMENTS: [{"candidate_sha": "abc"}] }),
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
                    RunExecutionState::Succeeded
                });
                record.updated_at = Some("2020-01-01T00:00:00Z".to_string());
            })
            .expect("state");
        let mut document = raw(id);
        let run = &mut document["agent_task_run"];
        assert!(run.get("candidate_acceptance").is_none());
        for (key, value) in keys.as_object().expect("keys") {
            run["metadata"][key] = value.clone();
        }
        write(id, &document);
    }
    let running_before = raw("running");
    let plain_before = raw("plain");
    db.pragma_update(None, "user_version", 8)
        .expect("data version");

    let accepted = |id: &str| {
        store
            .read_record(id)
            .expect("record")
            .candidate_acceptance()
            .clone()
    };
    let keys = |id: &str| {
        let document = raw(id);
        let metadata = &document["agent_task_run"]["metadata"];
        [REPLACEMENTS, PRESERVED, RECEIPTS]
            .into_iter()
            .filter(|key| metadata.get(key).is_some())
            .collect::<Vec<_>>()
    };
    let dispatched =
        dispatch_acceptance_receipt_in_store(&store, "dispatched", "dispatch:dispatched")
            .expect("read")
            .expect("receipt");
    assert_eq!(json!(dispatched), receipt("dispatched"));
    assert!(run_owes_candidate_follow_up_in_store(&store, "preserved").expect("read"));
    let attempts = accepted("replaced").adoption_replacements;
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].gate_last_progress_ms_ago, Some(17));
    assert_eq!(json!(attempts[1]), bare);
    for id in ["dispatched", "preserved", "replaced"] {
        assert!(keys(id).is_empty(), "{id}");
    }
    assert_eq!(raw("plain"), plain_before);
    // An older process may still read the keys of a run in flight.
    let running = accepted("running");
    assert_eq!(running.dispatch_receipts.len(), 1);
    assert!(running.candidate_preserved);
    assert_eq!(running.adoption_replacements, attempts);
    assert_eq!(keys("running"), [REPLACEMENTS, PRESERVED, RECEIPTS]);
    load_plan_for_execution_in_store(&store, "running").expect("the run continues");
    // Evidence that cannot be read stays put and is refused, never guessed.
    for (id, kept, refused) in [
        ("unreadable-receipt", vec![PRESERVED, RECEIPTS], PRESERVED),
        ("unreadable-flag", vec![PRESERVED], PRESERVED),
        ("unreadable-list", vec![REPLACEMENTS], REPLACEMENTS),
    ] {
        assert_eq!(keys(id), kept, "{id}");
        assert!(!store
            .read_record(id)
            .expect("record")
            .has_candidate_acceptance());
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
    assert_eq!(accepted("running"), running);
    // It also drops the typed field, with what no old key ever held, from a run
    // it read after the repair, and adds its own step.
    store
        .rewrite_record_for_test("dispatched", |record| {
            record
                .candidate_acceptance_mut(&SealedWrite::for_test())
                .requirement = Some(AgentTaskAcceptanceRequirement {
                authority: "independent-review".to_string(),
                policy: "release-v1".to_string(),
            });
        })
        .expect("requirement");
    let before = accepted("dispatched");
    let mut older = raw("dispatched");
    let run = &mut older["agent_task_run"];
    run.as_object_mut()
        .expect("run")
        .remove("candidate_acceptance");
    run["metadata"][PRESERVED] = json!(true);
    write("dispatched", &older);
    assert_eq!(
        accepted("dispatched"),
        CandidateAcceptance {
            candidate_preserved: true,
            ..before
        }
    );

    // Only a typed transition changes it afterwards.
    let error = store
        .mutate_record("dispatched", |record| {
            record
                .candidate_acceptance_mut(&SealedWrite::for_test())
                .candidate_preserved = false;
            true
        })
        .expect_err("an annotation cannot change it");
    assert!(error.message.contains("candidate acceptance"), "{error:?}");
}
