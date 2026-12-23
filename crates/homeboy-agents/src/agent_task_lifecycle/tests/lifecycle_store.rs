use homeboy_lifecycle_contract::RunExecutionState;
use std::sync::{Arc, Barrier};

use super::{succeeded_aggregate, test_plan};
use crate::agent_task_lifecycle::{
    ActiveCookWorkspaceOwner, AgentTaskLabHandoff, AgentTaskLabHandoffState,
    AgentTaskLifecycleStore, AgentTaskRunRecord, CallerWorkspace,
};
use homeboy_core::run_lifecycle_record::RunLifecycleRecord;
use serde_json::{json, Value};

fn record(store: &AgentTaskLifecycleStore, run_id: &str, marker: &str) -> AgentTaskRunRecord {
    let plan = test_plan();
    {
        let mut record = AgentTaskRunRecord::new_queued(
            run_id.to_string(),
            plan.plan_id,
            store.controller_plan_path(run_id).display().to_string(),
            "2026-08-13T00:00:00Z".to_string(),
        );
        record.lifecycle = RunLifecycleRecord::with_execution_state(RunExecutionState::Queued);
        record.metadata = json!({ "store_marker": marker });
        record.set_state_for_test(RunExecutionState::Queued);
        record
    }
}

/// The metadata cap can move any large value of a row to the payload store,
/// such as a gate log inside the typed Cook baseline. Every reader follows it.
#[test]
fn list_readers_decode_a_record_with_a_referenced_typed_field() {
    use rusqlite::{params, Connection};
    use sha2::{Digest, Sha256};

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let roots = context.path_roots();
    let store = AgentTaskLifecycleStore::new(roots.clone());
    let mut attempt = record(&store, "attempt", "referenced field");
    attempt.set_state_for_test(RunExecutionState::Running);
    store.write_record(&attempt).unwrap();

    // `plan_path` stands in for any typed string field.
    let payload = json!(attempt.plan_path).to_string();
    let digest = format!("{:x}", Sha256::digest(payload.as_bytes()));
    let payload_dir = roots.artifacts().join("metadata-payloads");
    std::fs::create_dir_all(&payload_dir).unwrap();
    std::fs::write(payload_dir.join(&digest), &payload).unwrap();
    let db = Connection::open(store.observation_db_path()).unwrap();
    db.execute(
        "UPDATE runs SET mission_id = 'cook', metadata_json = json_set(metadata_json, '$.agent_task_run.plan_path', json(?1)) WHERE id = 'attempt'",
        params![json!({"metadata_payload": {"sha256": digest, "bytes": payload.len()}}).to_string()],
    )
    .unwrap();

    let expected = attempt.plan_path.as_str();
    let (mission, _, _) = store.read_mission_record_page("cook", None, 10).unwrap();
    assert_eq!(mission[0].plan_path, expected);
    let (page, _, _) = store.read_record_page(None, 10).unwrap();
    assert_eq!(page[0].plan_path, expected);
    assert_eq!(
        store.read_cook_status_record("attempt").unwrap().plan_path,
        expected
    );
    let (listed, health) = store.read_records_with_health_bounded(10).unwrap();
    assert_eq!((listed.len(), health.malformed), (1, 0));

    // A reference whose payload is gone stays a malformed row, not a failed scan.
    std::fs::remove_file(payload_dir.join(&digest)).unwrap();
    db.execute(
        "UPDATE runs SET metadata_json = json_set(metadata_json, '$.agent_task_run.plan_path', json(?1)) WHERE id = 'attempt'",
        [json!({"metadata_payload": {"sha256": "0".repeat(64), "bytes": 1}}).to_string()],
    )
    .unwrap();
    let (listed, health) = store.read_records_with_health_bounded(10).unwrap();
    assert_eq!((listed.len(), health.malformed), (0, 1));
}

