use super::*;
use crate::agent_task_lifecycle::{
    AgentTaskLifecycleStore, AgentTaskTransition, AgentTaskTransitionError,
};
use homeboy_lab_contract::{ExecutionPlacementDecision, ExecutionPlacementIdentity, Placement};
use serde_json::{json, Value};

const ADVANCES: &[AgentTaskAdvance] = &[
    RequestCancellation,
    DetachedHandoff,
    Start,
    Requeue,
    InheritExecutionSupervisor,
    PendLabHandoff,
    BindLabHandoff,
    ReleaseLabHandoff,
    ExpireLabHandoff,
    CookContinuation,
    CookWorkspace,
    CookBaseline,
    CookMembership,
    BindSubmission,
    RetryLineage,
    ExecutionPlacement,
    PromotionProgress,
    ProviderExecution,
    ReplacementGate,
    CandidateAdoption,
    RecordDaemonOwner,
    BindRunnerExecution,
    RunnerPhase,
    ControllerRecord,
    CookDelivery,
    AdmissionWaitTakeover,
    GateReplacement,
];

/// A stored value for each row of [`SEALED_FIELDS`], in its order. A new row
/// without one fails the test.
fn changed_values() -> Vec<(&'static str, Value)> {
    let identity = json!({"repository": "repo", "workspace": "workspace", "task": "task"});
    let decision = json!(ExecutionPlacementDecision::controller_local(
        "fixture",
        "v1",
        serde_json::from_value::<ExecutionPlacementIdentity>(identity.clone()).unwrap(),
        Placement::Local,
    ));
    let policy = json!({"id": "fixture", "revision": "v1"});
    let workspace = json!({
        "schema": "homeboy/workspace-identity/v1", "kind": "path", "locator": "/workspace",
    });
    let lease = |schema: &str, capability: &str| {
        json!({
            "schema": schema,
            "protocol": {"capability": capability, "version": 2},
            "workspace": workspace,
            "owner_id": "owner",
            "lifecycle_revision": 1,
            "token": "token",
            "expires_at_ms": 1,
        })
    };
    let evidence = json!({"kind": "fixture", "uri": "fixture://evidence"});
    vec![
        (
            "execution_custody",
            json!({"step": {"intent_id": "intent", "pid": 1}}),
        ),
        (
            "execution_custody",
            json!({"supervisor": {"state": "inherited", "job_id": "job"}}),
        ),
        (
            "execution_custody",
            json!({"intents": {"scheduling": {"epoch": 1}}}),
        ),
        (
            "detached_handoff",
            json!({"admission": {"state": "supervising"}}),
        ),
        (
            "admission_wait_takeover",
            json!({
                "owner": {
                    "schema": "fixture", "owner_pid": 1, "waiting_since": "then",
                    "waited_seconds": 2, "threshold_seconds": 1,
                },
                "taken_over_at": "now",
            }),
        ),
        ("execution_placement_decision", decision.clone()),
        (
            "execution_placement_outcome",
            json!({"decision_id": "decision", "effective": "local"}),
        ),
        (
            "execution_placement_transition",
            json!({"prior_decision_id": "a", "replacement_decision_id": "b"}),
        ),
        (
            "execution_placement_invalidation",
            json!({
                "lifecycle_transition": "retry",
                "prior_decision_id": "a",
                "replacement_decision_id": "b",
                "reasons": [],
                "evidence": {
                    "prior_identity": identity, "replacement_identity": identity,
                    "prior_policy": policy, "replacement_policy": policy,
                },
            }),
        ),
        ("admission_wait", json!({"started_at": "then"})),
        (
            "gate_replacement",
            json!({
                "schema": "fixture", "placement": {"kind": "local"},
                "withdrawn_runner_job_id": "job", "requested_at": "now",
            }),
        ),
        (
            "cook_continuation",
            json!(
                crate::agent_task_lifecycle::CookContinuation::claimed_by_this_process_for_test(
                    "cook"
                )
            ),
        ),
        (
            "cook_workspace_binding",
            json!({"superseded_by_run_id": "other"}),
        ),
        ("controller_record", json!({"remote_command": ["homeboy"]})),
        (
            "cook_progress",
            json!({"current": {"phase": "gate", "updated_at": "now"}}),
        ),
        (
            "provider_executions",
            json!({"entries": [
                crate::agent_task_lifecycle::ProviderExecutionEntry::for_test(
                    "run", "task", 1, crate::agent_task_lifecycle::ProviderExecutionState::Running,
                )
            ]}),
        ),
        ("cook_baseline", json!({})),
        ("cook_membership", json!({"cook_id": "cook"})),
        ("submission", json!({"controller_identity": "other"})),
        ("retry_lineage", json!({"retry_of": "other"})),
        (
            "delivery_repair_base",
            json!({"sha": "sha", "branch": "branch"}),
        ),
        ("cancellation", json!({"reason": "stop"})),
        ("runner_phase", json!({"phase": "provider_done"})),
        (
            "cook_delivery",
            json!({"partial_delivery": {"remaining_scope": "rest", "source": "fixture"}}),
        ),
        ("candidate_acceptance", json!({"candidate_preserved": true})),
        (
            "terminal_evidence",
            json!({"recovered_controller_disconnect": {"at": "now"}}),
        ),
        (
            "runner_observation",
            json!({
                "disconnected": false,
                "provider_execution": {"runner_job_last_seen_at": "now"},
            }),
        ),
        (
            "materialization",
            json!({"source_checkout":
                crate::agent_task_lifecycle::SourceCheckout::at_path_for_test("/checkout")}),
        ),
        (
            "lab_handoff",
            json!({"state": "pending", "runner_id": "runner"}),
        ),
        (
            "lab_preacceptance",
            json!({
                "state": "ready", "decision": decision, "runner_id": "runner", "run_id": "run",
            }),
        ),
        ("runner_binding", json!({"runner_id": "runner"})),
        ("run_owners", json!([{"role": "runner", "pid": 1}])),
        ("promotion_progress", json!({"phase": "gate"})),
        (
            "promotion_progress_frames",
            json!([{"runner_job_id": "job", "sequence": 1, "frame": {}, "recorded_at": "now"}]),
        ),
        (
            "replacement_gate_execution",
            json!({
                "fence": null, "jobs": [], "supersessions": [],
                "adoptions": [{"recorded_at": "now", "outcome": {}}],
            }),
        ),
        (
            "owned_gate_jobs",
            json!({"gate": {"runner_id": "runner", "child_run_id": "child"}}),
        ),
        (
            "candidate_adoption",
            json!({
                "candidate_sha": "sha", "ai_model": "model", "state": "verification_running",
                "phase": "gate", "active_gate": "true", "started_at": "now",
                "updated_at": "now", "heartbeat_at": "now",
            }),
        ),
        ("landing_events", json!([{"at": "now", "event": {}}])),
        (
            "acceptance",
            json!({
                "requirement": {"authority": "reviewer", "policy": "strict"},
                "verdict": "accepted",
                "candidate": {
                    "schema": "fixture", "target_path": "/target", "head": "head",
                    "changed_files": [], "tree": "tree",
                },
                "base_sha": "base",
            }),
        ),
        ("workspace_identity", workspace.clone()),
        (
            "workspace_claim",
            lease("homeboy/workspace-claim/v2", "workspace-claim"),
        ),
        (
            "workspace_owner_lease",
            lease("homeboy/workspace-owner-lease/v2", "workspace-owner-lease"),
        ),
        (
            "candidate",
            json!({"base_sha": "base", "candidate_sha": "sha", "tree_sha": "tree"}),
        ),
        (
            "provider_handles",
            json!([{"task_id": "task", "backend": "test", "provider_run_id": "provider"}]),
        ),
        (
            "latest_executor_evidence",
            json!({
                "task_id": "task", "backend": "test", "input_ref": evidence,
                "normalized_output_ref": evidence, "outcome_ref": evidence,
            }),
        ),
        (
            "self_review",
            json!({
                "reviewer": "fixture", "candidate_sha": "sha",
                "execution": "completed", "verdict": "pass",
            }),
        ),
        (
            "runner_job_terminal",
            json!(homeboy_core::api_jobs::RunnerJobTerminal::from_events(&[])),
        ),
        ("remote_workspace", json!("/runner/workspace")),
        ("remote_run_id", json!("remote-run")),
        (
            "cook_declaration",
            json!({"gates": 1, "publication_requested": true, "ship": false}),
        ),
        ("cook_continuation_deadline_seconds", json!(1)),
        (NOTIFICATION_ROUTE_METADATA_KEY, json!({"kind": "fixture"})),
        (RUNNER_GUARD_METADATA_KEY, json!({"kind": "fixture"})),
    ]
}

