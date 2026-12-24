//! Compare-and-swap terminal transitions (#15718, step 2a).
//!
//! A stale writer that is *itself* terminal must not replace a concurrent
//! terminal decision wholesale; these tests pin the compare-and-swap that
//! refuses it.

use super::{succeeded_aggregate, test_plan};
use crate::agent_task_lifecycle::terminal_transition::TerminalRecordCommit;
use crate::agent_task_lifecycle::{
    apply_aggregate_transition_in_store, set_run_state, AgentTaskAdvance,
    AgentTaskAggregateTransition, AgentTaskLifecycleStore, AgentTaskRunRecord, AgentTaskTransition,
    AgentTaskTransitionError, RunExecutionState, AGENT_TASK_ILLEGAL_TRANSITION,
};
use homeboy_core::run_lifecycle_record::RunLifecycleRecord;
use serde_json::json;

const RUN_ID: &str = "stale-terminal-writer";

fn running_record(store: &AgentTaskLifecycleStore) -> AgentTaskRunRecord {
    let plan = test_plan();
    let mut record: AgentTaskRunRecord = serde_json::from_value(json!({
        "schema": crate::agent_task_lifecycle::records::schemas::RUN,
        "run_id": RUN_ID,
        "plan_id": plan.plan_id,
        "state": "queued",
        "submitted_at": "2026-10-09T00:00:00Z",
        "plan_path": store.controller_plan_path(RUN_ID).display().to_string(),
        "metadata": { "store_marker": "base" },
    }))
    .expect("decode minimal run record");
    record.lifecycle = RunLifecycleRecord::with_execution_state(RunExecutionState::Queued);
    set_run_state(&mut record, RunExecutionState::Running);
    record
}

/// Writer A terminalizes the run as `Failed` with a controller failure. Writer
/// B read the same running snapshot first, then projects a successful terminal
/// aggregate from it. Both writes carry a terminal status, so the old SQL guard
/// let B silently replace A's state and failure evidence.
#[test]
fn stale_terminal_projection_cannot_overwrite_a_concurrent_terminal_failure() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    store
        .write_controller_plan(RUN_ID, &plan)
        .expect("write controller plan");
    store
        .write_record(&running_record(&store))
        .expect("commit running record");

    // Both writers observe the same running snapshot.
    let mut writer_b = store.read_record(RUN_ID).expect("writer B reads");
    assert_eq!(writer_b.state(), RunExecutionState::Running);

    // Writer A terminalizes first.
    store
        .rewrite_record_for_test(RUN_ID, |record| {
            record.controller_record_for_test().failure = Some(
                crate::agent_task_lifecycle::CookControllerFailure::new(json!({
                    "reason": "writer A: provider exited with a controller failure",
                })),
            );
            set_run_state(record, RunExecutionState::Failed);
            record.updated_at = Some("2026-10-09T00:00:01Z".to_string());
        })
        .expect("writer A terminalizes");

    // Writer B projects its terminal aggregate from the stale snapshot.
    let aggregate = succeeded_aggregate(&plan);
    let outcome = apply_aggregate_transition_in_store(
        &store,
        AgentTaskAggregateTransition {
            record: &mut writer_b,
            plan: &plan,
            aggregate: &aggregate,
        },
    );

    let stored = store.read_record(RUN_ID).expect("read settled record");
    assert_eq!(
        stored.state(),
        RunExecutionState::Failed,
        "lost update: a stale terminal writer replaced writer A's terminal state"
    );
    assert_eq!(
        stored.controller_failure().unwrap().diagnostic["reason"],
        "writer A: provider exited with a controller failure",
        "lost update: writer A's terminal failure evidence was erased"
    );
    let error = outcome.expect_err("the stale terminal projection must be refused");
    assert!(
        format!("{error:?}").contains("agent_task_transition_conflict"),
        "stale writer must surface a typed transition conflict: {error:?}"
    );
}

fn seeded(context: &homeboy_core::test_support::HermeticTestContext) -> AgentTaskLifecycleStore {
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    store
        .write_controller_plan(RUN_ID, &test_plan())
        .expect("write controller plan");
    store
        .write_record(&running_record(&store))
        .expect("commit running record");
    store
}