#[test]
fn status_repairs_legacy_cook_schedulers_before_strict_decode() {
    use crate::agent_task_lifecycle::{status_in_store, CookContinuationScheduler, RunOwnerRole};
    use homeboy_core::observation::ObservationStore;
    use rusqlite::{params, Connection};
    use sha2::{Digest, Sha256};

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let roots = context.path_roots();
    let store = AgentTaskLifecycleStore::new(roots.clone());
    store.open_observation_initialized().unwrap();
    let db = Connection::open(store.observation_db_path()).unwrap();
    let cases = [
        "queued",
        "running",
        "succeeded",
        "failed",
        "cancelled",
        "missing",
        "externalized",
        "current",
    ];
    for status in cases {
        let mut attempt = record(&store, status, "preserve candidate evidence");
        attempt.set_state_for_test(RunExecutionState::CandidateRecoverable);
        store.write_record(&attempt).unwrap();
        let job_id = uuid::Uuid::new_v4().to_string();
        if !matches!(status, "missing" | "externalized" | "current") {
            db.execute(
                "INSERT INTO daemon_jobs VALUES (?1, ?2, ?3, 0, 0, '{}')",
                params![job_id, status, matches!(status, "queued" | "running")],
            )
            .unwrap();
        }
        let scheduler = if status == "current" {
            json!({"status": "awaiting_artifact_projection", "reason": "pending upload"})
        } else {
            json!({"status": "scheduled", "job_id": job_id})
        };
        let continuation = json!({
            "work": {"cook_id": "cook", "state": "pending", "generation": 7, "retries": 2},
            "scheduler": scheduler,
        });
        db.execute(
            r#"UPDATE runs SET metadata_json = json_set(metadata_json,
                '$.agent_task_run.cook_continuation', json(?1),
                '$.agent_task_run.run_owners', json('[{"role":"runner","pid":42}]')) WHERE id = ?2"#,
            params![continuation.to_string(), status],
        ).unwrap();
    }
    // The metadata cap can move the enclosing record out of SQLite. Seed
    // the same content-addressed shape so the scan cannot rely on inline JSON.
    let raw = ObservationStore::open_readonly_in_roots(&roots).unwrap();
    let payload =
        raw.get_run("externalized").unwrap().unwrap().metadata_json["agent_task_run"].to_string();
    let digest = format!("{:x}", Sha256::digest(payload.as_bytes()));
    let payload_dir = roots.artifacts().join("metadata-payloads");
    std::fs::create_dir_all(&payload_dir).unwrap();
    std::fs::write(payload_dir.join(&digest), &payload).unwrap();
    db.execute(
        "UPDATE runs SET metadata_json = json_set(metadata_json, '$.agent_task_run', json(?1)) WHERE id = 'externalized'",
        [json!({"metadata_payload": {"sha256": digest, "bytes": payload.len()}}).to_string()],
    ).unwrap();
    db.pragma_update(None, "user_version", 0).unwrap();
    let legacy = raw.get_run("missing").unwrap().unwrap();
    assert!(serde_json::from_value::<AgentTaskRunRecord>(
        legacy.metadata_json["agent_task_run"].clone()
    )
    .is_err());
    let current = raw.get_run("current").unwrap().unwrap();

    for status in cases {
        let attempt = status_in_store(&store, status).unwrap();
        assert_eq!(attempt.state(), RunExecutionState::CandidateRecoverable);
        assert_eq!(
            attempt.metadata["store_marker"],
            "preserve candidate evidence"
        );
        let work = attempt.cook_continuation_work().unwrap();
        assert_eq!((work.generation, work.retries), (7, 2));
        assert_eq!(
            attempt.run_owner(RunOwnerRole::Runner).unwrap().pid(),
            Some(42)
        );
        let owner = attempt.daemon_run_owner(RunOwnerRole::ContinuationScheduler);
        assert_eq!(owner.is_some(), matches!(status, "queued" | "running"));
        if let Some(owner) = owner {
            let job_id: String = db
                .query_row(
                    "SELECT job_id FROM daemon_jobs WHERE status = ?1",
                    [status],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(owner.job_id, job_id);
        }
        match (status, &attempt.cook_continuation().unwrap().scheduler) {
            ("failed", Some(CookContinuationScheduler::Failed { message, .. })) => {
                assert!(message.contains("scheduler job"));
            }
            ("current", Some(CookContinuationScheduler::AwaitingArtifactProjection { .. })) => {}
            (status, None) if !matches!(status, "failed" | "current") => {}
            (_, scheduler) => panic!("unexpected scheduler for {status}: {scheduler:?}"),
        }
    }
    assert_eq!(raw.get_run("current").unwrap().unwrap(), current);
    let migrated = raw.get_run("queued").unwrap().unwrap();
    // Reopening after the job finishes must not run the repair again or
    // remove custody now owned by the normal lifecycle.
    db.execute(
        "UPDATE daemon_jobs SET status = 'succeeded' WHERE status = 'queued'",
        [],
    )
    .unwrap();
    assert!(store.open_observation_readonly().unwrap().is_readonly());
    assert_eq!(raw.get_run("queued").unwrap().unwrap(), migrated);
}

