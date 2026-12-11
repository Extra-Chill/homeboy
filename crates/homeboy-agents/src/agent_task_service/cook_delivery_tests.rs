use serde_json::{json, Value};

use super::*;

/// A post-apply promotion report as `record_promotion_in_store` persists it.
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

fn passed_gate() -> Value {
    json!([{
        "id": "cargo-test",
        "status": "succeeded",
        "command": ["cargo", "test"],
        "exit_code": 0,
        "capture": { "stdout": { "sha256": "out-sha" }, "stderr": { "sha256": "err-sha" } }
    }])
}

fn failed_gate() -> Value {
    json!([{
        "id": "cargo-test",
        "status": "failed",
        "command": ["cargo", "test"],
        "exit_code": 101,
        "failure_evidence": { "summary": "2 tests failed" }
    }])
}

fn published(status: &str) -> Value {
    json!({
        "status": status,
        "path": "/work/homeboy",
        "base": "main",
        "head": "cook/fix",
        "pr_action": "created",
        "pr_number": 42,
        "pr_url": "https://github.com/Extra-Chill/homeboy/pull/42",
        "manual_finalization": false,
        "publication_proof": {
            "binding": { "candidate_sha": "commit-sha", "remote_sha": "remote-sha" }
        }
    })
}

struct Case {
    name: &'static str,
    metadata: Value,
    state: CookDeliveryState,
    blocker: Option<CookDeliveryBlockerCode>,
}

#[test]
fn from_run_metadata_reads_every_persisted_delivery_shape() {
    use CookDeliveryBlockerCode as Code;
    use CookDeliveryState as State;
    let gate_failed = |status: &str| Case {
        name: "gate failed",
        metadata: json!({ "promotion": promotion(status, failed_gate()) }),
        state: State::Blocked,
        blocker: Some(Code::Gate(GateVerdict::GateFailed)),
    };
    let cases = [
        Case {
            name: "applied, verification pending",
            metadata: json!({ "promotion": promotion("verification_pending", json!([])) }),
            state: State::Applied,
            blocker: None,
        },
        Case {
            name: "applied and verified but unpublished",
            metadata: json!({ "promotion": promotion("applied", passed_gate()) }),
            state: State::Verified,
            blocker: None,
        },
        Case {
            name: "published draft",
            metadata: json!({
                "promotion": promotion("applied", passed_gate()),
                "finalization": published("draft_published"),
            }),
            state: State::Published,
            blocker: None,
        },
        gate_failed("gate_failed"),
        gate_failed("no_changes_gate_failed"),
        Case {
            name: "gates deferred",
            metadata: json!({ "promotion": promotion(
                "gate_environment_unavailable",
                json!([{ "id": "lab-test", "status": "deferred" }]),
            ) }),
            state: State::Blocked,
            blocker: Some(Code::Gate(GateVerdict::GateEnvironmentUnavailable)),
        },
        Case {
            name: "intentional no change",
            metadata: json!({
                "promotion": { "status": "verified_no_changes" },
                "finalization": {
                    "schema": "agent-task-cook-no-change-finalization/v1",
                    "status": "intentional_no_change_finalized",
                    "disposition": "no_change_finalized",
                    "publication": { "committed": false, "pushed": false, "published": false }
                },
            }),
            state: State::NoChange,
            blocker: None,
        },
        Case {
            name: "provider produced no changes",
            metadata: json!({ "promotion": { "status": "no_changes" } }),
            state: State::NoChange,
            blocker: None,
        },
        Case {
            name: "manual finalization published",
            metadata: json!({
                "promotion": promotion("applied", passed_gate()),
                "manual": { "intent": { "path": "/work/homeboy" } },
                "finalization": {
                    "status": "review_ready",
                    "manual_finalization": true,
                    "pr": { "url": "https://github.com/Extra-Chill/homeboy/pull/43" }
                },
            }),
            state: State::Published,
            blocker: None,
        },
        Case {
            name: "manual finalization refused",
            metadata: json!({
                "promotion": promotion("applied", passed_gate()),
                "manual": {
                    "intent": { "path": "/work/homeboy" },
                    "failure": {
                        "status": "failed",
                        "phase": "publication",
                        "error": { "code": "git.push_rejected", "message": "push was rejected by the remote" }
                    },
                    "retry": true,
                },
            }),
            state: State::Blocked,
            blocker: Some(Code::PublishRefused),
        },
        Case {
            name: "finalization failed",
            metadata: json!({
                "promotion": promotion("applied", passed_gate()),
                "finalization": {
                    "status": "failed",
                    "code": "finalization.pr_create_failed",
                    "message": "pull request creation was denied"
                },
            }),
            state: State::Blocked,
            blocker: Some(Code::PublishRefused),
        },
    ];
    for case in cases {
        let delivery =
            CookDelivery::from_run_metadata(&delivery_metadata(case.metadata)).expect(case.name);
        assert_eq!(delivery.state, case.state, "{}", case.name);
        assert_eq!(delivery.blocker_code(), case.blocker, "{}", case.name);
    }
}