/// `stored` as it would read back with `value` under `key`.
fn with_value(stored: &AgentTaskRunRecord, key: &str, value: Value) -> AgentTaskRunRecord {
    let mut json = serde_json::to_value(stored).unwrap();
    if [NOTIFICATION_ROUTE_METADATA_KEY, RUNNER_GUARD_METADATA_KEY].contains(&key) {
        json["metadata"][key] = value;
    } else {
        json[key] = value;
    }
    serde_json::from_value(json).unwrap_or_else(|error| panic!("{key}: {error}"))
}

/// An annotation can change no sealed field, a transition kind can change only
/// the fields that list it, and a settling commit only those it owns.
#[test]
fn each_sealed_field_changes_only_in_its_own_transitions() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut record = AgentTaskRunRecord::new_queued(
        "run",
        "plan",
        store.controller_plan_path("run").display().to_string(),
        "2026-01-01T00:00:00Z",
    );
    *record.metadata_for_test() = json!({});
    store.write_record(&record).unwrap();
    let stored = store.read_record("run").unwrap();
    let before = serde_json::to_value(&stored).unwrap();

    let values = changed_values();
    assert_eq!(values.len(), SEALED_FIELDS.len());
    for (field, (key, value)) in SEALED_FIELDS.iter().zip(values) {
        assert_eq!(field.key, key);
        let prepared = with_value(&stored, key, value);

        let error = store
            .mutate_record("run", |record| {
                *record = prepared.clone();
                true
            })
            .expect_err(key);
        assert!(
            error.message.contains(field.annotation_refusal),
            "{key}: {error:?}"
        );

        for &kind in ADVANCES {
            if field.advances.contains(&kind) {
                assert_eq!(advance_refusal(kind, &stored, &prepared), None, "{key}");
                continue;
            }
            let transition = AgentTaskTransition::Advance {
                kind,
                prepared: Box::new(prepared.clone()),
            };
            let Err(AgentTaskTransitionError::Store(error)) =
                store.transition("run", stored.revision, transition)
            else {
                panic!("{} may not change {key}", kind.name());
            };
            assert!(
                error.message.contains(field.transition_refusal),
                "{} {key}: {error:?}",
                kind.name()
            );
        }

        let mut settled = prepared.clone();
        let refusal = settled.settle_sealed_fields_from(&stored);
        match field.settlement {
            Settlement::Commits => {
                assert_eq!(refusal, None, "{key}");
                assert!((field.changed)(&stored, &settled), "{key}");
            }
            // Dropped, not refused.
            Settlement::Keeps(_) if key == "runner_binding" => {
                assert_eq!(refusal, None);
                assert!(!(field.changed)(&stored, &settled));
            }
            Settlement::Keeps(_) => assert_eq!(refusal, Some(field.transition_refusal), "{key}"),
        }
    }
    assert_eq!(
        serde_json::to_value(store.read_record("run").unwrap()).unwrap(),
        before
    );
}