#[test]
fn runner_job_terminal_and_other_legacy_run_payloads_migrate_once() {
    use crate::orchestration::{LifecycleStoreLookup, OrchestrationService};
    use homeboy_control_plane_contract::RunId;
    use homeboy_core::api_jobs::{JobEvent, JobEventKind, RunnerJobTerminal};
    use rusqlite::{params, Connection};
    use serde_json::Value;

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let db_path = store.observation_db_path();
    for id in ["runner", "evidence", "receipt", "current"] {
        let mut attempt = record(&store, id, id);
        attempt.set_state_for_test(if id == "runner" {
            RunExecutionState::Failed
        } else {
            RunExecutionState::Succeeded
        });
        store.write_record(&attempt).unwrap();
    }
    let db = Connection::open(db_path).unwrap();
    // Put legacy records on both sides of a batch boundary.
    db.execute_batch(
        "WITH RECURSIVE pages(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM pages WHERE n<32)
         INSERT INTO runs(id, kind, started_at, status)
         SELECT 'filler-' || n, 'test', '2026-08-13', 'pass' FROM pages",
    )
    .unwrap();
    let raw = |id: &str| -> String {
        db.query_row(
            "SELECT metadata_json FROM runs WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    };
    let seed = |id: &str, path: &str, payload: Value| {
        db.execute(
            "UPDATE runs SET metadata_json = json_set(metadata_json, ?1, json(?2)) WHERE id = ?3",
            params![path, payload.to_string(), id],
        )
        .unwrap();
    };
    let job_id = uuid::Uuid::new_v4();
    let mut events = (0..120)
        .map(|sequence| JobEvent {
            sequence,
            job_id,
            kind: JobEventKind::Progress,
            timestamp_ms: sequence,
            message: None,
            data: Some(json!({"command": "runner --workspace /fixture ".repeat(32)})),
        })
        .collect::<Vec<_>>();
    events.push(JobEvent {
        sequence: 120,
        job_id,
        kind: JobEventKind::Result,
        timestamp_ms: 120,
        message: None,
        data: Some(
            json!({"exit_code": 1, "status": "failed", "stdout": "output\n".repeat(12_000)}),
        ),
    });
    events.push(JobEvent {
        sequence: 121, job_id, kind: JobEventKind::Error, timestamp_ms: 121, message: None,
        data: Some(json!({"error": "Runner command failed", "error_details": {"exit_code": 1, "stderr": "missing checkout"}})),
    });
    seed(
        "runner",
        "$.agent_task_run.metadata.runner_job_events",
        json!(events),
    );

    let mut aggregate = succeeded_aggregate(&test_plan());
    let preview = json!({"format": "text", "text": "line of gate output\n".repeat(1024)});
    aggregate.outcomes[0].metadata["runner_evidence_projection"] = json!({
        "digest": {"kind": "stdout", "bytes_read": 16_384, "truncated": true, "content": preview}
    });
    seed("evidence", "$.agent_task_aggregate", json!(aggregate));

    let proof = json!({"gates": [
        {"id": "lint", "evidence": {"stdout": "lint diagnostic\n".repeat(1024)}},
        {"id": "test", "evidence": {"stdout": "test progress\n".repeat(1024)}}
    ]});
    let receipt = json!({
        "schema": crate::agent_task_finalization::AGENT_TASK_PR_FINALIZATION_SCHEMA,
        "status": "review_ready", "proof": proof,
        "normalized_gate_results": proof["gates"],
        "publication_intent": {"action": "create", "proof": proof},
        "publication_proof": {"status": "review_ready", "proof": proof}
    });
    seed(
        "receipt",
        "$.agent_task_run.metadata.cook_delivery",
        json!({"schema": "homeboy/cook-delivery/v2", "artifacts": {"finalization": receipt}}),
    );

    let ids = ["runner", "evidence", "receipt", "current"];
    let before = ids.map(raw);
    db.pragma_update(None, "user_version", 3).unwrap();

    // A normal status open applies pending data repairs before decoding.
    let runner = crate::agent_task_lifecycle::status_in_store(&store, "runner").unwrap();
    let after = ids.map(raw);
    for (before, after) in before[..3].iter().zip(&after[..3]) {
        assert!(after.len() < before.len() / 2);
    }
    assert_eq!(after[3], before[3]);
    assert_eq!(
        runner.runner_job_terminal(),
        Some(&RunnerJobTerminal::compact_from_events(&events))
    );
    assert!(runner.metadata.get("runner_job_events").is_none());
    let blocker = crate::orchestration::runner_job_failure_blocker(&runner).unwrap();
    assert_eq!(
        blocker.message,
        "Runner command failed (exit 1): missing checkout"
    );

    let stored = store.read_aggregate("evidence").unwrap();
    assert!(
        stored.outcomes[0].metadata["runner_evidence_projection"]["digest"]["content"]
            ["metadata_payload"]
            .is_object()
    );
    let service = OrchestrationService::new(LifecycleStoreLookup::new(store.clone()));
    let review = |id| {
        service
            .review(&RunId::new(id).unwrap(), &Default::default())
            .unwrap()
    };
    assert_eq!(
        review("evidence").evidence["aggregate"]["outcomes"][0]["metadata"]
            ["runner_evidence_projection"]["digest"]["content"],
        preview
    );
    let record = store.read_record("receipt").unwrap();
    let stored = record
        .cook_delivery()
        .artifacts()
        .finalization
        .as_ref()
        .unwrap();
    assert!(stored.get("normalized_gate_results").is_none());
    assert!(stored["publication_intent"].get("proof").is_none());
    assert!(stored["publication_proof"].get("proof").is_none());
    assert_eq!(
        review("receipt").evidence["record"]["cook_delivery"]["artifacts"]["finalization"],
        receipt
    );

    db.execute_batch(
        "CREATE TRIGGER reject_migration_update BEFORE UPDATE ON runs
         BEGIN SELECT RAISE(ABORT, 'migration rewrote a current row'); END;",
    )
    .unwrap();
    assert!(store.open_observation_readonly().unwrap().is_readonly());
    // Even if interrupted before marking completion, re-scanning is a no-op.
    db.pragma_update(None, "user_version", 3).unwrap();
    assert!(store.open_observation_readonly().unwrap().is_readonly());
    assert_eq!(ids.map(raw), after);
}

#[test]
fn annotations_use_the_current_revision_and_only_commit_when_requested() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    for (run_id, nested, write) in [
        ("direct-write", false, true),
        ("direct-skip", false, false),
        ("nested-write", true, true),
        ("nested-skip", true, false),
    ] {
        store
            .write_record(&record(&store, run_id, "initial"))
            .unwrap();
        let stale = store.read_record(run_id).unwrap();
        let current = store
            .mutate_record(run_id, |record| {
                record.metadata["store_marker"] = json!("concurrent");
                true
            })
            .unwrap()
            .unwrap();
        let annotate = || {
            store.mutate_record(run_id, |record| {
                assert!(record.revision > stale.revision);
                assert_eq!(record.metadata["store_marker"], "concurrent");
                record.metadata["annotation"] = json!(run_id);
                write
            })
        };
        let committed = if nested {
            store.with_store_lock(annotate)
        } else {
            annotate()
        }
        .unwrap();
        let stored = store.read_record(run_id).unwrap();
        if write {
            assert_eq!(committed.unwrap(), stored);
            assert_eq!(stored.metadata["annotation"], run_id);
            assert_eq!(stored.revision, current.revision + 1);
        } else {
            assert!(committed.is_none());
            assert_eq!(stored, current);
        }
    }
}

#[test]
fn cook_state_round_trips_through_fenced_store_transitions() {
    use crate::agent_task_lifecycle::cook_run_state::{CookRunPhase, CookRunState};
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let seed = record(&store, "cook-state", "persisted");
    store.write_record(&seed).unwrap();
    let queued = store.read_record("cook-state").unwrap();
    assert_eq!(CookRunState::of(&queued).phase, CookRunPhase::Queued);
    store
        .mutate_record("cook-state", |record| {
            super::super::terminal_transition::start_run(record);
            true
        })
        .unwrap();
    let running = store.read_record("cook-state").unwrap();
    assert_eq!(CookRunState::of(&running).phase, CookRunPhase::Running);
    store
        .mutate_record("cook-state", |record| {
            super::super::terminal_transition::set_run_state(
                record,
                RunExecutionState::CandidateRecoverable,
            );
            true
        })
        .unwrap();
    let candidate = store.read_record("cook-state").unwrap();
    let state = CookRunState::of(&candidate);
    assert_eq!(state.phase, CookRunPhase::CandidateRecoverable);
    assert!(state.terminal && state.recoverable);
    assert!(serde_json::to_value(candidate)
        .unwrap()
        .get("cook_run_state")
        .is_none());
}

#[test]
fn superseded_cook_outcome_preserves_owner_and_is_not_recoverable() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut cook = record(&store, "superseded", "terminal-outcomes");
    let owner = ActiveCookWorkspaceOwner {
        cook_id: "active-cook".into(),
        worktree: "repo@branch".into(),
        path: "/repo".into(),
    };
    cook.cook_workspace_binding_for_test()
        .superseded_by_active_cook = Some(owner.clone());
    // A queued admission has no terminal outcome, even with a sealed owner.
    store.write_record(&cook).unwrap();
    let queued = store.read_record("superseded").unwrap();
    assert!(queued.terminal_outcome().is_none());
    assert!(!crate::agent_task_lifecycle::CookRunState::of(&queued).recoverable);

    cook.set_state_for_test(RunExecutionState::Cancelled);
    store.write_record(&cook).unwrap();
    let status = crate::agent_task_lifecycle::status_in_store(&store, "superseded").unwrap();
    assert_eq!(
        json!(status.terminal_outcome()),
        json!({"kind": "superseded_by_active_cook", "owner": owner})
    );
    assert!(!crate::agent_task_lifecycle::CookRunState::of(&status).recoverable);
}