#[test]
fn every_gate_failure_spelling_names_the_failing_gate() {
    for status in ["gate_failed", "no_changes_gate_failed"] {
        let delivery = CookDelivery::from_run_metadata(&delivery_metadata(
            json!({ "promotion": promotion(status, failed_gate()) }),
        ))
        .expect(status);
        let blocker = delivery.blocker.expect(status);
        assert_eq!(
            blocker.message, "deterministic gate `cargo-test` failed: 2 tests failed",
            "{status}"
        );
        assert_eq!(blocker.evidence, "/cook_delivery/artifacts/promotion");
        assert_eq!(delivery.gates[0].state, AgentTaskGateStatus::Failed);
    }
}

/// #16932: a Lab gate that never executed is a deferral naming its typed
/// cause and next step, never a failure.
#[test]
fn a_non_executed_lab_gate_blocker_names_its_typed_cause() {
    let gate = json!([{
        "id": "gate-1",
        "status": "unavailable",
        "command": ["sh", "-c", "npm test"],
        "exit_code": 0,
        "lab_receipt": {
            "schema": crate::agent_task_gate::placement::LAB_GATE_DISPOSITION_SCHEMA,
            "disposition": "unavailable",
            "executed": false,
            "error_code": "runner.lab_transport_failure",
            "stage": "terminal_projection",
            "job_id": "job-9",
            "retryable": true,
        }
    }]);
    let delivery = CookDelivery::from_run_metadata(&delivery_metadata(
        json!({ "promotion": promotion("gate_environment_unavailable", gate) }),
    ))
    .expect("gates deferred delivery");
    let blocker = delivery.blocker.expect("deferred blocker");
    assert_eq!(
        blocker.code,
        CookDeliveryBlockerCode::Gate(GateVerdict::GateEnvironmentUnavailable)
    );
    assert!(
        blocker.message.starts_with(
            "deterministic gate `gate-1` deferred: Lab gate did not execute: [runner.lab_transport_failure] stage terminal_projection, job job-9; retryable"
        ),
        "{}",
        blocker.message
    );
    assert!(blocker.message.contains("homeboy agent-task recover"));
    assert_eq!(delivery.gates[0].state, AgentTaskGateStatus::Unavailable);
}

#[test]
fn publication_refusals_keep_the_writer_code_and_message() {
    let delivery = CookDelivery::from_run_metadata(&delivery_metadata(json!({
        "promotion": promotion("applied", passed_gate()),
        "manual": { "failure": {
            "status": "failed",
            "phase": "publication",
            "error": { "code": "git.push_rejected", "message": "push was rejected by the remote" }
        } },
    })))
    .expect("delivery");
    let blocker = delivery.blocker.expect("blocker");
    assert_eq!(blocker.code, CookDeliveryBlockerCode::PublishRefused);
    assert_eq!(blocker.message, "push was rejected by the remote");
    assert_eq!(blocker.cause.as_deref(), Some("git.push_rejected"));
    assert_eq!(blocker.evidence, "/cook_delivery/artifacts/manual/failure");
}

