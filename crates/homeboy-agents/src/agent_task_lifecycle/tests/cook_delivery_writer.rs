//! The single `cook_delivery` writer (#16049), exercised through real store
//! writes.

use super::*;
use crate::agent_task_service::{
    recorded_finalization_receipt, recorded_promotion_report, CookDelivery,
    CookDeliveryBlockerCode, CookDeliveryState,
};
use homeboy_core::cook_status::{CookStatus, GateVerdict};

fn store_with_run(
    context: &homeboy_core::test_support::HermeticTestContext,
    run_id: &str,
) -> AgentTaskLifecycleStore {
    let lifecycle_store = AgentTaskLifecycleStore::new(context.path_roots());
    lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    lifecycle_store
}

fn promotion(run_id: &str, status: &str, gates: Value) -> Value {
    json!({
        "schema": "homeboy/agent-task-promotion-report/v1",
        "status": status,
        "source": { "kind": "aggregate", "task_id": "task-a", "run_id": run_id },
        "to_worktree": "homeboy@cook",
        "target": { "worktree": "homeboy@cook", "path": "/work/homeboy", "branch": "cook/fix", "head": "abc123" },
        "candidate": { "base_sha": "base", "candidate_sha": "candidate.patch", "tree_sha": "patchsha" },
        "changed_files": ["src/lib.rs"],
        "verified_base": { "base": "origin/main", "sha": "base-sha" },
        "deterministic_gates": gates,
        "provenance": {
            "post_apply": true,
            "worktree_path": "/work/homeboy",
            "candidate": { "kind": "git", "fingerprint": { "sha256": "fingerprint-sha", "head": "abc123" } }
        }
    })
}

fn gate(status: &str) -> Value {
    json!([{ "id": "cargo-test", "status": status, "command": ["cargo", "test"] }])
}

#[test]
fn gate_environment_failure_retains_candidate_and_diagnostic() {
    for (step, code, error, setup) in [
        (
            "extension_materialization",
            "extension.not_found",
            "Extension 'wordpress' failed to load: The extension is not installed.",
            false,
        ),
        (
            "promotion.gate_setup",
            "dependency_step_failed",
            "composer install failed",
            true,
        ),
        (
            "environment",
            "gate.environment",
            "required environment variable missing",
            false,
        ),
    ] {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = store_with_run(&context, "environment-gate");
        let mut gate = json!({
            "id": "lint", "status": "unavailable", "command": ["homeboy", "review", "lint"],
            "lab_receipt": {
                "schema": "homeboy/lab-gate-disposition/v1", "executed": false,
                "stage": step, "error_code": code,
                "artifact_ref": "homeboy://run/lab-gate-1/artifact/result",
                "diagnostic": {"message": error, "details": {"step_id": step}}
            }
        });
        if setup {
            gate["setup"] = json!([{"status":"failed", "stderr":format!("{error}\nsecond line")}]);
        }
        let record = record_promotion_in_store(
            &store,
            "environment-gate",
            promotion(
                "environment-gate",
                "gate_environment_unavailable",
                json!([gate]),
            ),
        )
        .expect("record environment failure");
        let delivery = persisted_delivery(&record);
        let blocker = delivery.blocker.as_ref().expect("environment blocker");
        assert_eq!(
            serde_json::to_value(blocker.code).unwrap(),
            "gate_environment_unavailable"
        );
        assert_eq!(record.state(), RunExecutionState::CandidateRecoverable);
        let output = blocker.output.as_deref().expect("diagnostic excerpt");
        for expected in [
            "gate: lint",
            "command: homeboy review lint",
            step,
            error,
            "homeboy://run/lab-gate-1/artifact/result",
        ] {
            assert!(output.contains(expected), "missing {expected}: {output}");
        }
        assert!(!output.contains("second line"));
    }
}

fn published() -> Value {
    json!({
        "status": "review_ready",
        "path": "/work/homeboy",
        "base": "main",
        "head": "cook/fix",
        "pr_action": "created",
        "pr_number": 42,
        "pr_url": "https://github.com/Extra-Chill/homeboy/pull/42",
        "manual_finalization": false,
    })
}