#[test]
fn cook_workspace_execution_rejects_retired_run_evidence() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    // Simulate pre-upgrade rows, not supported workspace or baseline writers.
    for key in [
        "cook_workspace_base_snapshot",
        "cook_repro_base",
        "cook_prior_attempt_candidate_preservation",
        "cook_repository_identity",
        "fanout",
        "control_plane_submission",
    ] {
        let mut run = record(&store, key, "old-workspace");
        run.metadata = json!({ key: {"resolved_base": "obsolete"} });
        store.write_record(&run).unwrap();
        let stored = store.read_record(&run.run_id).unwrap();
        assert!(stored.cook_workspace_binding().is_none());
        assert!(stored.cook_baseline().is_none());
        let error =
            super::super::load_plan_for_execution_in_store(&store, &run.run_id).unwrap_err();
        assert!(error.message.contains("retired evidence"), "{key}");
    }
}

#[test]
fn cook_baseline_survives_record_rewrites() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let stale = record(&store, "baseline", "baseline");
    store.write_record(&stale).unwrap();
    let evidence = crate::agent_task_service::CookReproBaseEvidence {
        schema: "fixture".into(),
        base_sha: "base".into(),
        results: Vec::new(),
    };
    store
        .advance_cook_baseline("baseline", |baseline| {
            baseline.repro_base = Some(evidence.clone());
        })
        .unwrap();
    store
        .mutate_record("baseline", |record| {
            record.set_cook_baseline_for_test(None);
            record.metadata["update"] = json!(true);
            true
        })
        .unwrap();
    let stored = store.read_record("baseline").unwrap();
    assert_eq!(stored.metadata["update"], true);
    assert_eq!(
        stored.cook_baseline().unwrap().repro_base.as_ref(),
        Some(&evidence)
    );
}