#[test]
fn published_delivery_reads_candidate_destination_gates_and_publication() {
    let delivery = CookDelivery::from_run_metadata(&delivery_metadata(json!({
        "promotion": promotion("applied", passed_gate()),
        "finalization": published("draft_published"),
    })))
    .expect("delivery");
    let candidate = delivery.candidate.expect("candidate");
    assert_eq!(candidate.promotion, AgentTaskPromotionStatus::Applied);
    assert_eq!(candidate.candidate.as_ref().unwrap().tree_sha, "patchsha");
    assert_eq!(candidate.verified_base.as_deref(), Some("base-sha"));
    assert!(candidate.target_applied);
    let destination = delivery.destination.expect("destination");
    assert_eq!(destination.path.as_deref(), Some("/work/homeboy"));
    assert_eq!(destination.head.as_deref(), Some("abc123"));
    assert_eq!(delivery.gates[0].state, AgentTaskGateStatus::Succeeded);
    assert_eq!(
        delivery.gates[0].proof_refs,
        vec!["sha256:out-sha".to_string(), "sha256:err-sha".to_string()]
    );
    let publication = delivery.publication.expect("publication");
    assert!(publication.published && publication.draft);
    assert_eq!(publication.pr_number, Some(42));
    assert_eq!(publication.commit.as_deref(), Some("commit-sha"));
    assert_eq!(publication.pushed_sha.as_deref(), Some("remote-sha"));
}

#[test]
fn a_pr_identity_without_a_publish_status_is_not_published() {
    for status in ["completed", "failed", "pending"] {
        let publication = publication_receipt(&json!({ "status": status, "pr_number": 42 }));
        assert!(!publication.published, "{status}");
        assert_eq!(publication.pr_identity().as_deref(), Some("42"), "{status}");
    }
}

/// Run metadata holding a `cook_delivery` record of these artifacts.
fn delivery_metadata(artifacts: Value) -> Value {
    test_support::cook_delivery_metadata_for_test(artifacts)
}

#[test]
fn runs_without_a_delivery_record_have_no_delivery() {
    for metadata in [
        json!({}),
        // A record of another schema version is not one this binary reads.
        json!({ "cook_delivery": { "schema": "homeboy/cook-delivery/v1", "state": "published" } }),
        // Neither is a record without delivery evidence.
        delivery_metadata(json!({ "promotion": null, "finalization": null })),
        delivery_metadata(json!({ "promotion": { "status": "dry_run" } })),
    ] {
        assert_eq!(
            CookDelivery::from_run_metadata(&metadata),
            None,
            "{metadata}"
        );
    }
}

#[test]
fn read_model_accessors_answer_from_the_record() {
    let mut failed_receipt = published("failed");
    failed_receipt["pr_url"] = Value::Null;
    failed_receipt["pull_request_url"] = json!("https://example.invalid/pr/9");
    failed_receipt["pr_number"] = Value::Null;
    let cases = [
        (
            "verification pending",
            json!({ "promotion": promotion("verification_pending", json!([])) }),
            (true, false, false, None),
        ),
        (
            "published",
            json!({
                "promotion": promotion("applied", passed_gate()),
                "finalization": published("review_ready"),
                "force_with_lease": { "remote_sha": "lease-sha" },
            }),
            (
                false,
                true,
                true,
                Some("https://github.com/Extra-Chill/homeboy/pull/42"),
            ),
        ),
        (
            "refused receipt",
            json!({
                "promotion": promotion("applied", passed_gate()),
                "finalization": failed_receipt,
            }),
            (false, true, false, Some("https://example.invalid/pr/9")),
        ),
    ];
    for (name, artifacts, (awaits, receipt, published, pr_url)) in cases {
        let delivery =
            CookDelivery::from_run_metadata(&delivery_metadata(artifacts)).expect("delivery");
        assert_eq!(delivery.awaits_verification(), awaits, "{name}");
        assert_eq!(delivery.has_publication_receipt(), receipt, "{name}");
        assert_eq!(delivery.published(), published, "{name}");
        assert_eq!(delivery.pr_url(), pr_url, "{name}");
        assert_eq!(
            delivery.candidate.unwrap().candidate.unwrap().tree_sha,
            "patchsha",
            "{name}"
        );
    }
}

#[test]
fn a_report_without_a_typed_candidate_has_no_candidate() {
    let mut latest = promotion("applied", passed_gate());
    latest["candidate"] = Value::Null;
    let delivery = CookDelivery::from_run_metadata(&delivery_metadata(json!({
        "promotion": latest,
        "source_checkpoint": promotion("verification_pending", json!([])),
    })))
    .expect("delivery");
    let candidate = delivery.candidate.unwrap();
    assert!(candidate.candidate.is_none());
    assert!(!candidate.target_applied);
}