fn persisted_delivery(record: &AgentTaskRunRecord) -> CookDelivery {
    record.cook_delivery().delivery().expect("delivery")
}

#[test]
fn the_record_is_the_only_stored_form_of_delivery() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let run_id = "run-cook-delivery-record";
    let lifecycle_store = store_with_run(&context, run_id);

    let mut record = record_promotion_in_store(
        &lifecycle_store,
        run_id,
        promotion(run_id, "applied", gate("succeeded")),
    )
    .expect("promotion recorded");
    assert_eq!(
        persisted_delivery(&record).state,
        CookDeliveryState::Verified
    );
    let revision = record.revision;
    for _ in 0..2 {
        record = record_cook_finalization_in_store(&lifecycle_store, run_id, published())
            .expect("finalization recorded");
    }
    // Recording the same receipt again commits nothing.
    assert_eq!(record.revision, revision + 1);

    let read = persisted_delivery(&record);
    assert_eq!(read.state, CookDeliveryState::Published);
    assert_eq!(
        recorded_finalization_receipt(record.cook_delivery()),
        Some(&published())
    );
    for key in [
        "cook_delivery",
        "latest_promotion",
        "promotions",
        "cook_finalization",
        "cook_recovery_source_checkpoint",
    ] {
        assert!(record.metadata().get(key).is_none(), "{key} is not written");
    }
}

/// A writer that read the record before a concurrent writer committed must
/// not overwrite that writer's receipt: its commit conflicts, and the retry
/// applies its receipt to the fresh record.
#[test]
fn concurrent_delivery_writers_do_not_lose_an_update() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let run_id = "run-cook-delivery-concurrent";
    let lifecycle_store = store_with_run(&context, run_id);
    let before = lifecycle_store.read_record(run_id).expect("record");

    let mut interleaved = false;
    let mut decisions = 0;
    let record = record_cook_delivery(&lifecycle_store, run_id, |_, draft, _| {
        decisions += 1;
        if !interleaved {
            interleaved = true;
            // A second writer commits after this one read the record.
            record_cook_finalization_in_store(&lifecycle_store, run_id, published())
                .expect("concurrent finalization recorded");
        }
        draft.artifacts.promotion = Some(promotion(run_id, "applied", gate("succeeded")));
        Some(CookDeliveryCommit::FollowDelivery)
    })
    .expect("promotion recorded");

    assert_eq!(
        decisions, 2,
        "the stale decision conflicted and was retried"
    );
    assert_eq!(record.revision, before.revision + 2);
    assert_eq!(
        recorded_finalization_receipt(record.cook_delivery()),
        Some(&published())
    );
    assert_eq!(
        recorded_promotion_report(record.cook_delivery())
            .unwrap()
            .expect("promotion")["status"],
        "applied"
    );
    assert_eq!(
        persisted_delivery(&record).state,
        CookDeliveryState::Published
    );

    // Real threads: every writer's receipt survives.
    let writers = ["a", "b", "c", "d"].map(|key| {
        let lifecycle_store = lifecycle_store.clone();
        std::thread::spawn(move || {
            record_cook_delivery(&lifecycle_store, run_id, |record, _, _| {
                record
                    .metadata_for_test()
                    .as_object_mut()
                    .unwrap()
                    .insert(format!("concurrent_receipt_{key}"), json!(key));
                Some(CookDeliveryCommit::FollowDelivery)
            })
            .expect("concurrent receipt recorded");
        })
    });
    for writer in writers {
        writer.join().expect("writer finished");
    }
    let record = lifecycle_store.read_record(run_id).expect("record");
    for key in ["a", "b", "c", "d"] {
        assert_eq!(record.metadata()[format!("concurrent_receipt_{key}")], key);
    }
    assert_eq!(
        persisted_delivery(&record).state,
        CookDeliveryState::Published
    );
}