#[test]
fn retired_plan_and_gate_feedback_baselines_fail_closed() {
    use crate::agent_task_lifecycle::{
        reject_retired_gate_feedback_evidence, reject_retired_plan_workspace_evidence,
    };
    let plan = |plan_metadata: Value, task_metadata: Value| {
        let task = serde_json::from_value(json!({
            "task_id": "task",
            "executor": {"backend": "fixture"},
            "instructions": "continue",
            "metadata": task_metadata,
        }))
        .unwrap();
        let mut plan = crate::agent_task_schedule::AgentTaskPlan::new("plan", vec![task]);
        plan.metadata = plan_metadata;
        plan
    };
    reject_retired_plan_workspace_evidence(&plan(json!({}), json!({})), "run").unwrap();
    for error in [
        reject_retired_plan_workspace_evidence(
            &plan(json!({"cook_prepared_base_sha": "sha"}), json!({})),
            "run",
        ),
        reject_retired_plan_workspace_evidence(
            &plan(json!({}), json!({"cook_initial_candidate_baseline": {}})),
            "run",
        ),
        reject_retired_plan_workspace_evidence(
            &plan(json!({}), json!({"verified_cook_baseline": {}})),
            "run",
        ),
        reject_retired_gate_feedback_evidence(&json!({"gate_feedback_baseline": {}}), "run"),
    ] {
        let error = error.unwrap_err();
        assert!(error.message.contains("retired evidence"));
        assert!(format!("{error:?}").contains("homeboy agent-task recover run"));
    }
}

#[test]
fn legacy_cached_outcome_is_ignored_when_loading_record() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut cook = record(&store, "legacy-outcome", "legacy");
    cook.set_state_for_test(RunExecutionState::Cancelled);
    cook.runner_phase_for_test().pre_execution_failure =
        Some(json!({"error_code": "transport.disconnected"}));
    let mut fixture = serde_json::to_value(cook).unwrap();
    fixture["terminal_outcome"] = json!({"kind": "no_change"});
    fixture["recoverable"] = json!(true);

    let loaded: AgentTaskRunRecord = serde_json::from_value(fixture).unwrap();
    assert_eq!(
        json!(loaded.terminal_outcome()),
        json!({"kind": "infrastructure", "error_code": "transport.disconnected"})
    );
    assert!(!crate::agent_task_lifecycle::CookRunState::of(&loaded).recoverable);
    let encoded = serde_json::to_value(loaded).unwrap();
    assert!(encoded.get("terminal_outcome").is_none());
    assert!(encoded.get("recoverable").is_none());
}

