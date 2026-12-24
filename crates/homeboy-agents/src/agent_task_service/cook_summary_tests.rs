use super::*;
use homeboy_lifecycle_contract::RunExecutionState;
use serde_json::json;

use crate::agent_task_service::CookDeliveryRecord;

fn record(state: RunExecutionState, delivery: CookDeliveryRecord) -> AgentTaskRunRecord {
    let mut record: AgentTaskRunRecord = serde_json::from_value(json!({
        "schema": "homeboy/agent-task-run/v1", "run_id": "run", "plan_id": "plan",
        "state": state, "submitted_at": "2026-01-01T00:00:00Z", "plan_path": "/plan",
    }))
    .expect("record");
    *record.cook_delivery_for_test() = delivery;
    record
}

fn promotion(status: &str, gates: Value) -> Value {
    json!({
        "schema": "homeboy/agent-task-promotion-report/v1",
        "status": status,
        "task_id": "task-1",
        "source": { "kind": "aggregate", "task_id": "task-1", "run_id": "run-1" },
        "to_worktree": "homeboy@cook",
        "target": { "worktree": "homeboy@cook", "path": "/work/homeboy", "branch": "cook/fix", "head": "abc123" },
        "candidate": { "base_sha": "base", "candidate_sha": "patch-1", "tree_sha": "patchsha" },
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

fn delivery(artifacts: Value) -> CookDeliveryRecord {
    crate::agent_task_service::cook_delivery_for_test(artifacts)
}

#[test]
fn gate_failure_names_failing_tests_and_why_no_pr() {
    let metadata = delivery(json!({
        "promotion": promotion("gate_failed", json!([{
            "id": "cargo-test",
            "status": "failed",
            "command": ["cargo", "test"],
            "exit_code": 101,
            "failure_evidence": {
                "summary": "2 tests failed", "command": "cargo test", "exit_code": 101,
                "agent_feedback": "",
                "failed_tests": [{ "id": "a::one" }, { "id": "b::two" }]
            }
        }])),
    }));
    let summary = cook_summary(&record(RunExecutionState::CandidateRecoverable, metadata));
    summary.validate().expect("valid summary");
    assert!(summary.terminal);
    assert_eq!(summary.head_sha.as_deref(), Some("patch-1"));
    assert_eq!(summary.base_sha.as_deref(), Some("base-sha"));
    assert_eq!(summary.gates.len(), 1);
    assert_eq!(summary.gates[0].name, "cargo-test");
    assert_eq!(summary.gates[0].state, "failed");
    assert_eq!(summary.gates[0].failing_tests, vec!["a::one", "b::two"]);
    assert!(summary.gates[0].reason.is_some(), "a failed gate names why");
    assert_eq!(summary.pr_url, None);
    let why = summary.why_no_pr.expect("why_no_pr");
    assert!(
        why.starts_with(&format!("{}: gate_failed", summary.status)),
        "{why}"
    );
}

#[test]
fn published_run_reports_pr_url_without_a_reason() {
    let metadata = delivery(json!({
        "promotion": promotion("applied", json!([{
            "id": "cargo-test", "status": "succeeded", "command": ["cargo", "test"], "exit_code": 0
        }])),
        "finalization": {
            "status": "review_ready",
            "pr_number": 42,
            "pr_url": "https://github.com/Extra-Chill/homeboy/pull/42",
            "publication_proof": { "binding": { "candidate_sha": "commit-sha", "remote_sha": "remote-sha" } }
        },
    }));
    let summary = cook_summary(&record(RunExecutionState::Succeeded, metadata));
    summary.validate().expect("valid summary");
    assert_eq!(
        summary.pr_url.as_deref(),
        Some("https://github.com/Extra-Chill/homeboy/pull/42")
    );
    assert_eq!(summary.why_no_pr, None);
    assert_eq!(summary.head_sha.as_deref(), Some("remote-sha"));
    assert_eq!(summary.gates[0].state, "succeeded");
    assert!(summary.gates[0].failing_tests.is_empty());
    assert_eq!(
        summary.gates[0].reason, None,
        "a passing gate carries no reason"
    );
}

#[test]
fn undelivered_items_settle_succeeded_partial_with_the_list() {
    let metadata = delivery(json!({
        "promotion": promotion("applied", json!([{
            "id": "cargo-test", "status": "succeeded", "command": ["cargo", "test"], "exit_code": 0
        }])),
        "finalization": {
            "status": "succeeded_partial",
            "pr_number": 43,
            "pr_url": "https://github.com/Extra-Chill/homeboy/pull/43",
            "pr_draft": true,
            "review_dossier": { "delivery": [
                { "item": "Parse the flag", "status": "delivered" },
                { "item": "Migrate records", "status": "not_delivered", "reason": "needs a decision" }
            ] },
            "publication_proof": { "binding": { "candidate_sha": "commit-sha", "remote_sha": "remote-sha" } }
        },
    }));
    let summary = cook_summary(&record(RunExecutionState::Succeeded, metadata));
    summary.validate().expect("valid summary");
    assert_eq!(summary.status, "succeeded_partial");
    assert!(summary.has_undelivered_items());
    assert_eq!(summary.delivery.len(), 2);
    assert_eq!(summary.delivery[0].item, "Migrate records");
    assert_eq!(
        summary.delivery[0].reason.as_deref(),
        Some("needs a decision")
    );
    assert_eq!(
        summary.pr_url.as_deref(),
        Some("https://github.com/Extra-Chill/homeboy/pull/43")
    );
}

#[test]
fn why_no_pr_is_named_for_every_terminal_phase_and_absent_in_flight() {
    for (state, terminal) in [
        (RunExecutionState::CandidateRecoverable, true),
        (RunExecutionState::Succeeded, true),
        (RunExecutionState::PartialFailure, true),
        (RunExecutionState::Failed, true),
        (RunExecutionState::Cancelled, true),
        (RunExecutionState::Unknown, true),
        (RunExecutionState::Queued, false),
        (RunExecutionState::Running, false),
    ] {
        let summary = cook_summary(&record(state, Default::default()));
        summary.validate().expect("valid summary");
        assert_eq!(summary.terminal, terminal, "{state:?}");
        assert_eq!(summary.pr_url, None, "{state:?}");
        if terminal {
            let why = summary.why_no_pr.as_deref().expect("why_no_pr");
            assert!(
                why.starts_with(&format!("{}: ", summary.status)),
                "{state:?}"
            );
        } else {
            assert_eq!(summary.why_no_pr, None, "{state:?}");
        }
    }
}

/// #18869: a failed bench gate links its compare artifact and aggregate
/// summary from the Cook summary.
#[test]
fn bench_gate_links_its_artifact_and_aggregate_summary() {
    let metadata = delivery(json!({
        "promotion": promotion("gate_failed", json!([{
            "id": "bench",
            "status": "failed",
            "command": ["sh", "-c", "homeboy workload compare --kind bench --cook-gate --base base-sha --head WORKTREE --path ."],
            "exit_code": 1,
            "bench_compare": {
                "schema": homeboy_core::extension::workload::corpus::GATE_EVIDENCE_SCHEMA,
                "compare_id": "bench-compare-1",
                "passed": false,
                "fail_on": "new-blockers",
                "summary": {
                    "routes": 4, "improved": 1, "regressed": 1, "unchanged": 2,
                    "added_on_head": 0, "missing_on_head": 0, "output_changed": 2,
                    "new_blockers": 1, "resolved_blockers": 0,
                    "new_findings": 0, "resolved_findings": 0
                },
                "violations": ["head introduced 1 new evaluator blocker(s)"],
                "artifact_path": "/data/bench-compare/bench-compare-1/bench-compare.json"
            }
        }])),
    }));
    let summary = cook_summary(&record(RunExecutionState::CandidateRecoverable, metadata));
    summary.validate().expect("valid summary");
    let bench = summary.gates[0]
        .bench_compare
        .as_ref()
        .expect("bench summary");
    assert!(!bench.passed);
    assert_eq!(bench.fail_on, "new-blockers");
    assert_eq!(
        (bench.routes, bench.regressed, bench.new_blockers),
        (4, 1, 1)
    );
    assert_eq!(
        bench.artifact_path,
        "/data/bench-compare/bench-compare-1/bench-compare.json"
    );
}

/// #18888: the summary accounts for every attempt, not just the last one.
#[test]
fn summary_lists_every_attempt_with_sha_gates_and_disposition() {
    let superseded = record(
        RunExecutionState::CandidateRecoverable,
        delivery(json!({
            "promotion": promotion("gate_failed", json!([{
                "id": "cargo-test", "status": "failed", "command": ["cargo", "test"], "exit_code": 101
            }])),
        })),
    );
    let published = record(
        RunExecutionState::Succeeded,
        delivery(json!({
            "promotion": promotion("applied", json!([{
                "id": "cargo-test", "status": "succeeded", "command": ["cargo", "test"], "exit_code": 0
            }])),
            "finalization": {
                "status": "review_ready",
                "pr_number": 42,
                "pr_url": "https://github.com/Extra-Chill/homeboy/pull/42",
                "publication_proof": { "binding": { "candidate_sha": "commit-sha", "remote_sha": "remote-sha" } }
            },
        })),
    );
    let discarded = record(RunExecutionState::Failed, Default::default());
    let summary = cook_summary_with_attempts(
        &published,
        &[(1, superseded), (2, discarded), (3, published.clone())],
    );
    summary.validate().expect("valid summary");
    assert_eq!(
        summary.attempts,
        vec![
            "attempt 1: patch-1 · gates cargo-test=failed · superseded (gate_failed)",
            "attempt 2: none · gates none · discarded",
            "attempt 3: patch-1 · gates cargo-test=succeeded · published",
        ]
    );

    // Without attempt history the record is its Cook's only attempt.
    let single = cook_summary(&published);
    assert_eq!(single.attempts.len(), 1);
    assert!(single.attempts[0].starts_with("attempt 1: "));
}

/// #18916: an attempt with no candidate carries the agent's bounded reason.
#[test]
fn attempt_without_a_candidate_carries_the_agents_bounded_reason() {
    let reason = "The comment only exists in commits which aren't in this PR's history";
    let mut unchanged = record(RunExecutionState::Failed, Default::default());
    unchanged.annotate(
        RunAnnotation::AgentNoChangeReason,
        json!(format!("  {reason}\n")),
    );
    let mut latest = record(RunExecutionState::Failed, Default::default());
    latest.annotate(RunAnnotation::AgentNoChangeReason, json!("x".repeat(400)));
    let summary = cook_summary_with_attempts(&latest, &[(2, unchanged), (3, latest.clone())]);
    summary.validate().expect("valid summary");
    assert_eq!(
        summary.attempts[0],
        format!("attempt 2: none · gates none · discarded: {reason}")
    );
    let bounded = summary.attempts[1]
        .strip_prefix("attempt 3: none · gates none · discarded: ")
        .expect("reason appended");
    assert_eq!(bounded.chars().count(), 160);
    assert!(bounded.ends_with('…'));
}

/// A Cook's terminal notification outcome is on its summary, so a rejected
/// route is visible without opening the transport's dead letters.
#[test]
fn summary_carries_the_cooks_terminal_notification_outcome() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_data_root(
        dir.path().to_path_buf(),
    );
    let mut failed = record(RunExecutionState::Failed, Default::default());
    failed.set_cook_id_for_test("cook-1");
    assert_eq!(cook_summary_in_store(&store, &failed).notification, None);
    for (outcome, line) in [
        (
            json!({ "status": "delivered", "error_class": null }),
            "delivered",
        ),
        (
            json!({ "status": "rejected", "error_class": "transport_rejected", "rejection_reason": "invalid_route" }),
            "rejected: invalid_route",
        ),
        (
            json!({ "status": "not_configured", "error_class": "not_configured" }),
            "not_configured",
        ),
    ] {
        store
            .write_cook_notification_outcome("cook-1", &outcome)
            .expect("write outcome");
        let summary = cook_summary_in_store(&store, &failed);
        summary.validate().expect("valid summary");
        assert_eq!(summary.notification.as_deref(), Some(line));
    }
}

/// `record` registered with a Cook that declared one gate and requested
/// publication.
fn declaring(mut record: AgentTaskRunRecord) -> AgentTaskRunRecord {
    record.set_cook_declaration(
        &crate::agent_task_lifecycle::SealedWrite::for_test(),
        Some(crate::agent_task_lifecycle::CookDeclaration {
            gates: 1,
            publication_requested: true,
            ship: false,
        }),
    );
    record.set_cook_id_for_test("cook-gated");
    record
}

/// #20062: a Cook that declared a gate and requested publication, whose
/// settled `succeeded` record carries no gate result and no publication, is
/// not a success and never reads as "candidate verified".
#[test]
fn declared_gate_without_evidence_never_reads_succeeded_or_verified() {
    let mut lost_promotion = promotion("applied", json!([]));
    lost_promotion["provenance"]["resume_contract"] =
        json!({ "gates": { "verify": [], "private_verify": [] } });
    let mut no_promotion = record(RunExecutionState::Succeeded, Default::default());
    *no_promotion.candidate_for_test() = Some(crate::agent_task::AgentTaskCandidate {
        excluded_dependency_paths: 0,
        base_sha: "base".to_string(),
        candidate_sha: "432244a4bfd3".to_string(),
        tree_sha: "tree".to_string(),
    });
    let lost = delivery(json!({ "promotion": lost_promotion }));
    for (record, class, names) in [
        (
            declaring(no_promotion),
            "agent_task.gate_evidence_missing",
            "missing gate evidence",
        ),
        (
            declaring(record(RunExecutionState::Succeeded, lost)),
            "agent_task.gate_declaration_lost",
            "gate declaration lost",
        ),
    ] {
        let state = CookRunState::of(&record);
        assert_eq!(state.phase.as_str(), "candidate_recoverable", "{class}");
        assert_eq!(state.unsettled_success.map(|u| u.class()), Some(class));
        let summary = cook_summary(&record);
        summary.validate().expect("valid summary");
        assert_eq!(summary.status, "candidate_recoverable", "{class}");
        assert!(summary.gates.is_empty(), "{class}");
        let why = summary.why_no_pr.expect("why_no_pr");
        assert!(!why.contains("verified;"), "{why}");
        assert!(why.contains(names), "{why}");
        assert!(why.contains("declared 1 gate"), "{why}");
    }

    // Every declared gate passed: the candidate is verified, but the
    // requested publication never happened, so it is still not a success.
    let verified = delivery(json!({
        "promotion": promotion("applied", json!([{
            "id": "cargo-test", "status": "succeeded", "command": ["cargo", "test"], "exit_code": 0
        }])),
    }));
    let summary = cook_summary(&declaring(record(RunExecutionState::Succeeded, verified)));
    assert_eq!(summary.status, "candidate_recoverable");
    assert!(summary
        .why_no_pr
        .expect("why_no_pr")
        .contains("requested publication was never attempted"));
}

/// #20562: a gate-passed Cook whose live driver is re-verifying it on a moved
/// target is still publishing. Status names the re-verification, never a
/// publication that was not attempted.
#[test]
fn status_renders_the_reverifying_line_while_the_driver_reverifies() {
    let now = chrono::Utc::now();
    let verified = delivery(json!({
        "promotion": promotion("applied", json!([{
            "id": "cargo-test", "status": "succeeded", "command": ["cargo", "test"], "exit_code": 0
        }])),
    }));
    let mut record = declaring(record(RunExecutionState::Succeeded, verified));
    record.set_promotion_progress_for_test(Some(
        serde_json::from_value(json!({
            "active": true,
            "phase": "gate",
            "gate": "cargo test",
            "admission_wait": {
                "waiting_for": "queued_for_runner_capacity",
                "next_check_at": now.to_rfc3339(),
            },
            "started_at": (now - chrono::Duration::minutes(12)).to_rfc3339(),
            "updated_at": now.to_rfc3339(),
            "publication_reverification": {
                "target_sha": "693009d07d01bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "lab_runner": "lab-1",
                "started_at": (now - chrono::Duration::minutes(12)).to_rfc3339(),
            },
        }))
        .unwrap(),
    ));
    record.set_run_owner_for_test(crate::agent_task_lifecycle::StoredRunOwner::for_test(
        crate::agent_task_lifecycle::RunOwnerRole::Promotion,
        std::process::id(),
        None,
    ));
    let line = "reverifying gates on lab-1 against 693009d07d01 (queued 12 min)";

    let state = CookRunState::of(&record);
    assert_eq!(state.unsettled_success, None);
    assert_eq!(
        state.phase,
        crate::agent_task_lifecycle::CookRunPhase::Continuing
    );
    assert_eq!(state.reverifying.as_ref().unwrap().describe(), line);
    assert!(!state.allows(ControlPlaneAction::Recover));
    let summary = cook_summary(&record);
    summary.validate().expect("valid summary");
    assert!(!summary.terminal);
    assert_eq!(summary.why_no_pr, None);

    let live = crate::agent_task_lifecycle::cook_live_phase(&record).expect("live phase");
    assert_eq!(
        live.phase,
        crate::agent_task_lifecycle::PUBLICATION_REVERIFYING_PHASE
    );
    assert!(live.summary.starts_with(line), "{}", live.summary);
    let projected = crate::orchestration::project_record(&record, None, None).expect("project");
    assert_eq!(
        projected.state,
        homeboy_control_plane_contract::ControlPlaneState::Running
    );
    let progress = projected.progress.expect("progress");
    assert!(progress.starts_with(line), "{progress}");

    // Once the driver is gone, the unattempted publication is the verdict.
    record.set_run_owner_for_test(crate::agent_task_lifecycle::StoredRunOwner::for_test(
        crate::agent_task_lifecycle::RunOwnerRole::Promotion,
        99_999_999,
        None,
    ));
    assert_eq!(
        CookRunState::of(&record)
            .unsettled_success
            .map(|unsettled| unsettled.class()),
        Some("agent_task.publication_not_attempted")
    );
}

/// #20550: a gate-passed Cook whose live driver has not published yet reports
/// publication as queued, then in progress, and refuses a duplicate recovery.
/// Only once the driver is gone is the unattempted publication the verdict.
#[test]
fn live_driver_publication_reads_queued_then_in_progress_not_unattempted() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let cook_id = "cook-20550";
        let run_id = "cook-20550-attempt-1";
        let plan = crate::agent_task_scheduler::AgentTaskPlan::new("publication", Vec::new());
        crate::agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("submit attempt");
        let store = AgentTaskLifecycleStore::from_environment().expect("store");
        crate::agent_task_lifecycle::record_cook_attempt_in_store(&store, cook_id, 1, run_id)
            .expect("index attempt");
        let metadata = delivery(json!({
            "promotion": promotion("applied", json!([{
                "id": "cargo-test", "status": "succeeded", "command": ["cargo", "test"], "exit_code": 0
            }])),
        }));
        let mut record = declaring(record(RunExecutionState::Succeeded, metadata));
        record.run_id = run_id.to_string();
        record.set_cook_id_for_test(cook_id);

        let (release, released) = std::sync::mpsc::channel::<()>();
        let (held, holding) = std::sync::mpsc::channel();
        let driver = std::thread::spawn(move || {
            let recipes = crate::agent_task_service::CookRecipeStore::from_current_data_root()
                .expect("recipes");
            let _guard = recipes.try_acquire_cook_driver(cook_id).unwrap().unwrap();
            held.send(()).unwrap();
            released.recv().unwrap();
        });
        holding.recv().unwrap();

        use crate::agent_task_lifecycle::{CookRunPhase, LivePublication};
        let state = CookRunState::of(&record);
        assert_eq!(state.unsettled_success, None);
        assert_eq!(state.live_publication, Some(LivePublication::Queued));
        assert_eq!(state.phase, CookRunPhase::Continuing);
        assert!(!state.allows(ControlPlaneAction::Recover));
        let summary = cook_summary_in_store(&store, &record);
        assert!(!summary.terminal);
        assert_eq!(summary.why_no_pr, None);
        let projected = crate::orchestration::project_record(&record, None, None).expect("project");
        assert_eq!(
            projected.state,
            homeboy_control_plane_contract::ControlPlaneState::Running
        );
        assert_eq!(projected.publication.expect("publication").state, "queued");
        assert!(projected
            .progress
            .expect("progress")
            .starts_with("publication queued"));
        assert_eq!(
            crate::agent_task_lifecycle::cook_continuation_stall(&record),
            None
        );

        record.cook_progress_for_test().phase = "finalization".into();
        assert_eq!(
            CookRunState::of(&record).live_publication,
            Some(LivePublication::InProgress)
        );
        let projected = crate::orchestration::project_record(&record, None, None).expect("project");
        assert_eq!(
            projected.publication.expect("publication").state,
            "in_progress"
        );

        release.send(()).unwrap();
        driver.join().unwrap();
        let state = CookRunState::of(&record);
        assert_eq!(state.live_publication, None);
        assert_eq!(
            state.unsettled_success.map(|unsettled| unsettled.class()),
            Some("agent_task.publication_not_attempted")
        );
    });
}
