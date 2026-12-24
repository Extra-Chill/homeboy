//! Detached admission transitions and the persisted authority read by liveness.

use super::*;
use CookHandoffEvent::{Admit, Claim, Complete, Expire, Fail, FailClaimed, Reserve, Supervise};
use RunExecutionState::{Cancelled, Failed, Queued, Running, Succeeded};

#[test]
fn detached_handoff_authority_table() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let now = chrono::Utc::now();
    let pid = std::process::id();
    let identity = homeboy_core::process::process_start_identity(pid)
        .unwrap()
        .unwrap();
    let placeholder = DetachedHandoff::new(DetachedAdmission::PreSupervisor);
    let mut expired = placeholder.clone();
    expired.launcher_id = Some("l1".into());
    expired.deadline = Some(now - chrono::Duration::seconds(1));
    let mut live = expired.clone();
    live.launcher = Some(ProcessOwner {
        pid,
        start_identity: Some(identity.clone()),
        boot_id: None,
    });
    let mut unverified = expired.clone();
    unverified.launcher = Some(ProcessOwner {
        pid,
        start_identity: None,
        boot_id: None,
    });
    unverified.deadline = Some(now + chrono::Duration::seconds(1));
    let mut admitted = expired.clone();
    admitted.admission = DetachedAdmission::StepAdmitted;
    admitted.supervisor_job_id = Some("job".into());
    let mut bound = admitted.clone();
    bound.admission = DetachedAdmission::Supervising;
    bound.child = live.launcher.clone();
    let mut published = bound.clone();
    published.admission = DetachedAdmission::Materialized;
    published.attempt_run_id = Some("a1".into());
    let mut attached = DetachedHandoff::new(DetachedAdmission::ChildAttached);
    attached.child = live.launcher.clone();
    let supervised = DetachedHandoff::new(DetachedAdmission::Supervising);
    let mut reserved = supervised.clone();
    reserved.materializing_attempt_run_id = Some("a1".into());
    let mut materialized = DetachedHandoff::new(DetachedAdmission::Materialized);
    materialized.attempt_run_id = Some("a1".into());
    let failed = DetachedHandoff::new(DetachedAdmission::Failed {
        reason: "exited".into(),
        boundary: DetachedFailureBoundary::Launch,
    });
    let supervise = Supervise("l1", pid, &identity, "job");
    let rows = [
        // Stored state, handoff, observed live, event, accepted.
        (Queued, None, false, Claim("l1"), false),
        (Queued, Some(&placeholder), false, Claim("l1"), true),
        (Queued, Some(&expired), false, Claim("l2"), true),
        (Queued, Some(&live), true, Claim("l2"), false),
        (Queued, Some(&unverified), true, Admit("l1", "job"), true),
        (
            Queued,
            Some(&unverified),
            true,
            FailClaimed("l2", "gone"),
            false,
        ),
        (Running, Some(&admitted), true, supervise, true),
        (
            Running,
            Some(&admitted),
            true,
            FailClaimed("l1", "gone"),
            false,
        ),
        // The step's child can record before its launcher does (#21192).
        (Queued, Some(&admitted), true, Admit("l1", "job"), true),
        (Queued, Some(&admitted), true, Admit("l1", "other"), false),
        (Queued, Some(&bound), true, Admit("l1", "job"), true),
        (Queued, Some(&bound), true, Admit("l2", "job"), false),
        (Queued, Some(&bound), true, Admit("l1", "other"), false),
        (Running, Some(&published), true, Admit("l1", "job"), true),
        (Cancelled, Some(&bound), true, Admit("l1", "job"), true),
        (Cancelled, Some(&live), true, Admit("l1", "job"), false),
        (Running, Some(&attached), true, Reserve("a1"), true),
        (Running, Some(&supervised), true, Reserve("a1"), true),
        (Running, Some(&reserved), true, Reserve("a1"), true),
        (Running, Some(&reserved), true, Reserve("a2"), false),
        (Running, Some(&reserved), true, Complete("a1"), true),
        (Running, Some(&reserved), true, Fail("gone"), true),
        (Cancelled, Some(&supervised), true, Expire("lapsed"), false),
        (Running, Some(&materialized), true, Reserve("a2"), true),
        (Succeeded, Some(&materialized), false, Reserve("a2"), true),
        (Succeeded, Some(&materialized), false, Complete("a1"), false),
        (Failed, Some(&failed), false, Claim("l2"), true),
    ];
    for (state, handoff, live, event, accepted) in rows {
        let mut record = AgentTaskRunRecord::new_queued("cook", "plan", "/plan", now.to_rfc3339());
        record.set_state_for_test(state);
        record.set_detached_handoff_for_test(handoff.cloned());
        // An old in-flight row may still carry the retired key, but it affords no custody.
        if handoff.is_none() {
            record.metadata_for_test()["detached_cook_handoff"] =
                json!({"cook_id": "cook", "admission_state": "supervising"});
        }
        let restored = serde_json::from_value(serde_json::to_value(&record).unwrap()).unwrap();
        assert_eq!(
            detached_cook_admission_is_live(&restored, now),
            live,
            "{state:?} {handoff:?}"
        );
        assert_eq!(
            cook_handoff_event_admits(&store, "cook", &restored, event),
            accepted,
            "{state:?} {handoff:?} {event:?}"
        );
        assert_eq!(restored.detached_handoff(), handoff);
        // An accepted late admission returns the stored record unchanged.
        if matches!(event, Admit(..))
            && handoff.is_some_and(|stored| stored.admission != DetachedAdmission::PreSupervisor)
        {
            store.write_record(&restored).unwrap();
            let before = store.read_record("cook").unwrap();
            assert_eq!(
                (before.state(), before.detached_handoff()),
                (state, handoff)
            );
            let applied = apply_cook_handoff_event(&store, "cook", event);
            assert_eq!(applied.is_ok(), accepted, "{state:?} {handoff:?} {event:?}");
            let after = store.read_record("cook").unwrap();
            for record in applied.iter().chain([&after]) {
                assert_eq!(
                    serde_json::to_value(record).unwrap(),
                    serde_json::to_value(&before).unwrap()
                );
            }
        }
    }
}

