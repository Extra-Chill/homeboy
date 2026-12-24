//! Compare-and-swap non-terminal writes (#15718, step 4).
//!
//! A caller-held snapshot used to be committed wholesale. The SQL guard only
//! refused `running` over a terminal row, so a stale writer silently replaced
//! any non-terminal transition committed after it read the record: a Lab
//! handoff binding, a cancellation request, provider progress.

use super::{rewrite_record_in_store, stub_lab_offload_submission};
use crate::agent_task_lifecycle::{
    record_detached_lab_run_in_store, record_lab_offload_planned_with_submission_in_store,
    recover_transport_proxy_in_store, AgentTaskLabHandoffState, AgentTaskLifecycleStore,
    DetachedLabRunRecord, LabOffloadProxyPlan, LabRecordKind, ManagedRecovery, RunnerAuthority,
    RunnerContinuationProvider, RunnerContinuationTestGuard, AGENT_TASK_TRANSITION_CONFLICT,
};
use homeboy_core::api_jobs::RunnerJobLogSnapshot;
use homeboy_core::{Error, Result};
use homeboy_lifecycle_contract::RunExecutionState;
use std::sync::Mutex;

const RUN_ID: &str = "stale-proxy-recovery";
const RUNNER_ID: &str = "homeboy-lab";
const RUNNER_JOB_ID: &str = "job-accepted-during-recovery";

fn command() -> Vec<String> {
    vec![
        "homeboy".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
    ]
}

#[test]
fn unbound_transport_proxy_cannot_fall_through_to_local_execution() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut record = crate::agent_task_lifecycle::AgentTaskRunRecord::new_queued(
        RUN_ID,
        "plan",
        store.controller_plan_path(RUN_ID).display().to_string(),
        "2026-01-01T00:00:00Z",
    );
    // A record from before the typed kind names its runner and kind only in
    // metadata; its planned runner execution still keeps it runner-owned.
    *record.metadata_for_test() = serde_json::json!({
        "kind": "lab_offload_controller_proxy",
        "runner_id": RUNNER_ID,
        "runner_job_id": RUNNER_JOB_ID,
    });
    record.runner_observation_mut().execution = Some(
        homeboy_core::runner_execution_envelope::RunnerExecutionRecord::planned(
            RUN_ID, RUNNER_ID, "daemon",
        ),
    );
    store.write_record(&record).expect("persist legacy proxy");
    let refused = || {
        let error = recover_transport_proxy_in_store(&store, RUN_ID)
            .expect_err("metadata does not grant runner authority or permit local execution");
        assert!(error.to_string().contains("homeboy agent-task recover"));
        assert_eq!(store.read_record(RUN_ID).unwrap().runner_job_id(), None);
    };
    refused();

    store
        .advance_runner_phase(RUN_ID, |record, write| {
            record.runner_phase_mut(write).kind = Some(LabRecordKind::LabOffloadControllerProxy);
            record.runner_observation_mut().execution = None;
            true
        })
        .expect("name the kind");
    refused();
}

/// The phase projection, its failure evidence and its recovery change only
/// through the typed advance; an annotation neither writes nor drops them, and
/// their old metadata names carry no authority.
#[test]
fn runner_phase_changes_only_through_its_typed_advance() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut record = crate::agent_task_lifecycle::AgentTaskRunRecord::new_queued(
        RUN_ID,
        "plan",
        store.controller_plan_path(RUN_ID).display().to_string(),
        "2026-01-01T00:00:00Z",
    );
    *record.metadata_for_test() = serde_json::json!({
        "phase": "provider_done",
        "retryable": true,
        "pre_execution_failure": {"retryable": true, "error_code": "runner.job_lost"},
    });
    store.write_record(&record).expect("persist old record");
    let old = store.read_record(RUN_ID).unwrap();
    assert_eq!(
        old.runner_phase(),
        &crate::agent_task_lifecycle::RunnerPhase::default()
    );
    assert!(!crate::agent_task_service::retryable_pre_execution_failure(
        &old
    ));

    let advanced = store
        .advance_runner_phase(RUN_ID, |record, write| {
            let phase = record.runner_phase_mut(write);
            phase.enter("materializing", "Homeboy materializing");
            phase.managed_recovery = Some(ManagedRecovery::retry(RUN_ID, "test"));
            true
        })
        .unwrap()
        .expect("typed advance commits");

    let error = store
        .mutate_record(RUN_ID, |record| {
            record.runner_phase_for_test().phase = Some("provider_done".to_string());
            true
        })
        .expect_err("an annotation cannot change the runner phase");
    assert!(
        error.message.contains("only a typed transition"),
        "{error:?}"
    );

    store
        .mutate_record(RUN_ID, |record| {
            *record.metadata_for_test() = serde_json::json!({});
            true
        })
        .expect("annotate");
    let stored = store.read_record(RUN_ID).unwrap();
    assert_eq!(stored.runner_phase(), advanced.runner_phase());
    assert_eq!(
        serde_json::to_value(&stored).unwrap()["runner_phase"],
        serde_json::json!({
            "phase": "materializing",
            "phase_activity": "Homeboy materializing",
            "managed_recovery": {
                "action": "agent_task_retry",
                "command": format!("homeboy agent-task retry {RUN_ID} --run"),
                "reason": "test",
            },
        })
    );
}