#[test]
fn every_tolerated_pr_identity_path_reads_through_the_publication_receipt() {
    for (receipt, number, url) in [
        (
            json!({ "status": "review_ready", "pr_number": 7 }),
            Some(7),
            None,
        ),
        (
            json!({ "status": "review_ready", "pr": { "number": 7 } }),
            Some(7),
            None,
        ),
        (
            json!({ "status": "review_ready", "pr_url": "https://x/pr/7" }),
            None,
            Some("https://x/pr/7"),
        ),
        (
            json!({ "status": "review_ready", "pull_request_url": "https://x/pr/7" }),
            None,
            Some("https://x/pr/7"),
        ),
        (
            json!({ "status": "review_ready", "pr": { "url": "https://x/pr/7" } }),
            None,
            Some("https://x/pr/7"),
        ),
        // A blank URL is not an identity, and never hides one at another path.
        (
            json!({ "status": "review_ready", "pr_url": " ", "pull_request_url": "https://x/pr/7" }),
            None,
            Some("https://x/pr/7"),
        ),
    ] {
        let publication = publication_receipt(&receipt);
        assert!(publication.published, "{receipt}");
        assert_eq!(publication.pr_number, number, "{receipt}");
        assert_eq!(publication.pr_url.as_deref(), url, "{receipt}");
        let delivery = CookDelivery::from_run_metadata(&delivery_metadata(
            json!({ "finalization": receipt.clone() }),
        ))
        .expect("delivery");
        assert!(delivery.published(), "{receipt}");
        assert_eq!(delivery.pr_url(), url, "{receipt}");
    }
}

#[test]
fn stored_gates_deferred_reads_as_gate_environment_unavailable() {
    use crate::agent_task_cook_loop::AgentTaskCookLoopStatus;
    use crate::agent_task_promotion::AgentTaskPromotionStatus;

    let stored = json!("gates_deferred");
    let current = json!("gate_environment_unavailable");

    let promotion: AgentTaskPromotionStatus = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!(
        promotion,
        AgentTaskPromotionStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
    );
    assert_eq!(serde_json::to_value(promotion).unwrap(), current);

    let cook_loop: AgentTaskCookLoopStatus = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!(
        cook_loop,
        AgentTaskCookLoopStatus::Gate(GateVerdict::GateEnvironmentUnavailable)
    );
    assert_eq!(serde_json::to_value(cook_loop).unwrap(), current);

    let blocker: CookDeliveryBlockerCode = serde_json::from_value(stored).unwrap();
    assert_eq!(
        blocker,
        CookDeliveryBlockerCode::Gate(GateVerdict::GateEnvironmentUnavailable)
    );
    assert_eq!(serde_json::to_value(blocker).unwrap(), current);
}

/// #20070/#20071: when the target moved before publication, the revision line
/// names the observed tip and whether gates re-ran on it, instead of drift alone.
#[test]
fn published_revision_headline_reports_base_reverification() {
    use crate::agent_task_finalization::PublicationBaseMove;
    let revision = |base_move: Option<PublicationBaseMove>| CookPublishedRevision {
        publication_sha: "cccccccccccccccccccccccccccccccccccccccc".into(),
        base: "main".into(),
        verified_base_sha: "fef1e29be4c1aaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        verification_passed: true,
        base_behind_by: Some(3),
        base_tip_sha: Some("693009d07d01bbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()),
        base_move,
    };
    assert_eq!(
        revision(Some(PublicationBaseMove::Reverified)).headline(),
        "published cccccccccccc · verified against main@fef1e29be4c1 · target now 693009d07d01, re-verified: yes"
    );
    assert_eq!(
        revision(Some(PublicationBaseMove::NotReverified)).headline(),
        "published cccccccccccc · verified against main@fef1e29be4c1 · target now 693009d07d01, re-verified: no"
    );
    assert_eq!(
        revision(None).headline(),
        "published cccccccccccc · verified against main@fef1e29be4c1 · base_behind_by: 3 (main tip 693009d07d01)"
    );
    // #20562: a disjoint target delta records the skipped re-verification.
    let skipped = revision(Some(PublicationBaseMove::Disjoint { target_commits: 3 }));
    assert_eq!(
        skipped.headline(),
        "published cccccccccccc · verified against main@fef1e29be4c1 · target now 693009d07d01, re-verified: skipped (disjoint, 3 commits)"
    );
}