/// A deferred gate leaves the run recoverable with an environment blocker;
/// a later executed gate replaces it with its verdict.
#[test]
fn a_deferred_then_executed_gate_never_stays_gate_environment_unavailable() {
    for (promoted, executed, state, blocker, run_state, cook_status) in [
        (
            "applied",
            "succeeded",
            CookDeliveryState::Verified,
            None,
            RunExecutionState::Succeeded,
            None,
        ),
        (
            "gate_failed",
            "failed",
            CookDeliveryState::Blocked,
            Some(CookDeliveryBlockerCode::Gate(GateVerdict::GateFailed)),
            RunExecutionState::CandidateRecoverable,
            Some(CookStatus::Gate(GateVerdict::GateFailed)),
        ),
    ] {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let run_id = "run-cook-delivery-deferred";
        let lifecycle_store = store_with_run(&context, run_id);
        lifecycle_store
            .transition_when(run_id, |current, _| {
                let mut prepared = current.clone();
                set_run_state(&mut prepared, RunExecutionState::Succeeded);
                Some(AgentTaskTransition::CommitRecord {
                    prepared: Box::new(prepared),
                })
            })
            .expect("provider succeeded");

        let deferred = record_promotion_in_store(
            &lifecycle_store,
            run_id,
            promotion(run_id, "gate_environment_unavailable", gate("deferred")),
        )
        .expect("deferred promotion recorded");
        let delivery = persisted_delivery(&deferred);
        assert_eq!(
            delivery.blocker_code(),
            Some(CookDeliveryBlockerCode::Gate(
                GateVerdict::GateEnvironmentUnavailable
            ))
        );
        assert_eq!(
            json!(deferred.cook_delivery())["delivery"]["blocker"]["code"],
            "gate_environment_unavailable"
        );
        assert_eq!(deferred.state(), RunExecutionState::CandidateRecoverable);
        // The Cook loop recorded its deferred result.
        lifecycle_store
            .rewrite_record_for_test(run_id, |record| {
                record.cook_progress_for_test().phase = "terminal".into();
            })
            .expect("cook progress recorded");
        record_cook_terminal_result_with_reason_in_store(
            &lifecycle_store,
            run_id,
            CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
            1,
            None,
        )
        .expect("cook result recorded");

        let verified = record_promotion_in_store(
            &lifecycle_store,
            run_id,
            promotion(run_id, promoted, gate(executed)),
        )
        .expect("executed promotion recorded");
        let delivery = persisted_delivery(&verified);
        assert_eq!(delivery.state, state, "{executed}");
        assert_eq!(delivery.blocker_code(), blocker, "{executed}");
        assert_eq!(verified.state(), run_state, "{executed}");
        assert_eq!(delivery.lifecycle().cook_status, cook_status, "{executed}");
        let outcome = verified
            .cook_delivery()
            .outcome()
            .cloned()
            .and_then(|outcome| outcome.status);
        assert_eq!(outcome, cook_status, "{executed}");
    }
}

/// A no-patch gate failure is written with its one canonical spelling and
/// leaves the run recoverable.
#[test]
fn a_no_change_gate_failure_is_recoverable_and_canonically_spelled() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let run_id = "run-cook-delivery-no-change-gate";
    let lifecycle_store = store_with_run(&context, run_id);
    let record = record_promotion_in_store(
        &lifecycle_store,
        run_id,
        promotion(run_id, "no_changes_gate_failed", gate("failed")),
    )
    .expect("promotion recorded");

    let delivery = persisted_delivery(&record);
    assert_eq!(
        delivery.blocker_code(),
        Some(CookDeliveryBlockerCode::Gate(GateVerdict::GateFailed))
    );
    assert_eq!(
        delivery
            .lifecycle()
            .cook_status
            .as_ref()
            .map(CookStatus::as_str),
        Some("no_changes_gate_failed")
    );
    assert_eq!(record.state(), RunExecutionState::CandidateRecoverable);
}

