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

const COOK_ROOT: &str = "agent-task-detached-cook";
const COOK_ATTEMPT: &str = "agent-task-detached-cook-attempt-1";

fn detached_cook_with_recoverable_candidate() -> AgentTaskLifecycleStore {
    let store = AgentTaskLifecycleStore::from_environment().unwrap();
    store
        .submit_plan_with_runtime_admission(&test_plan(), COOK_ATTEMPT, |_| Ok(json!({})))
        .unwrap();
    record_detached_cook_handoff_parent_in_store(&store, COOK_ROOT).unwrap();
    store
        .record_cook_attempt(COOK_ROOT, 1, COOK_ATTEMPT)
        .unwrap();
    record_cook_terminal_result_with_reason_in_store(
        &store,
        COOK_ATTEMPT,
        CookStatus::CandidateRecoverable,
        1,
        Some("candidate retained"),
    )
    .unwrap();
    assert_eq!(
        store.read_record(COOK_ROOT).unwrap().state(),
        RunExecutionState::CandidateRecoverable
    );
    store
}

fn assert_cook_root_outcome(
    store: &AgentTaskLifecycleStore,
    state: RunExecutionState,
    status: CookStatus,
    row_status: &str,
    reason: Option<&str>,
) {
    let root = store.read_record(COOK_ROOT).unwrap();
    assert_eq!(root.state(), state);
    let outcome = root.cook_delivery().outcome().unwrap();
    assert_eq!(outcome.status, Some(status));
    assert_eq!(outcome.exit_code, Some(i32::from(row_status != "pass")));
    assert_eq!(outcome.stop_reason.as_deref(), reason);
    let row = store
        .open_observation_readonly()
        .unwrap()
        .get_run(COOK_ROOT)
        .unwrap()
        .unwrap();
    assert_eq!(row.status.as_str(), row_status);
}

#[test]
fn recoverable_candidate_that_publishes_settles_its_cook_as_passed() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = detached_cook_with_recoverable_candidate();
        for (status, gates) in [
            ("verification_pending", json!([])),
            ("applied", gate("succeeded")),
        ] {
            record_promotion_in_store(&store, COOK_ATTEMPT, promotion(COOK_ATTEMPT, status, gates))
                .unwrap();
            let root = store.read_record(COOK_ROOT).unwrap();
            assert!(!root.state().is_terminal());
            assert!(root.lifecycle.execution.finished_at.is_none());
        }
        record_cook_finalization_in_store(&store, COOK_ATTEMPT, published()).unwrap();
        assert_cook_root_outcome(
            &store,
            RunExecutionState::Succeeded,
            CookStatus::ReviewReady,
            "pass",
            None,
        );
    });
}

#[test]
fn recoverable_candidate_whose_gate_fails_settles_its_cook_as_failed() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = detached_cook_with_recoverable_candidate();
        let failed = record_promotion_in_store(
            &store,
            COOK_ATTEMPT,
            promotion(COOK_ATTEMPT, "gate_failed", gate("failed")),
        )
        .unwrap();
        let reason = persisted_delivery(&failed).blocker.unwrap().message;
        assert_cook_root_outcome(
            &store,
            RunExecutionState::Failed,
            CookStatus::Gate(GateVerdict::GateFailed),
            "fail",
            Some(&reason),
        );
        assert_eq!(failed.state(), RunExecutionState::CandidateRecoverable);
    });
}

#[test]
fn reconciliation_settles_an_old_cook_with_a_published_attempt_without_side_effects() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = detached_cook_with_recoverable_candidate();
        let stale_root = store.read_record(COOK_ROOT).unwrap();
        let published_attempt =
            record_cook_finalization_in_store(&store, COOK_ATTEMPT, published()).unwrap();
        // Model a publication receipt written before roots followed delivery.
        store
            .rewrite_record_for_test(COOK_ROOT, |root| {
                set_run_state(root, stale_root.state());
                *root.cook_delivery_for_test() = stale_root.cook_delivery().clone();
            })
            .unwrap();
        crate::agent_task_service::reconcile_run_in_store(&store, COOK_ROOT, true).unwrap();
        assert_eq!(
            store.read_record(COOK_ROOT).unwrap().state(),
            stale_root.state()
        );
        for _ in 0..2 {
            crate::agent_task_service::reconcile_run_in_store(&store, COOK_ROOT, false).unwrap();
            assert_cook_root_outcome(
                &store,
                RunExecutionState::Succeeded,
                CookStatus::ReviewReady,
                "pass",
                None,
            );
            assert_eq!(
                store.read_record(COOK_ATTEMPT).unwrap().revision,
                published_attempt.revision
            );
        }
    });
}

#[test]
fn unpromoted_recoverable_candidate_stays_recoverable() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = detached_cook_with_recoverable_candidate();
        crate::agent_task_service::reconcile_run_in_store(&store, COOK_ROOT, false).unwrap();
        assert_cook_root_outcome(
            &store,
            RunExecutionState::CandidateRecoverable,
            CookStatus::CandidateRecoverable,
            "fail",
            Some("candidate retained"),
        );
        let attempt = store.read_record(COOK_ATTEMPT).unwrap();
        assert!(CookRunState::of(&attempt).allows_regate());
    });
}

fn begin_recoverable_candidate_promotion(store: &AgentTaskLifecycleStore) -> AgentTaskRunRecord {
    let attempt = record_promotion_in_store(
        store,
        COOK_ATTEMPT,
        promotion(COOK_ATTEMPT, "verification_pending", json!([])),
    )
    .unwrap();
    assert!(persisted_delivery(&attempt).is_pending());
    assert_eq!(
        store.read_record(COOK_ROOT).unwrap().state(),
        RunExecutionState::Queued
    );
    attempt
}

#[test]
fn a_cook_whose_promotion_process_died_returns_to_recoverable() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = detached_cook_with_recoverable_candidate();
        let recipes = crate::agent_task_service::CookRecipeStore::for_lifecycle_store(&store);
        let driver = recipes.try_acquire_cook_driver(COOK_ROOT).unwrap().unwrap();
        let attempt = begin_recoverable_candidate_promotion(&store);
        drop(driver);

        crate::agent_task_service::reconcile_stale_active_runs(false).unwrap();

        assert_cook_root_outcome(
            &store,
            RunExecutionState::CandidateRecoverable,
            CookStatus::CandidateRecoverable,
            "fail",
            Some("candidate retained"),
        );
        let current = store.read_record(COOK_ATTEMPT).unwrap();
        assert_eq!(current.revision, attempt.revision);
        assert!(CookRunState::of(&current).allows_regate());
    });
}

#[test]
fn a_sweep_leaves_a_cook_alone_while_its_promotion_runs() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = detached_cook_with_recoverable_candidate();
        let recipes = crate::agent_task_service::CookRecipeStore::for_lifecycle_store(&store);
        let _driver = recipes.try_acquire_cook_driver(COOK_ROOT).unwrap().unwrap();
        let attempt = begin_recoverable_candidate_promotion(&store);
        let promoting = store.read_record(COOK_ROOT).unwrap();

        crate::agent_task_service::reconcile_stale_active_runs(false).unwrap();
        assert_eq!(
            store.read_record(COOK_ATTEMPT).unwrap().revision,
            attempt.revision
        );
        assert_eq!(
            store.read_record(COOK_ROOT).unwrap().revision,
            promoting.revision
        );

        crate::agent_task_service::reconcile_run_in_store(&store, COOK_ROOT, false).unwrap();
        let root = store.read_record(COOK_ROOT).unwrap();
        assert!(!root.state().is_terminal());
        assert_eq!(root.revision, promoting.revision);
    });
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