#[test]
fn active_scope_original_owner_survives_metadata_updates_and_cannot_be_reassigned() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut owned = record(&store, "owned-scope", "original");
    owned.metadata["client_context"] = json!({"caller_context": "source-A"});
    owned.cook_workspace_binding_for_test().caller_workspace = Some(CallerWorkspace {
        repository: "repo-A".into(),
        working_directory: store.roots().data().join("repo-A"),
    });
    store.write_record(&owned).unwrap();
    store
        .mutate_record(&owned.run_id, |record| {
            record.metadata = json!({"update": true});
            record.cook_workspace_binding_for_test().caller_workspace = None;
            true
        })
        .unwrap();
    let preserved = store.read_record("owned-scope").unwrap();
    assert_eq!(
        preserved.metadata["client_context"]["caller_context"],
        "source-A"
    );
    assert_eq!(preserved.caller_workspace().unwrap().repository, "repo-A");
    owned.metadata["client_context"] = json!({"caller_context": "source-B"});
    assert!(store.write_record(&owned).is_err());
    assert_eq!(
        store.read_record("owned-scope").unwrap().metadata["client_context"]["caller_context"],
        "source-A"
    );
}

#[test]
fn lifecycle_store_rejects_metadata_only_lab_acceptance() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut untyped = record(&store, "untyped-handoff", "unsupported");
    store
        .write_record(&untyped)
        .expect("commit canonical record");
    untyped.metadata = json!({
        "lifecycle_store_owner": "controller",
        "runner_id": "homeboy-lab",
        "handoff_acceptance": {
            "state": "pending",
            "started_at": "2026-01-01T00:00:00+00:00",
            "deadline_at": "2026-01-01T00:02:00+00:00"
        }
    });
    for _ in 0..2 {
        let error = store
            .write_record(&untyped)
            .expect_err("metadata must not manufacture typed handoff authority");
        assert!(
            format!("{error:?}").contains("Lab acceptance metadata has no typed handoff authority")
        );
        let persisted = store
            .read_record(&untyped.run_id)
            .expect("original record survives");
        assert_eq!(persisted.metadata["store_marker"], "unsupported");
        assert!(persisted.lab_handoff().is_none());
        assert!(persisted.metadata.get("handoff_acceptance").is_none());
    }
}

#[test]
fn active_records_are_exactly_the_non_terminal_agent_task_runs() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut queued = record(&store, "queued-run", "live");
    queued.set_state_for_test(RunExecutionState::Queued);
    let mut running = record(&store, "running-run", "live");
    running.set_state_for_test(RunExecutionState::Running);
    running.lifecycle = RunLifecycleRecord::with_execution_state(RunExecutionState::Running);
    let mut finished = record(&store, "finished-run", "done");
    finished.set_state_for_test(RunExecutionState::Succeeded);
    let mut cancelled = record(&store, "cancelled-run", "done");
    cancelled.set_state_for_test(RunExecutionState::Cancelled);
    for record in [&queued, &running, &finished, &cancelled] {
        store.write_record(record).expect("commit record");
    }

    let mut active = store
        .read_active_records()
        .expect("read active records")
        .0
        .into_iter()
        .map(|record| record.run_id)
        .collect::<Vec<_>>();
    active.sort();
    assert_eq!(active, ["queued-run", "running-run"]);
}