fn failed_with(reason: &str) -> AgentTaskTransition {
    AgentTaskTransition::Terminate {
        outcome: RunExecutionState::Failed,
        metadata: vec![(
            crate::agent_task_lifecycle::RunAnnotation::FinalizationError,
            json!(reason),
        )],
    }
}

fn transition_events(store: &AgentTaskLifecycleStore) -> Vec<serde_json::Value> {
    let run = homeboy_control_plane_contract::RunId::new(RUN_ID).unwrap();
    store
        .open_observation_initialized()
        .unwrap()
        .control_plane_event_stream(&run)
        .unwrap()
        .unwrap_or_default()
        .into_iter()
        .filter(|event| event.kind == "run.transitioned")
        .map(|event| event.data)
        .collect()
}

#[test]
fn every_write_bumps_the_store_owned_revision() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let first = store.read_record(RUN_ID).unwrap();
    assert_eq!(first.revision, 1);
    // A legacy whole-record write bumps too, whatever revision it carried.
    let mut stale = first.clone();
    stale.revision = 41;
    stale.metadata_for_test()["progress"] = json!("legacy write");
    store.write_record(&stale).unwrap();
    assert_eq!(store.read_record(RUN_ID).unwrap().revision, 2);
    store
        .mutate_record(RUN_ID, |record| {
            record.metadata_for_test()["progress"] = json!("mutation");
            true
        })
        .unwrap();
    assert_eq!(store.read_record(RUN_ID).unwrap().revision, 3);
}

#[test]
fn transition_commits_at_the_expected_revision_and_records_one_event() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let current = store.read_record(RUN_ID).unwrap();

    let committed = store
        .transition(RUN_ID, current.revision, failed_with("provider exited"))
        .expect("current revision commits");

    assert_eq!(committed.state(), RunExecutionState::Failed);
    assert_eq!(committed.revision, current.revision + 1);
    assert_eq!(
        committed.metadata()["finalization_error"],
        "provider exited"
    );
    assert_eq!(committed.metadata()["store_marker"], "base");
    assert_eq!(
        committed.lifecycle.execution.state,
        RunExecutionState::Failed
    );
    let events = transition_events(&store);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["transition"], "terminate");
    assert_eq!(events[0]["from"], "running");
    assert_eq!(events[0]["to"], "failed");
    assert_eq!(events[0]["revision"], committed.revision);
    // The transition is an audit record, not telemetry: it is kept outside the
    // bounded progress window.
    let run = homeboy_control_plane_contract::RunId::new(RUN_ID).unwrap();
    let durable = store
        .open_observation_initialized()
        .unwrap()
        .durable_control_plane_event(&run, "run.transitioned")
        .unwrap()
        .expect("run.transitioned outlives progress-event pruning");
    assert_eq!(durable.data["revision"], committed.revision);
}

/// Only a key this build does not name can be lost by typing the writes: an
/// old run, or one written by a newer build, must keep all of its metadata.
#[test]
fn a_rewritten_run_keeps_stored_keys_it_does_not_know() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let unknown = json!({ "written_by": "another build", "entries": [1, null] });
    store
        .mutate_record(RUN_ID, |record| {
            record.metadata_for_test()["unknown_to_this_build"] = unknown.clone();
            true
        })
        .unwrap();
    store
        .mutate_record(RUN_ID, |record| {
            record.annotate(
                crate::agent_task_lifecycle::RunAnnotation::CookGateOverlapWarning,
                json!({ "policy": "warn" }),
            );
            true
        })
        .unwrap();
    let current = store.read_record(RUN_ID).unwrap();
    store
        .transition(RUN_ID, current.revision, failed_with("provider exited"))
        .unwrap();

    let stored = store.read_record(RUN_ID).unwrap();
    assert_eq!(stored.state(), RunExecutionState::Failed);
    assert_eq!(
        serde_json::to_value(&stored).unwrap()["metadata"],
        json!({
            "store_marker": "base",
            "unknown_to_this_build": unknown,
            "cook_gate_overlap_warning": { "policy": "warn" },
            "finalization_error": "provider exited",
        })
    );
}