/// One recoverable run state (#15718): a run whose only task ends
/// candidate-recoverable derives `CandidateRecoverable`, Cook delivery's
/// verdict leaves it there, and the candidate stays eligible for recovery in
/// both readings.
#[test]
fn a_candidate_recoverable_run_reads_the_same_before_and_after_delivery() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let run_id = "run-cook-delivery-one-recoverable-state";
    let lifecycle_store = store_with_run(&context, run_id);
    let plan = test_plan();
    let mut aggregate = succeeded_aggregate(&plan);
    aggregate.totals.succeeded = 0;
    aggregate.totals.candidate_recoverable = 1;
    aggregate.outcomes[0].status = crate::agent_task::AgentTaskOutcomeStatus::CandidateRecoverable;
    aggregate.events[0].state = ControlPlaneState::CandidateRecoverable;
    let recover_eligibility = |record: &AgentTaskRunRecord| {
        crate::agent_task_lifecycle::CookRunState::of(record).allows_regate()
    };

    let before = record_run_aggregate_in_store(&lifecycle_store, run_id, &plan, &aggregate)
        .expect("aggregate recorded");
    assert_eq!(aggregate.status(), RunExecutionState::CandidateRecoverable);
    assert_eq!(before.state(), RunExecutionState::CandidateRecoverable);
    assert!(recover_eligibility(&before));

    let after = record_promotion_in_store(
        &lifecycle_store,
        run_id,
        promotion(run_id, "gate_failed", gate("failed")),
    )
    .expect("delivery verdict recorded");
    assert_eq!(
        persisted_delivery(&after).lifecycle().run_state,
        Some(RunExecutionState::CandidateRecoverable)
    );
    assert_eq!(after.state(), RunExecutionState::CandidateRecoverable);
    assert_eq!(
        lifecycle_store.read_record(run_id).expect("reread").state(),
        RunExecutionState::CandidateRecoverable
    );
    assert!(recover_eligibility(&after));
}

/// #19681: a Cook's status label is stored once, on its outcome. Every path
/// that settles a Cook reports the same label it reported when the label had
/// four sources: delivery, the recorded outcome, pre-execution failure
/// evidence and the phase.
#[test]
fn every_cook_outcome_path_reports_one_status_label() {
    type Step = fn(&AgentTaskLifecycleStore, &str);
    fn promote(
        status: &'static str,
        gate_status: &'static str,
    ) -> impl Fn(&AgentTaskLifecycleStore, &str) {
        move |store, run_id| {
            record_promotion_in_store(store, run_id, promotion(run_id, status, gate(gate_status)))
                .expect("promotion recorded");
        }
    }
    fn settle(store: &AgentTaskLifecycleStore, run_id: &str, status: CookStatus, exit_code: i32) {
        record_cook_terminal_result_with_reason_in_store(store, run_id, status, exit_code, None)
            .expect("Cook result recorded");
    }
    let provider_succeeded: Step = |store, run_id| {
        store
            .transition_when(run_id, |current, _| {
                let mut prepared = current.clone();
                set_run_state(&mut prepared, RunExecutionState::Succeeded);
                Some(AgentTaskTransition::CommitRecord {
                    prepared: Box::new(prepared),
                })
            })
            .expect("provider succeeded");
    };
    let verified: Step = |store, run_id| promote("applied", "succeeded")(store, run_id);
    let gate_failed: Step = |store, run_id| promote("gate_failed", "failed")(store, run_id);
    let deferred: Step =
        |store, run_id| promote("gate_environment_unavailable", "deferred")(store, run_id);
    let published: Step = |store, run_id| {
        record_cook_finalization_in_store(store, run_id, published()).expect("published");
    };
    let pre_execution_failure: Step = |store, run_id| {
        record_pre_execution_failure_in_store(
            store,
            run_id,
            &test_plan(),
            "worktree_provider",
            &Error::validation_invalid_argument("worktree", "worktree unavailable", None, None),
        )
        .expect("pre-execution failure recorded");
    };
    let settled_review_ready: Step =
        |store, run_id| settle(store, run_id, CookStatus::ReviewReady, 0);
    let settled_recoverable: Step =
        |store, run_id| settle(store, run_id, CookStatus::CandidateRecoverable, 1);
    let settled_pre_execution: Step =
        |store, run_id| settle(store, run_id, CookStatus::PreExecutionFailure, 1);
    let settled_deferred: Step = |store, run_id| {
        settle(
            store,
            run_id,
            CookStatus::Gate(GateVerdict::GateEnvironmentUnavailable),
            1,
        )
    };
    let cases: [(&str, &[Step], &str); 7] = [
        (
            "success",
            &[
                provider_succeeded,
                verified,
                published,
                settled_review_ready,
            ],
            "review_ready",
        ),
        (
            "gate failure before the Cook settles",
            &[provider_succeeded, gate_failed],
            "gate_failed",
        ),
        (
            "gate failure",
            &[provider_succeeded, gate_failed, settled_recoverable],
            "gate_failed",
        ),
        (
            "pre-execution failure before the Cook settles",
            &[pre_execution_failure],
            "pre_execution_failure",
        ),
        (
            "pre-execution failure",
            &[pre_execution_failure, settled_pre_execution],
            "pre_execution_failure",
        ),
        (
            "deferred delivery",
            &[provider_succeeded, deferred, settled_deferred],
            "gate_environment_unavailable",
        ),
        (
            "superseded deferral",
            &[provider_succeeded, deferred, settled_deferred, verified],
            "succeeded",
        ),
    ];
    for (name, steps, label) in cases {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let run_id = "run-cook-status-label";
        let store = store_with_run(&context, run_id);
        for step in steps {
            step(&store, run_id);
        }
        let record = store.read_record(run_id).expect("record");
        assert_eq!(
            crate::agent_task_lifecycle::CookRunState::of(&record)
                .status
                .as_str(),
            label,
            "{name}"
        );
    }
}