/// The runner daemon accepts the handoff while transport-proxy recovery is
/// asking the provider about the runner: another controller process binds the
/// acceptance in exactly that window.
struct AcceptsDuringAuthorityProbe {
    store: AgentTaskLifecycleStore,
    accepted: Mutex<bool>,
}

impl RunnerContinuationProvider for AcceptsDuringAuthorityProbe {
    fn runner_job_log_snapshot(
        &self,
        _runner_id: &str,
        _job_id: &str,
    ) -> Result<RunnerJobLogSnapshot> {
        Err(Error::internal_unexpected("not used by this fixture"))
    }

    fn is_runner_connected(&self, _runner_id: &str) -> bool {
        false
    }

    fn runner_authority(&self, _runner_id: &str) -> RunnerAuthority {
        let mut accepted = self.accepted.lock().expect("acceptance flag");
        if !*accepted {
            let command = command();
            record_detached_lab_run_in_store(
                &self.store,
                DetachedLabRunRecord {
                    run_id: RUN_ID,
                    runner_id: RUNNER_ID,
                    runner_job_id: RUNNER_JOB_ID,
                    remote_workspace: "/runner/workspace/repo",
                    remote_command: &command,
                },
            )
            .expect("concurrent acceptance binds the pending handoff");
            *accepted = true;
        }
        RunnerAuthority::Unknown
    }

    fn run_continuation_exec(
        &self,
        _runner_id: &str,
        _cwd: &str,
        _command: &[String],
        _run_id: &str,
    ) -> Result<i32> {
        Err(Error::internal_unexpected("not used by this fixture"))
    }
}

/// Transport-proxy recovery reads the unbound proxy, asks the provider whether
/// the runner is configured, and then commits its `reconnect required`
/// annotation. The runner accepts the handoff in between. Committing the
/// recovery's snapshot used to revert the run to `Queued` with no runner job:
/// the accepted handoff, the job identity and the running state were lost, and
/// only a later expiry or reserved-job reconciliation could notice.
#[test]
fn stale_proxy_recovery_cannot_unbind_a_concurrent_lab_handoff_acceptance() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let command = command();
    record_lab_offload_planned_with_submission_in_store(
        &store,
        LabOffloadProxyPlan {
            run_id: RUN_ID,
            runner_id: RUNNER_ID,
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
            durable_plan: None,
        },
        &stub_lab_offload_submission,
    )
    .expect("controller proxy planned before acceptance");
    drop_stub_runtime_pin(&store);
    let planned = store.read_record(RUN_ID).expect("planned proxy");
    assert_eq!(planned.state(), RunExecutionState::Queued);
    assert!(planned.runner_job_id().is_none());

    let _provider = RunnerContinuationTestGuard::install(Box::new(AcceptsDuringAuthorityProbe {
        store: AgentTaskLifecycleStore::new(context.path_roots()),
        accepted: Mutex::new(false),
    }));
    let recovery = recover_transport_proxy_in_store(&store, RUN_ID);

    let stored = store.read_record(RUN_ID).expect("stored record");
    assert_eq!(
        stored.state(),
        RunExecutionState::Running,
        "lost update: a stale recovery snapshot reverted the accepted handoff's running state"
    );
    assert_eq!(stored.runner_job_id(), Some(RUNNER_JOB_ID));
    assert_eq!(
        stored.lab_handoff().map(|handoff| handoff.state),
        Some(AgentTaskLabHandoffState::Accepted)
    );
    // The recovery decided from a record that no longer exists, so it commits
    // nothing and reports the conflict.
    let error = recovery.expect_err("stale recovery is refused");
    assert_eq!(
        error.details["reason_code"],
        serde_json::json!(AGENT_TASK_TRANSITION_CONFLICT)
    );
}