#[test]
fn lifecycle_stores_isolate_identical_ids_and_lock_domains() {
    let left_context = homeboy_core::test_support::HermeticTestContext::new();
    let right_context = homeboy_core::test_support::HermeticTestContext::new();
    let left = AgentTaskLifecycleStore::new(left_context.path_roots());
    let right = AgentTaskLifecycleStore::new(right_context.path_roots());
    let run_id = "same-run";
    let cook_id = "same-cook";

    let mut left_plan = test_plan();
    left_plan.plan_id = "left-plan".to_string();
    let mut right_plan = test_plan();
    right_plan.plan_id = "right-plan".to_string();
    let left_aggregate = succeeded_aggregate(&left_plan);
    let right_aggregate = succeeded_aggregate(&right_plan);

    left.write_controller_plan(run_id, &left_plan)
        .expect("write left plan");
    right
        .write_controller_plan(run_id, &right_plan)
        .expect("write right plan");
    left.write_record(&record(&left, run_id, "left"))
        .expect("write left record");
    right
        .write_record(&record(&right, run_id, "right"))
        .expect("write right record");
    left.write_aggregate(run_id, &left_aggregate)
        .expect("write left aggregate");
    right
        .write_aggregate(run_id, &right_aggregate)
        .expect("write right aggregate");
    left.record_cook_attempt(cook_id, 1, run_id)
        .expect("write left index");
    right
        .record_cook_attempt(cook_id, 2, run_id)
        .expect("write right index");

    assert!(left.controller_scratch_root().starts_with(left.data_root()));
    assert!(right
        .controller_scratch_root()
        .starts_with(right.data_root()));
    assert_eq!(
        left.read_controller_plan(run_id).unwrap().plan_id,
        "left-plan"
    );
    assert_eq!(
        right.read_controller_plan(run_id).unwrap().plan_id,
        "right-plan"
    );
    assert_eq!(left.read_aggregate(run_id).unwrap().plan_id, "left-plan");
    assert_eq!(right.read_aggregate(run_id).unwrap().plan_id, "right-plan");
    assert_eq!(left.read_cook_index(cook_id).unwrap().latest_run_id, run_id);
    assert_eq!(
        right.read_cook_index(cook_id).unwrap().attempts[0].attempt,
        2
    );
    assert!(left.cook_index_exists(cook_id));
    assert!(right.cook_index_exists(cook_id));

    left.open_observation_initialized()
        .expect("open left rooted observation DB");
    right
        .open_observation_initialized()
        .expect("open right rooted observation DB");
    left.open_observation_readonly()
        .expect("read left rooted observation DB");
    right
        .open_observation_readonly()
        .expect("read right rooted observation DB");
    assert!(left.observation_db_path().exists());
    assert!(right.observation_db_path().exists());

    // Both closures must enter together. A shared ambient lock would leave one
    // blocked before the barrier instead of proving independent root domains.
    let barrier = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        let left_barrier = Arc::clone(&barrier);
        let left_store = left.clone();
        scope.spawn(move || {
            left_store
                .with_store_lock(|| {
                    left_barrier.wait();
                    Ok(())
                })
                .expect("left lock");
        });
        let right_barrier = Arc::clone(&barrier);
        let right_store = right.clone();
        scope.spawn(move || {
            right_store
                .with_store_lock(|| {
                    right_barrier.wait();
                    Ok(())
                })
                .expect("right lock");
        });
    });
}

#[test]
fn lifecycle_write_does_not_block_config_reads() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = AgentTaskLifecycleStore::from_environment().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            store
                .with_store_lock(|| {
                    // A separately constructed store must join the same lock.
                    AgentTaskLifecycleStore::new(store.roots().clone())
                        .with_store_lock(|| Ok(()))?;
                    entered_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(std::time::Duration::from_secs(15))
                        .unwrap();
                    Ok(())
                })
                .unwrap();
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let started = std::time::Instant::now();
        let result = homeboy_core::defaults::load_config_for_read();
        let elapsed = started.elapsed();
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        result.expect("config read is independent of a long lifecycle write");
        assert!(elapsed < std::time::Duration::from_secs(5));
    });
}

#[test]
fn detached_handoff_fence_rejects_cancellation() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let cook_id = "handoff-fence-cook";
    let mut handoff = record(&store, cook_id, "fence");
    handoff.set_detached_handoff_for_test(Some(crate::agent_task_lifecycle::DetachedHandoff::new(
        crate::agent_task_lifecycle::DetachedAdmission::PreSupervisor,
    )));
    store.write_record(&handoff).unwrap();
    store
        .require_detached_cook_handoff_fence_open(cook_id)
        .expect("open fence admits the child");

    handoff.set_state_for_test(RunExecutionState::Cancelled);
    store.write_record(&handoff).unwrap();
    let error = store
        .require_detached_cook_handoff_fence_open(cook_id)
        .expect_err("cancelled fence refuses the child");

    assert_eq!(error.details["field"], "cook_id");
    assert!(error.message.contains("cancelled"));
}