#[test]
fn stale_transition_is_a_typed_conflict_and_writes_nothing() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let stale = store.read_record(RUN_ID).unwrap();
    store
        .transition(RUN_ID, stale.revision, failed_with("writer A"))
        .expect("writer A commits");
    let winner = store.read_record(RUN_ID).unwrap();

    let error = store
        .transition(
            RUN_ID,
            stale.revision,
            AgentTaskTransition::Terminate {
                outcome: RunExecutionState::Succeeded,
                metadata: Vec::new(),
            },
        )
        .expect_err("writer B decided from a stale revision");
    match error {
        AgentTaskTransitionError::Conflict(conflict) => {
            assert_eq!(conflict.expected_revision, stale.revision);
            assert_eq!(conflict.actual_revision, winner.revision);
            assert_eq!(conflict.actual_state, Some(RunExecutionState::Failed));
            assert_eq!(conflict.transition, "terminate");
        }
        other => panic!("expected a transition conflict, got {other:?}"),
    }
    let stored = store.read_record(RUN_ID).unwrap();
    assert_eq!(stored, winner, "a refused transition must write nothing");
    assert_eq!(transition_events(&store).len(), 1);
}

#[test]
fn transition_when_redecides_from_the_fresh_record_and_skips_a_terminal_run() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let committed = store
        .transition_when(RUN_ID, |record, _| {
            (!record.state().is_terminal()).then(|| failed_with("first"))
        })
        .unwrap()
        .expect("live run terminalizes");
    assert_eq!(committed.state(), RunExecutionState::Failed);
    let second = store
        .transition_when(RUN_ID, |record, _| {
            (!record.state().is_terminal()).then(|| failed_with("second"))
        })
        .unwrap();
    assert!(second.is_none(), "a terminal run is a no-op");
    assert_eq!(
        store.read_record(RUN_ID).unwrap().metadata()["finalization_error"],
        "first"
    );
}

#[test]
fn a_projection_rebases_over_live_writes_but_not_over_another_terminal_state() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let plan = test_plan();
    let aggregate = succeeded_aggregate(&plan);

    // A non-terminal write after the snapshot: the projection still commits.
    let mut snapshot = store.read_record(RUN_ID).unwrap();
    store
        .mutate_record(RUN_ID, |record| {
            record.metadata_for_test()["progress"] = json!("heartbeat");
            true
        })
        .unwrap();
    apply_aggregate_transition_in_store(
        &store,
        AgentTaskAggregateTransition {
            record: &mut snapshot,
            plan: &plan,
            aggregate: &aggregate,
        },
    )
    .expect("live intervening write rebases");
    assert_eq!(snapshot.state(), RunExecutionState::Succeeded);

    // A re-projection decided from the same terminal state also commits.
    let mut terminal = store.read_record(RUN_ID).unwrap();
    store
        .mutate_record(RUN_ID, |record| {
            record.metadata_for_test()["progress"] = json!("terminal evidence");
            true
        })
        .unwrap();
    apply_aggregate_transition_in_store(
        &store,
        AgentTaskAggregateTransition {
            record: &mut terminal,
            plan: &plan,
            aggregate: &aggregate,
        },
    )
    .expect("same-terminal re-projection rebases");
    let events = transition_events(&store);
    assert!(events
        .iter()
        .all(|event| event["transition"] == "project_aggregate"));
    assert_eq!(events.len(), 2, "{events:?}");
}

fn prepared_cancellation(snapshot: &AgentTaskRunRecord) -> AgentTaskRunRecord {
    let mut prepared = snapshot.clone();
    set_run_state(&mut prepared, RunExecutionState::Cancelled);
    prepared
}