/// The stub admission pins no real controller runtime; recovery and
/// cancellation validate the pin, so these fixtures carry none.
fn drop_stub_runtime_pin(store: &AgentTaskLifecycleStore) {
    rewrite_record_in_store(store, RUN_ID, |record| {
        if let Some(metadata) = record.metadata_for_test().as_object_mut() {
            metadata.remove(homeboy_core::controller_runtime::CONTROLLER_RUNTIME_METADATA_KEY);
        }
    })
    .expect("drop the stub runtime pin");
}

// --- The fence itself -------------------------------------------------------

fn planned_proxy(store: &AgentTaskLifecycleStore) {
    let command = command();
    record_lab_offload_planned_with_submission_in_store(
        store,
        LabOffloadProxyPlan {
            run_id: RUN_ID,
            runner_id: RUNNER_ID,
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
            durable_plan: None,
        },
        &stub_lab_offload_submission,
    )
    .expect("controller proxy planned");
}

#[test]
fn exhausted_transition_conflicts_are_retryable_controller_failures() {
    use crate::agent_task_lifecycle::{AgentTaskTransitionConflict, AgentTaskTransitionError};

    let error: Error = AgentTaskTransitionError::Conflict(AgentTaskTransitionConflict {
        run_id: RUN_ID.to_string(),
        expected_revision: 25,
        actual_revision: 26,
        actual_state: Some(RunExecutionState::Running),
        transition: "annotate",
    })
    .into();
    assert!(super::super::failure_recording::pre_execution_failure_is_retryable(&error));
    assert_eq!(
        super::super::failure_recording::pre_execution_failure_classification(&error),
        crate::agent_task::AgentTaskFailureClassification::ExecutionFailed,
    );
}

/// A typed advance from a stale snapshot rebases onto a concurrent progress
/// write that won the CAS.
#[test]
fn a_stale_handoff_binding_preserves_concurrent_progress() {
    use crate::agent_task_lifecycle::{set_run_state, AgentTaskAdvance};

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    planned_proxy(&store);
    let mut snapshot = store.read_record(RUN_ID).expect("snapshot");
    snapshot.metadata_for_test()["controller_annotation"] = serde_json::json!("kept");
    snapshot.set_lab_handoff(
        &crate::agent_task_lifecycle::SealedWrite::for_test(),
        Some(
            crate::agent_task_lifecycle::AgentTaskLabHandoff::pending(
                RUNNER_ID,
                "2026-11-11T00:00:00Z".to_string(),
                "2999-01-01T00:00:00Z".to_string(),
            )
            .accepted(RUNNER_JOB_ID, "2026-11-11T00:05:00Z".to_string()),
        ),
    );
    set_run_state(&mut snapshot, RunExecutionState::Running);
    store
        .mutate_record(RUN_ID, |record| {
            record.metadata_for_test()["heartbeat"] = serde_json::json!("concurrent");
            true
        })
        .expect("concurrent annotate");
    store
        .advance_record(&mut snapshot, AgentTaskAdvance::BindLabHandoff, |_, _| {
            Ok(())
        })
        .expect("stale transition rebases");
    let stored = store.read_record(RUN_ID).expect("committed");
    assert_eq!(stored.metadata()["heartbeat"], "concurrent");
    assert_eq!(stored.metadata()["controller_annotation"], "kept");
    assert_eq!(snapshot, stored);
    assert_eq!(stored.state(), RunExecutionState::Running);
    assert_eq!(stored.runner_job_id(), Some(RUNNER_JOB_ID));
}