#[test]
fn lifecycle_stores_submit_identical_run_ids_without_ambient_runtime() {
    let left_context = homeboy_core::test_support::HermeticTestContext::new();
    let right_context = homeboy_core::test_support::HermeticTestContext::new();
    let left = AgentTaskLifecycleStore::new(left_context.path_roots());
    let right = AgentTaskLifecycleStore::new(right_context.path_roots());
    let run_id = "same-submission";
    let barrier = Arc::new(Barrier::new(2));

    let mut left_plan = test_plan();
    left_plan.plan_id = "left-submission-plan".to_string();
    let mut right_plan = test_plan();
    right_plan.plan_id = "right-submission-plan".to_string();

    std::thread::scope(|scope| {
        let left_store = left.clone();
        let left_barrier = Arc::clone(&barrier);
        scope.spawn(move || {
            left_barrier.wait();
            left_store
                .submit_plan_with_runtime_admission(&left_plan, run_id, |_| {
                    Ok(json!({ "store": "left" }))
                })
                .expect("submit left plan");
        });
        let right_store = right.clone();
        let right_barrier = Arc::clone(&barrier);
        scope.spawn(move || {
            right_barrier.wait();
            right_store
                .submit_plan_with_runtime_admission(&right_plan, run_id, |_| {
                    Ok(json!({ "store": "right" }))
                })
                .expect("submit right plan");
        });
    });

    let left_record = left.read_record(run_id).expect("read left record");
    let right_record = right.read_record(run_id).expect("read right record");
    assert_eq!(
        left.read_controller_plan(run_id).unwrap().plan_id,
        "left-submission-plan"
    );
    assert_eq!(
        right.read_controller_plan(run_id).unwrap().plan_id,
        "right-submission-plan"
    );
    assert_eq!(left_record.plan_id, "left-submission-plan");
    assert_eq!(right_record.plan_id, "right-submission-plan");
    assert_eq!(left_record.metadata["controller_runtime"]["store"], "left");
    assert_eq!(
        right_record.metadata["controller_runtime"]["store"],
        "right"
    );
}

#[test]
fn terminal_record_publishes_workspace_authority() {
    let left_context = homeboy_core::test_support::HermeticTestContext::new();
    let left = AgentTaskLifecycleStore::new(left_context.path_roots());
    let run_id = "same-terminal-record";
    let mut terminal = record(&left, run_id, "terminal");
    terminal.set_state_for_test(RunExecutionState::Succeeded);
    terminal.lifecycle = RunLifecycleRecord::with_execution_state(RunExecutionState::Succeeded);
    terminal.set_lab_handoff(
        &crate::agent_task_lifecycle::SealedWrite::for_test(),
        Some(AgentTaskLabHandoff {
            state: AgentTaskLabHandoffState::Accepted,
            runner_id: "runner-a".to_string(),
            submission_key: None,
            payload_fingerprint: None,
            runner_job_id: Some("job-a".to_string()),
            submitted_at: None,
            acceptance_deadline_at: None,
            accepted_at: Some("2026-08-13T00:00:01Z".to_string()),
            expired_at: None,
        }),
    );
    terminal.set_remote_workspace("/runner/workspace");

    left.write_record(&terminal).expect("terminal record");

    let authority = |context: &homeboy_core::test_support::HermeticTestContext| {
        homeboy_core::observation::ObservationStore::open_initialized_for_lifecycle_in_roots(
            &context.path_roots(),
        )
        .expect("observation store")
        .coordination_record("workspace-terminal-authority", run_id)
        .expect("terminal authority read")
    };
    assert!(
        authority(&left_context).is_some(),
        "left terminal authority"
    );
}

#[test]
fn cook_index_lives_only_in_the_store_and_survives_reopen() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let cook_id = "projection-reopen-cook";
    let first_run = "projection-reopen-first";
    let latest_run = "projection-reopen-latest";

    for run_id in [first_run, latest_run] {
        let mut run = record(&store, run_id, "projection-reopen");
        run.set_cook_id_for_test(cook_id);
        store.write_record(&run).unwrap();
    }
    store.record_cook_attempt(cook_id, 1, first_run).unwrap();
    store.record_cook_attempt(cook_id, 2, latest_run).unwrap();

    assert!(
        !store.cook_dir(cook_id).join("index.json").exists(),
        "the Cook index is never materialized as a file"
    );
    let projection = store
        .open_observation_readonly()
        .unwrap()
        .control_plane_resource_projection("agent_task_run", cook_id)
        .unwrap()
        .expect("the Cook alias resolves through the store");
    assert_eq!(projection.resource_id, latest_run);

    let reopened = AgentTaskLifecycleStore::new(context.path_roots());
    let index = reopened
        .read_cook_index(cook_id)
        .expect("a reopened store reads the same index");
    assert_eq!(index.latest_run_id, latest_run);
    assert_eq!(index.attempts.len(), 2);
    assert!(reopened.cook_index_exists(cook_id));

    let error = reopened
        .record_cook_attempt(cook_id, 3, first_run)
        .expect_err("one run cannot claim a second attempt number");
    assert_eq!(
        error.code,
        homeboy_core::ErrorCode::ValidationInvalidArgument
    );
}