/// The typed unmaterialized admission alone decides liveness, orphan requeue
/// and reclaim; the run metadata carries no copy of it.
#[test]
fn unmaterialized_admission_authority_table() {
    use UnmaterializedAdmissionState::{
        BlockedRunnerStale, BlockedRunnerUnavailable, Materializing, PreparingInputs,
        Queued as AdmissionQueued,
    };
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let now = chrono::Utc::now();
    let failed = DetachedAdmission::Failed {
        reason: "exited".into(),
        boundary: DetachedFailureBoundary::Launch,
    };
    let unmaterialized = DetachedAdmission::Unmaterialized;
    let rows = [
        // Run state, phase, sub-state, reserved attempt, live, orphaned, reclaimable.
        (
            Queued,
            &unmaterialized,
            PreparingInputs,
            None,
            true,
            false,
            false,
        ),
        (
            Queued,
            &unmaterialized,
            AdmissionQueued,
            None,
            true,
            false,
            false,
        ),
        (
            Queued,
            &unmaterialized,
            BlockedRunnerUnavailable,
            None,
            true,
            false,
            false,
        ),
        (
            Queued,
            &unmaterialized,
            BlockedRunnerStale,
            None,
            true,
            false,
            false,
        ),
        (
            Queued,
            &unmaterialized,
            Materializing,
            None,
            false,
            false,
            false,
        ),
        (
            Queued,
            &unmaterialized,
            Materializing,
            Some("a1"),
            true,
            false,
            false,
        ),
        (
            Running,
            &unmaterialized,
            AdmissionQueued,
            None,
            false,
            true,
            false,
        ),
        (
            Running,
            &unmaterialized,
            Materializing,
            Some("a1"),
            true,
            false,
            false,
        ),
        (Failed, &failed, AdmissionQueued, None, false, false, false),
    ];
    for (state, phase, sub_state, reserved, live, orphaned, reclaimable) in rows {
        let mut record = AgentTaskRunRecord::new_queued("cook", "plan", "/plan", now.to_rfc3339());
        record.set_state_for_test(state);
        record.set_unmaterialized_admission_for_test(sub_state, "waiting", json!({}));
        let handoff = record.detached_handoff_for_test();
        handoff.admission = phase.clone();
        handoff.materializing_attempt_run_id = reserved.map(str::to_string);
        record.set_current_execution_intent_for_test("intent-1");
        let label = format!("{state:?} {phase:?} {sub_state:?} {reserved:?}");

        let wire = serde_json::to_value(&record).unwrap();
        assert_eq!(
            wire["detached_handoff"]["unmaterialized"]["state"],
            sub_state.as_str(),
            "{label}"
        );
        assert!(wire["metadata"]
            .get("unmaterialized_cook_admission")
            .is_none());
        let restored: AgentTaskRunRecord = serde_json::from_value(wire).unwrap();
        assert_eq!(
            restored
                .unmaterialized_admission()
                .map(|admission| admission.state),
            Some(sub_state),
            "{label}"
        );
        assert_eq!(
            detached_cook_admission_is_live(&restored, now),
            live,
            "{label}"
        );
        assert_eq!(
            has_orphaned_unmaterialized_cook_admission(&restored),
            orphaned,
            "{label}"
        );
        assert_eq!(
            cook_handoff_event_admits(&store, "cook", &restored, Claim("l1")),
            reclaimable,
            "{label}"
        );
    }
}