/// Binding requires a running record with an accepted job.
#[test]
fn binding_requires_acceptance() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    planned_proxy(&store);

    let mut requeued = store.read_record(RUN_ID).expect("queued proxy");
    let error = store
        .advance_record(
            &mut requeued,
            crate::agent_task_lifecycle::AgentTaskAdvance::BindLabHandoff,
            |_, _| Ok(()),
        )
        .expect_err("binding requires a running, accepted runner job");
    assert!(
        error.message.contains("binding a Lab handoff"),
        "{}",
        error.message
    );

    let stored = store.read_record(RUN_ID).expect("stored");
    assert_eq!(stored.state(), RunExecutionState::Queued);
    assert!(stored.lab_handoff().is_none());
}

/// The sealed Cook fields (#19768) change only through their own typed
/// transition. A different advance refuses the change.
#[test]
fn sealed_cook_fields_change_only_through_their_own_transition() {
    use crate::agent_task_lifecycle::{
        AgentTaskAdvance, AgentTaskRunRecord, CookContinuation, CookContinuationScheduler,
        DetachedAdmission, DetachedHandoff,
    };
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    planned_proxy(&store);
    rewrite_record_in_store(&store, RUN_ID, |record| {
        record.set_detached_handoff_for_test(Some(DetachedHandoff::new(
            DetachedAdmission::PreSupervisor,
        )));
    })
    .expect("seed a detached admission");

    let continuation = CookContinuation {
        work: None,
        scheduler: Some(CookContinuationScheduler::AwaitingArtifactProjection {
            reason: "pending".into(),
        }),
    };
    type Change = Box<dyn Fn(&mut AgentTaskRunRecord)>;
    let cases: [(&str, Change, AgentTaskAdvance, AgentTaskAdvance); 5] = [
        (
            "detached admission",
            Box::new(|record| {
                record.set_detached_handoff_for_test(Some(DetachedHandoff::new(
                    DetachedAdmission::StepAdmitted,
                )))
            }),
            AgentTaskAdvance::DetachedHandoff,
            AgentTaskAdvance::CookContinuation,
        ),
        (
            "the Cook continuation",
            Box::new(move |record| {
                record.set_cook_continuation_for_test(Some(continuation.clone()))
            }),
            AgentTaskAdvance::CookContinuation,
            AgentTaskAdvance::DetachedHandoff,
        ),
        (
            "the Cook baseline",
            Box::new(|record| record.set_cook_baseline_for_test(Some(Default::default()))),
            AgentTaskAdvance::CookBaseline,
            AgentTaskAdvance::CookWorkspace,
        ),
        (
            "the retry lineage",
            Box::new(|record| record.set_retry_lineage_for_test(Some(Default::default()))),
            AgentTaskAdvance::RetryLineage,
            AgentTaskAdvance::CookBaseline,
        ),
        (
            "the submission",
            Box::new(|record| {
                record.submission_for_test().controller_identity = "another build".into()
            }),
            AgentTaskAdvance::BindSubmission,
            AgentTaskAdvance::CookMembership,
        ),
    ];
    for (field, change, owner, other) in cases {
        let mut prepared = store.read_record(RUN_ID).expect("stored");
        change(&mut prepared);
        store
            .advance_record(&mut prepared.clone(), other, |_, _| Ok(()))
            .expect_err("another transition cannot change a sealed field");
        store
            .advance_record(&mut prepared, owner, |_, _| Ok(()))
            .unwrap_or_else(|error| panic!("{field}: {}", error.message));
        let stored = store.read_record(RUN_ID).expect("stored");
        assert_eq!(
            stored.detached_handoff(),
            prepared.detached_handoff(),
            "{field}"
        );
        assert_eq!(
            stored.cook_continuation(),
            prepared.cook_continuation(),
            "{field}"
        );
        assert_eq!(stored.cook_baseline(), prepared.cook_baseline(), "{field}");
        assert_eq!(stored.retry_lineage(), prepared.retry_lineage(), "{field}");
        assert_eq!(stored.submission(), prepared.submission(), "{field}");
    }
}