/// Runs stored before the typed `cook_delivery` field keep what they delivered.
#[test]
fn runs_recorded_before_typed_delivery_keep_it() {
    use crate::agent_task_service::{PartialDelivery, RecoveryReviewForm};
    use rusqlite::{params, Connection};

    const KEYS: [&str; 4] = [
        "cook_delivery",
        "partial_delivery",
        "publication_identity",
        "recovery_review_form",
    ];

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let runs = [
        ("published", RunExecutionState::Succeeded),
        ("running", RunExecutionState::Running),
        ("inherited-failure", RunExecutionState::Succeeded),
        ("unknown-schema", RunExecutionState::Succeeded),
        ("unreadable-receipt", RunExecutionState::Succeeded),
        ("plain", RunExecutionState::Succeeded),
    ];
    let partial = PartialDelivery {
        remaining_scope: "six files".into(),
        source: "https://github.com/o/r/issues/1".into(),
        follow_up_url: Some("https://github.com/o/r/issues/2".into()),
    };
    let form: RecoveryReviewForm = serde_json::from_value(json!({
        "submission": {
            "form": {"summary": "fixed", "optional": null},
            "tool": "pi", "model": "model", "operator": "chubes",
        },
        "provenance": {"source": "operator"},
    }))
    .expect("review form");
    for (id, state) in runs {
        store
            .submit_plan_with_runtime_admission(&test_plan(), id, |_| Ok(json!({})))
            .expect("submitted");
        if id != "plain" {
            // Large enough that the store keeps the report out of the row.
            let mut report = promotion(id, "applied", gate("succeeded"));
            report["changed_files"] = (0..2_000)
                .map(|index| json!(format!("crates/large/src/module_{index:04}.rs")))
                .collect();
            record_promotion_in_store(&store, id, report).expect("promotion");
            record_cook_finalization_in_store(&store, id, published()).expect("finalization");
            store.record_partial_delivery(id, &partial).expect("scope");
            store
                .record_publication_identity(id, "octocat")
                .expect("identity");
            store.record_recovery_review_form(id, &form).expect("form");
        }
        store
            .rewrite_record_for_test(id, |record| {
                record.set_state_for_test(state);
                record.updated_at = Some("2020-01-01T00:00:00Z".to_string());
            })
            .expect("state");
    }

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
    let delivered = |id: &str| {
        store
            .read_record(id)
            .expect("record")
            .cook_delivery()
            .clone()
    };
    let before = delivered("published");
    assert!(before.delivery().expect("delivery").published());

    // Rewrite each run the way builds before the typed field stored it.
    for (id, _) in &runs[..5] {
        let mut document = raw(id);
        let run = &mut document["agent_task_run"];
        let mut delivery = run
            .as_object_mut()
            .expect("run")
            .remove("cook_delivery")
            .expect("typed delivery");
        assert!(delivery["artifacts"]["promotion"]["metadata_payload"].is_object());
        for key in &KEYS[1..] {
            run["metadata"][key] = delivery.as_object_mut().unwrap().remove(*key).unwrap();
        }
        delivery["schema"] = json!("homeboy/cook-delivery/v2");
        match *id {
            "inherited-failure" => {
                delivery["delivery"]["gates"][0]["state"] = json!("accepted_inherited_failure");
                delivery["delivery"]["blocker"] =
                    json!({"code": "gate_baseline_red", "message": "red", "evidence": "/x"});
            }
            "unknown-schema" => delivery["schema"] = json!("homeboy/cook-delivery/v1"),
            "unreadable-receipt" => run["metadata"]["partial_delivery"]["source"] = json!(7),
            _ => {}
        }
        run["metadata"]["cook_delivery"] = delivery;
        write(id, &document);
    }
    let running_before = raw("running");
    let plain_before = raw("plain");
    db.pragma_update(None, "user_version", 7)
        .expect("data version");

    assert_eq!(delivered("published"), before);
    // Retired values read as the gate failure they were.
    let inherited = delivered("inherited-failure").delivery().expect("delivery");
    assert!(inherited.published());
    assert_eq!(
        inherited.gates[0].state,
        crate::agent_task_gate::AgentTaskGateStatus::Failed
    );
    assert_eq!(
        json!(inherited.blocker.expect("blocker").code),
        "gate_failed"
    );
    let running = delivered("running");
    assert_eq!(running.partial_delivery.as_ref(), Some(&partial));
    assert!(running.delivery().expect("delivery").published());
    assert_eq!(raw("plain"), plain_before);
    let keys = |id: &str| {
        let document = raw(id);
        let metadata = &document["agent_task_run"]["metadata"];
        KEYS.into_iter()
            .filter(|key| metadata.get(key).is_some())
            .collect::<Vec<_>>()
    };
    assert!(keys("published").is_empty());
    // An older process may still read the keys of a run in flight.
    assert_eq!(keys("running"), KEYS);
    load_plan_for_execution_in_store(&store, "running").expect("the run continues");
    // Delivery that cannot be read stays put and is refused, never guessed.
    for id in ["unknown-schema", "unreadable-receipt"] {
        assert_eq!(keys(id), KEYS, "{id}");
        assert!(!store.read_record(id).expect("record").has_cook_delivery());
        let error = load_plan_for_execution_in_store(&store, id).unwrap_err();
        assert!(error.message.contains("`cook_delivery`"), "{error:?}");
    }

    let writes = || -> i64 {
        db.pragma_query_value(None, "data_version", |row| row.get(0))
            .expect("data version")
    };
    let repaired = writes();
    store.open_observation_initialized().expect("second open");
    assert_eq!(writes(), repaired, "a second open must not write");

    // An older process commits a run it read before the repair, then one it
    // read after, without the field it does not know.
    write("running", &running_before);
    assert_eq!(delivered("running"), running);
    let mut published = raw("published");
    published["agent_task_run"]
        .as_object_mut()
        .expect("run")
        .remove("cook_delivery");
    write("published", &published);
    assert_eq!(delivered("published"), before);

    // The old keys an older process changes are its own step.
    let mut stepped = raw("running");
    let run = &mut stepped["agent_task_run"];
    run.as_object_mut().expect("run").remove("cook_delivery");
    run["metadata"]["publication_identity"] = json!("hubot");
    write("running", &stepped);
    let stepped = delivered("running");
    assert_eq!(stepped.publication_identity.as_deref(), Some("hubot"));
    assert!(stepped.same_delivery(&running));
}