/// `commit_terminal_record` (#15718, step 2b): a caller-held terminal record
/// rebases over an intervening live write but never over another terminal
/// decision, and a refused commit writes nothing.
#[test]
fn a_terminal_record_commit_rebases_over_live_writes_but_yields_to_a_terminal_winner() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);

    // Live intervening write: the prepared terminal record still commits.
    let snapshot = store.read_record(RUN_ID).unwrap();
    store
        .mutate_record(RUN_ID, |record| {
            record.metadata_for_test()["progress"] = json!("heartbeat");
            true
        })
        .unwrap();
    match store
        .commit_terminal_record(&prepared_cancellation(&snapshot))
        .expect("live intervening write rebases")
    {
        TerminalRecordCommit::Committed(committed) => {
            assert_eq!(committed.state(), RunExecutionState::Cancelled);
            assert_eq!(committed.revision, snapshot.revision + 2);
        }
        other => panic!("expected a commit, got {other:?}"),
    }

    // Terminal winner: the stale commit yields and writes nothing.
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let snapshot = store.read_record(RUN_ID).unwrap();
    store
        .transition(RUN_ID, snapshot.revision, failed_with("terminal winner"))
        .expect("winner commits");
    let winner = store.read_record(RUN_ID).unwrap();
    match store
        .commit_terminal_record(&prepared_cancellation(&snapshot))
        .expect("a superseded commit is not an error")
    {
        TerminalRecordCommit::Superseded(stored) => assert_eq!(stored, winner),
        other => panic!("expected the terminal winner, got {other:?}"),
    }
    assert_eq!(store.read_record(RUN_ID).unwrap(), winner);
    assert_eq!(transition_events(&store).len(), 1);
}

#[test]
fn an_annotation_cannot_replace_typed_cancellation() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let before = store.read_record(RUN_ID).unwrap();
    let error = store
        .mutate_record(RUN_ID, |record| {
            record.set_cancellation_for_test(crate::agent_task_lifecycle::RunCancellation {
                reason: Some("not a transition".into()),
                ..Default::default()
            });
            true
        })
        .expect_err("an annotation cannot replace sealed cancellation");
    assert_eq!(error.details["reason_code"], AGENT_TASK_ILLEGAL_TRANSITION);
    assert_eq!(store.read_record(RUN_ID).unwrap(), before);
}

/// Cancellation is a write invariant (#15718): a record carries
/// `cancellation_provenance` only in the commit that makes it `Cancelled`.
///
/// An annotation used to be able to stamp the provenance on a live run. The
/// write emitted the `run.cancelled` receipt and the read projection reported
/// `Cancelled`, while `runs.status` and the active-run SQL kept answering
/// `running`: reads and admission disagreed about the same run.
#[test]
fn a_cancellation_request_cannot_mint_a_cancellation_receipt() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = seeded(&context);
    let before = store.read_record(RUN_ID).unwrap().revision;
    let committed = store.advance_when(
        RUN_ID,
        AgentTaskAdvance::RequestCancellation,
        |annotated, write| {
            assert_eq!(annotated.state(), RunExecutionState::Running);
            annotated.cancellation_mut(write).provenance = Some(json!({
                "actor": "runner",
                "cause": "runner_job_cancelled",
                "reason": "runner job was cancelled",
                "timestamp": "2026-10-20T00:00:00Z",
                "recovery_action": "inspect retained runner cancellation evidence",
            }));

            true
        },
    );

    let read = store.read_record(RUN_ID).unwrap();
    let row = store
        .open_observation_readonly()
        .unwrap()
        .get_run(RUN_ID)
        .unwrap()
        .expect("stored row");
    assert_eq!(
        (
            read.state(),
            row.status.as_str(),
            &row.metadata_json["agent_task_run"]["state"]
        ),
        (RunExecutionState::Running, "running", &json!("running")),
        "the lifecycle read, `runs.status` and the active-run SQL disagree about the run"
    );
    let error = committed.expect_err("a live run cannot carry cancellation provenance");
    assert_eq!(
        error.details["reason_code"], AGENT_TASK_ILLEGAL_TRANSITION,
        "{error:?}"
    );
    assert_eq!(read.revision, before, "a refused commit writes nothing");
    assert!(read
        .cancellation()
        .and_then(|c| c.provenance.as_ref())
        .is_none());
    let run = homeboy_control_plane_contract::RunId::new(RUN_ID).unwrap();
    assert!(
        store
            .open_observation_readonly()
            .unwrap()
            .durable_control_plane_event(&run, "run.cancelled")
            .unwrap()
            .is_none(),
        "no cancellation receipt is minted for a live run"
    );
}