#[test]
fn sealed_attempt_fields_survive_later_annotations() {
    use crate::agent_task_lifecycle::{
        AgentTaskAdvance::*, AgentTaskLabHandoff, AgentTaskRunRecord, ExecutionPlacementSource,
        ExecutionSupervisor, LabPreacceptanceReceipt, LabPreacceptanceState, RunOwnerRole,
        SealedWrite,
    };
    use homeboy_lab_contract::{ExecutionPlacementDecision, ExecutionPlacementIdentity, Placement};

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    planned_proxy(&store);
    let decision = ExecutionPlacementDecision::controller_local(
        "fixture",
        "v1",
        ExecutionPlacementIdentity {
            repository: "fixture/repo".into(),
            workspace: "fixture".into(),
            task: "task".into(),
            candidate: None,
            base: None,
        },
        Placement::Local,
    );
    type Change<'a> = Box<dyn Fn(&mut AgentTaskRunRecord, &SealedWrite) + 'a>;
    let cases: [(_, _, Change<'_>); 5] = [
        (
            "execution_custody",
            InheritExecutionSupervisor,
            Box::new(|record, write| {
                record.execution_custody_mut(write).supervisor =
                    Some(ExecutionSupervisor::Inherited {
                        job_id: RUNNER_JOB_ID.into(),
                    });
            }),
        ),
        (
            "lab_handoff",
            PendLabHandoff,
            Box::new(|record, write| {
                record.set_lab_handoff(
                    write,
                    Some(AgentTaskLabHandoff::pending(
                        RUNNER_ID,
                        "2026-10-12T00:00:00Z".into(),
                        "2999-01-01T00:00:00Z".into(),
                    )),
                );
            }),
        ),
        (
            "execution_placement_decision",
            ExecutionPlacement,
            Box::new(|record, write| {
                assert!(record.adopt_execution_placement(
                    write,
                    decision.clone(),
                    ExecutionPlacementSource::Submission
                ));
            }),
        ),
        (
            "lab_preacceptance",
            ExecutionPlacement,
            Box::new(|record, write| {
                record.set_lab_preacceptance(
                    write,
                    Some(LabPreacceptanceReceipt {
                        state: LabPreacceptanceState::Ready,
                        decision: decision.clone(),
                        runner_id: RUNNER_ID.into(),
                        run_id: RUN_ID.into(),
                        error_code: None,
                        fallback: None,
                    }),
                );
            }),
        ),
        (
            "run_owners",
            PromotionProgress,
            Box::new(|record, write| {
                record.hand_run_owner_to_current_process(write, RunOwnerRole::Promotion);
            }),
        ),
    ];
    for (field, kind, change) in cases {
        let read_field =
            |record: &AgentTaskRunRecord| serde_json::to_value(record).unwrap()[field].clone();
        let before = read_field(&store.read_record(RUN_ID).unwrap());
        store
            .advance_when(RUN_ID, kind, |record, write| {
                change(record, write);
                true
            })
            .unwrap()
            .expect(field);
        let after = read_field(&store.read_record(RUN_ID).unwrap());
        assert_ne!(before, after, "{field}");
        let annotated = store
            .mutate_record(RUN_ID, |record| {
                assert_eq!(read_field(record), after, "{field}");
                record.metadata_for_test()["test_annotation"] = serde_json::json!(field);
                true
            })
            .expect("commit annotation")
            .expect("annotation changed the record");
        assert_eq!(annotated.metadata()["test_annotation"], field);
        assert_eq!(
            read_field(&store.read_record(RUN_ID).unwrap()),
            after,
            "{field}"
        );
    }
}

/// The runner may accept a Lab handoff after its acceptance deadline expired
/// and cancelled the run. Whatever that late acceptance commits, the expiry's
/// `run.cancelled` receipt is immutable and every view of the run agrees: the
/// lifecycle read, `runs.status` and the active-run SQL report one state, and
/// only a `Cancelled` record carries cancellation provenance. A later operator
/// cancellation reuses the receipt's first cause instead of colliding with it.
#[test]
fn a_late_lab_acceptance_after_expiry_keeps_the_receipt_and_every_view_agreeing() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    planned_proxy(&store);
    drop_stub_runtime_pin(&store);
    let mut pending = store.read_record(RUN_ID).expect("queued proxy");
    pending.set_lab_handoff(
        &crate::agent_task_lifecycle::SealedWrite::for_test(),
        Some(crate::agent_task_lifecycle::AgentTaskLabHandoff::pending(
            RUNNER_ID,
            "1999-12-31T23:00:00Z".to_string(),
            "2000-01-01T00:00:00Z".to_string(),
        )),
    );
    store
        .advance_record(
            &mut pending,
            crate::agent_task_lifecycle::AgentTaskAdvance::PendLabHandoff,
            |_, _| Ok(()),
        )
        .expect("publish a handoff whose acceptance deadline has passed");
    assert!(
        crate::agent_task_lifecycle::expire_unaccepted_lab_handoff_in_store(&store, RUN_ID)
            .expect("expire the handoff")
    );
    let expired = store.read_record(RUN_ID).expect("expired");
    assert_eq!(expired.state(), RunExecutionState::Cancelled);
    let provenance = expired
        .cancellation()
        .unwrap()
        .provenance
        .as_ref()
        .unwrap()
        .clone();
    assert!(provenance.is_object(), "{:?}", expired.metadata);
    let run = homeboy_control_plane_contract::RunId::new(RUN_ID).unwrap();
    let receipt = || {
        store
            .open_observation_readonly()
            .unwrap()
            .durable_control_plane_event(&run, "run.cancelled")
            .unwrap()
    };
    let original = receipt().expect("the expiry cancellation minted a receipt");
    assert_eq!(original.data["provenance"], provenance);

    let command = command();
    record_detached_lab_run_in_store(
        &store,
        DetachedLabRunRecord {
            run_id: RUN_ID,
            runner_id: RUNNER_ID,
            remote_workspace: "/runner/workspace/repo",
            runner_job_id: RUNNER_JOB_ID,
            remote_command: &command,
        },
    )
    .expect("the runner's late acceptance is answered");

    let bound = store
        .read_record(RUN_ID)
        .expect("after the late acceptance");
    let row = store
        .open_observation_readonly()
        .unwrap()
        .get_run(RUN_ID)
        .unwrap()
        .expect("stored row");
    assert_eq!(
        row.metadata_json["agent_task_run"]["state"],
        serde_json::json!(bound.state()),
        "the lifecycle read and the active-run SQL agree"
    );
    assert_eq!(
        row.status == "running",
        !bound.state().is_terminal(),
        "the lifecycle read and `runs.status` agree"
    );
    assert_eq!(
        bound
            .cancellation()
            .and_then(|c| c.provenance.as_ref())
            .is_some(),
        bound.state() == RunExecutionState::Cancelled,
        "only a cancelled record carries cancellation provenance"
    );
    assert_eq!(
        receipt(),
        Some(original.clone()),
        "the receipt is immutable"
    );

    let _provider = RunnerContinuationTestGuard::install(Box::new(RemovedRunner));
    let cancelled = crate::agent_task_lifecycle::cancel_run_in_store(
        &store,
        RUN_ID,
        Some("operator requested stop"),
    )
    .expect("operator cancellation converges");
    assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
    assert_eq!(
        cancelled
            .cancellation()
            .unwrap()
            .provenance
            .as_ref()
            .unwrap(),
        &provenance,
        "the operator cancellation reuses the receipt's first cause"
    );
    assert_eq!(receipt(), Some(original), "no second receipt is minted");
}

/// A runner whose authority was removed has no remote job left to cancel, so
/// cancellation of its run completes locally.
struct RemovedRunner;

impl RunnerContinuationProvider for RemovedRunner {
    fn runner_job_log_snapshot(
        &self,
        _runner_id: &str,
        _job_id: &str,
    ) -> Result<RunnerJobLogSnapshot> {
        Err(Error::internal_unexpected("not used by this fixture"))
    }

    fn is_runner_connected(&self, _runner_id: &str) -> bool {
        false
    }

    fn runner_authority(&self, _runner_id: &str) -> RunnerAuthority {
        RunnerAuthority::Removed
    }

    fn run_continuation_exec(
        &self,
        _runner_id: &str,
        _cwd: &str,
        _command: &[String],
        _run_id: &str,
    ) -> Result<i32> {
        Err(Error::internal_unexpected("not used by this fixture"))
    }
}