/// Sorts every field of [`AgentTaskRunRecord`] and returns the sealed ones.
/// The pattern has no `..`, so a new field does not compile until it is listed.
macro_rules! classify_record_fields {
    (
        sealed: [$($sealed:ident),* $(,)?],
        public: [$($public:ident),* $(,)?],
        bookkeeping: [$($bookkeeping:ident),* $(,)?] $(,)?
    ) => {{
        let _ = |record: AgentTaskRunRecord| {
            let AgentTaskRunRecord {
                $($sealed: _,)*
                $($public: _,)*
                $($bookkeeping: _,)*
            } = record;
        };
        [$(stringify!($sealed)),*]
    }};
}

/// Every record field is sealed, public or bookkeeping, and the sealed ones
/// are exactly those with a row. The two metadata keys have rows of their own.
#[test]
fn every_record_field_is_classified() {
    let sealed = classify_record_fields!(
        sealed: [
            provider_handles,
            latest_executor_evidence,
            lab_handoff,
            runner_binding,
            runner_observation,
            runner_phase,
            remote_workspace,
            remote_run_id,
            cancellation,
            execution_custody,
            detached_handoff,
            run_owners,
            cook_continuation,
            cook_continuation_deadline_seconds,
            submission,
            cook_membership,
            cook_delivery,
            cook_declaration,
            delivery_repair_base,
            cook_workspace_binding,
            cook_baseline,
            retry_lineage,
            promotion_progress,
            promotion_progress_frames,
            replacement_gate_execution,
            execution_placement_decision,
            execution_placement_outcome,
            execution_placement_transition,
            execution_placement_invalidation,
            admission_wait,
            lab_preacceptance,
            admission_wait_takeover,
            gate_replacement,
            owned_gate_jobs,
            candidate_adoption,
            landing_events,
            acceptance,
            candidate_acceptance,
            terminal_evidence,
            materialization,
            controller_record,
            cook_progress,
            provider_executions,
            workspace_identity,
            workspace_owner_lease,
            workspace_claim,
            self_review,
            candidate,
            runner_job_terminal,
        ],
        public: [
            schema,
            run_id,
            plan_id,
            revision,
            submitted_at,
            updated_at,
            plan_path,
            totals,
            tasks,
            served_models,
            steers,
            artifact_refs,
            provider_activity,
            lifecycle,
            cook_index,
            adoption_run_id,
            workspace_lifecycle_revision,
        ],
        bookkeeping: [metadata, read_base, observed_runner_job_events],
    );
    let rows: std::collections::BTreeSet<_> = SEALED_FIELDS
        .iter()
        .map(|field| field.key)
        .filter(|key| ![NOTIFICATION_ROUTE_METADATA_KEY, RUNNER_GUARD_METADATA_KEY].contains(key))
        .collect();
    assert_eq!(rows, std::collections::BTreeSet::from(sealed));
}
