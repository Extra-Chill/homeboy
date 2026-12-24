//! The typed controller record and its conversion from metadata.

use super::*;

const RECORD: &str = "controller_record";
const FAILURE: &str = "cook_controller_failure";
const PROJECTION: &str = "runner_result_projection";
const STAGING_JOB: &str = "lab_staging_controller_job_id";
const STAGING_RUNNER: &str = "lab_staging_controller_runner_id";
const COMMAND: &str = "remote_command";
const RECOVERED: &str = "recovered_by";
const CLIENT: &str = "client_context";
const REFERENCES: &str = "control_plane_references";
const OLD_KEYS: [&str; 8] = [
    FAILURE,
    PROJECTION,
    STAGING_JOB,
    STAGING_RUNNER,
    COMMAND,
    RECOVERED,
    CLIENT,
    REFERENCES,
];

/// Runs stored before the typed controller record keep what the controller
/// recorded, in the shapes real stores hold.
#[test]
fn runs_recorded_before_typed_controller_failure_keep_it() {
    use rusqlite::{params, Connection};

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let seen = "2020-01-01T00:00:00Z";
    let failure = json!({
        "message": "promotion refused before apply", "code": "validation", "phase": "promotion",
        "status": "failed", "error_code": "refused", "next_action": "retry",
        "worker_log_tail": null, "candidate_retained": true,
        "deepest_cause": { "code": "c", "message": "m", "field": "f", "entry_path": "/p" },
        "details": { "promotion_pre_apply_refusal": true, "free": [null, 1] },
    });
    let typed_failure = json!({
        "message": "promotion refused before apply", "promotion_pre_apply_refusal": true,
        "diagnostic": failure,
    });
    let bare_failure = json!({ "message": "worker stopped", "deepest_cause": null });
    let projection = json!({ "reason": "json_not_run_plan_envelope", "stdout_bytes": 12 });
    let replayed = json!({
        "reason": "runner_job_not_retained", "message": "gone", "source": "daemon_replay",
    });
    let recovered = json!({ "run_id": "replacement", "recovered_at": seen });
    let client = json!({ "caller_context": "sample:session:a", "requester": "sample:user:1" });
    let reference = json!({
        "reference_type": "external_reference", "reference": "job-1", "kind": "runner_job",
        "uri": "homeboy://runner/jobs/1", "registered_at": seen, "actor": "broker",
        "idempotency_digest": "a".repeat(64),
    });
    // Two stored commands hold one long word as a payload reference.
    let word = json!("w".repeat(20 * 1024));
    let bytes = serde_json::to_vec(&word).expect("word");
    let sha256 = homeboy_engine_primitives::content_hash::sha256_hex(&bytes);
    let payloads = context.path_roots().artifacts().join("metadata-payloads");
    std::fs::create_dir_all(&payloads).expect("payload directory");
    std::fs::write(payloads.join(&sha256), &bytes).expect("payload");
    let stored_word = json!({ "metadata_payload": { "sha256": sha256, "bytes": bytes.len() } });

    let running = json!({
        FAILURE: bare_failure, STAGING_JOB: "job", STAGING_RUNNER: "lab",
        COMMAND: ["homeboy", "cook"], CLIENT: client,
    });
    let running_typed = json!({
        "failure": { "message": "worker stopped", "diagnostic": bare_failure },
        "staging_job": { "job_id": "job", "runner_id": "lab" },
        "remote_command": ["homeboy", "cook"], "client": client,
    });
    let readable = [
        (
            "refused",
            json!({ FAILURE: failure }),
            json!({ "failure": typed_failure }),
        ),
        (
            "projected",
            json!({ PROJECTION: projection }),
            json!({ "result_projection": projection }),
        ),
        (
            "replayed",
            json!({ PROJECTION: replayed }),
            json!({ "result_projection": replayed }),
        ),
        (
            "large-command",
            json!({ COMMAND: ["homeboy", stored_word] }),
            json!({ "remote_command": ["homeboy", word] }),
        ),
        ("empty-command", json!({ COMMAND: [] }), json!({})),
        (
            "recovered",
            json!({ RECOVERED: recovered }),
            json!({ "recovered_by": recovered }),
        ),
        (
            "requester-only",
            json!({ CLIENT: { "requester": "sample:user:1" } }),
            json!({ "client": { "requester": "sample:user:1" } }),
        ),
        ("no-client", json!({ CLIENT: {} }), json!({})),
        (
            "registered",
            json!({ REFERENCES: [reference] }),
            json!({ "references": [reference] }),
        ),
        ("running", running, running_typed.clone()),
    ];
    let unreadable = [
        ("bad-failure", json!({ FAILURE: { "code": "x" } }), FAILURE),
        (
            "bad-projection",
            json!({ PROJECTION: { "reason": "r", "source": "guess" } }),
            PROJECTION,
        ),
        ("bad-staging", json!({ STAGING_JOB: "job" }), STAGING_JOB),
        ("bad-command", json!({ COMMAND: ["homeboy", 1] }), COMMAND),
        (
            "bad-recovery",
            json!({ RECOVERED: { "run_id": "r" } }),
            RECOVERED,
        ),
        (
            "bad-client",
            json!({ CLIENT: { "caller_context": 1 } }),
            CLIENT,
        ),
        (
            "bad-references",
            json!({ REFERENCES: { "a": 1 } }),
            REFERENCES,
        ),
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
    let plain = json!({});
    let old = readable
        .iter()
        .map(|(id, keys, _)| (*id, keys))
        .chain(unreadable.iter().map(|(id, keys, _)| (*id, keys)))
        .chain([("plain", &plain)]);
    for (id, keys) in old {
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
                record.updated_at = Some(seen.to_string());
            })
            .expect("state");
        let mut document = raw(id);
        let run = &mut document["agent_task_run"];
        assert!(run.get(RECORD).is_none());
        for (key, value) in keys.as_object().expect("keys") {
            run["metadata"][key] = value.clone();
        }
        write(id, &document);
    }
    let running_before = raw("running");
    let plain_before = raw("plain");
    db.pragma_update(None, "user_version", 14)
        .expect("data version");

    let read = |id: &str| store.read_record(id).expect("record");
    let controller = |id: &str| json!(read(id).controller_record());
    let keys = |id: &str| {
        let document = raw(id);
        let metadata = &document["agent_task_run"]["metadata"];
        OLD_KEYS
            .into_iter()
            .filter(|key| metadata.get(key).is_some())
            .collect::<Vec<_>>()
    };
    for (id, _, typed) in &readable {
        assert_eq!(controller(id), *typed, "{id}");
        assert!(read(id).has_controller_record(), "{id}");
        if *id != "running" {
            assert!(keys(id).is_empty(), "{id}");
        }
    }
    assert_eq!(raw("plain"), plain_before);
    // An older process may still read the keys of a run in flight.
    assert_eq!(
        keys("running"),
        [FAILURE, STAGING_JOB, STAGING_RUNNER, COMMAND, CLIENT]
    );
    load_plan_for_execution_in_store(&store, "running").expect("the run continues");
    // A value that cannot be read stays put and is refused, never guessed.
    for (id, _, refused) in &unreadable {
        assert_eq!(keys(id), [*refused], "{id}");
        assert!(!read(id).has_controller_record(), "{id}");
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
    // own steps: it clears the failure and hands over another command.
    write("running", &running_before);
    assert_eq!(controller("running"), running_typed);
    let mut older = running_before;
    let metadata = &mut older["agent_task_run"]["metadata"];
    metadata.as_object_mut().expect("metadata").remove(FAILURE);
    metadata[COMMAND] = json!(["homeboy", "retry"]);
    write("running", &older);
    let mut stepped = running_typed;
    stepped.as_object_mut().expect("record").remove("failure");
    stepped["remote_command"] = json!(["homeboy", "retry"]);
    assert_eq!(controller("running"), stepped);
    // It also drops the typed field from a run it read after the repair.
    let mut older = raw("refused");
    let run = older["agent_task_run"].as_object_mut().expect("run");
    run.remove(RECORD);
    write("refused", &older);
    assert_eq!(controller("refused"), json!({ "failure": typed_failure }));

    // Only a typed transition changes it afterwards.
    let error = store
        .mutate_record("refused", |record| {
            record.controller_record_for_test().failure = None;
            true
        })
        .expect_err("an annotation cannot change it");
    assert!(error.message.contains("controller record"), "{error:?}");
}
