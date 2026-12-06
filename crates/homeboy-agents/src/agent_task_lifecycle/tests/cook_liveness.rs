//! The live phase and stall decision status, diagnose and recover read (#19676).

use super::*;

fn gating_record(store: &AgentTaskLifecycleStore, run_id: &str) -> AgentTaskRunRecord {
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    record_promotion_gate_start_in_store(
        store,
        run_id,
        "npm test",
        PromotionGatePosition {
            ordinal: Some(2),
            total: 3,
            base_replay: true,
        },
    )
    .expect("gate start");
    // A heartbeat names no gate; the phase keeps the gate it started.
    record_promotion_progress_in_store(
        store,
        run_id,
        "gate",
        None,
        Some("gate elapsed=5000ms last-progress=100ms"),
        Some("running"),
    )
    .expect("gate heartbeat");
    store.read_record(run_id).expect("record")
}

fn progress_at(record: &AgentTaskRunRecord) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(
        record.metadata["promotion_progress"]["updated_at"]
            .as_str()
            .expect("progress timestamp"),
    )
    .expect("rfc3339")
    .with_timezone(&chrono::Utc)
}

#[test]
fn live_phase_names_the_running_gate_its_position_and_base_replay() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let record = gating_record(&store, "cook-live-gate");
    let now = progress_at(&record) + chrono::Duration::seconds(30);

    let live = cook_live_phase_at(&record, now).expect("live phase while gating");

    assert_eq!(live.phase, "gating");
    assert_eq!(live.gate.as_deref(), Some("npm test"));
    assert_eq!((live.gate_ordinal, live.gate_total), (Some(2), Some(3)));
    assert!(live.base_replay);
    assert!(
        live.summary
            .starts_with("gating: gate 2/3 npm test, base replay ("),
        "{}",
        live.summary
    );
    assert_eq!(live.idle_seconds, Some(30));
    assert_eq!(live.owner_pid, Some(std::process::id()));
    assert!(live.owner_live);
    assert!(cook_continuation_stall_at(&record, now).is_none());
}

#[test]
fn silent_live_owner_past_the_no_progress_window_is_a_stall_recover_takes_over() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let record = gating_record(&store, "cook-stalled-gate");
    let now = progress_at(&record)
        + chrono::Duration::seconds(COOK_CONTINUATION_STALL_SECONDS as i64 + 60);

    let stall = cook_continuation_stall_at(&record, now).expect("stalled continuation");

    assert_eq!(stall.reason, CookStallReason::NoProgress);
    assert_eq!(
        stall.next_action,
        "homeboy agent-task recover cook-stalled-gate"
    );
    assert!(
        stall.message.contains("gate 2/3 npm test"),
        "{}",
        stall.message
    );
    assert!(
        stall
            .message
            .contains(&format!("owner pid {}", std::process::id())),
        "{}",
        stall.message
    );
}

/// #20091: a gate whose owner died with the host never reached a verdict. Its
/// owner, recorded under an earlier boot, is dead whatever process now holds
/// its PID, so the silent gate is an interrupted, regatable candidate rather
/// than a no-progress stall charged to the gate.
#[test]
fn gate_whose_owner_died_with_the_host_is_interrupted_not_stalled() {
    if homeboy_core::process::boot_id().is_none() {
        return; // No boot evidence on this platform.
    }
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut record = gating_record(&store, "cook-rebooted-gate");
    record.set_run_owner_for_test(StoredRunOwner::current_process_on_previous_boot_for_test(
        RunOwnerRole::Promotion,
    ));
    let now = progress_at(&record)
        + chrono::Duration::seconds(COOK_CONTINUATION_STALL_SECONDS as i64 + 60);

    let live = cook_live_phase_at(&record, now).expect("live phase");
    assert!(!live.owner_live, "{live:?}");
    assert!(cook_continuation_stall_at(&record, now).is_none());
}

#[test]
fn terminal_continuation_distinguishes_pending_progress_and_stall() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let mut record = gating_record(&store, "continuation-phase");
    let start = progress_at(&record);
    record
        .metadata
        .as_object_mut()
        .unwrap()
        .remove("promotion_progress");
    record.updated_at = Some(start.to_rfc3339());
    record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Succeeded);
    for (claimed, seconds, phase, stalled) in [
        (false, 0, CookRunPhase::CandidateRecoverable, false),
        (true, 0, CookRunPhase::Continuing, false),
        (
            true,
            COOK_CONTINUATION_STALL_SECONDS + 1,
            CookRunPhase::Continuing,
            true,
        ),
    ] {
        let mut continuation = CookContinuation::claimed_by_this_process_for_test("cook");
        if !claimed {
            continuation.work.as_mut().unwrap().stage = CookContinuationStage::Pending {
                next_attempt_at: None,
                diagnostic: None,
            };
        }
        record.set_cook_continuation_for_test(Some(continuation));
        let now = start + chrono::Duration::seconds(seconds as i64);
        assert_eq!(CookRunState::of(&record).phase, phase);
        assert_eq!(cook_continuation_stall_at(&record, now).is_some(), stalled);
    }
}

#[test]
fn finished_promotion_has_no_live_gate_and_no_stall() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let record = gating_record(&store, "cook-finished-gate");
    record_promotion_progress_in_store(
        &store,
        "cook-finished-gate",
        "terminal",
        None,
        Some("promotion complete"),
        None,
    )
    .expect("terminal progress");
    let record = store.read_record(&record.run_id).expect("record");
    let later = progress_at(&record) + chrono::Duration::hours(6);

    assert!(cook_continuation_stall_at(&record, later).is_none());
    assert!(cook_live_phase_at(&record, later)
        .is_none_or(|live| live.gate.is_none() && live.phase != "gating"));
}

/// A process outside this test's process tree, so termination reaps it.
#[cfg(target_os = "linux")]
fn detached_sleep() -> u32 {
    let output = std::process::Command::new("sh")
        .args(["-c", "sleep 600 >/dev/null 2>&1 & echo $!"])
        .output()
        .expect("spawn detached sleep");
    String::from_utf8(output.stdout)
        .expect("pid")
        .trim()
        .parse()
        .expect("pid")
}

#[cfg(target_os = "linux")]
#[test]
fn recover_takes_over_a_live_owner_that_only_waits_for_admission() {
    use homeboy_control_plane_contract::{ControlPlaneAction, ControlPlaneActionAvailability};
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "admission-waiter";
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    let owner = detached_sleep();
    let identity = homeboy_core::process::process_start_identity(owner)
        .unwrap()
        .expect("owner start identity");
    let mut record = store.read_record(run_id).expect("record");
    assert_eq!(
        record.state(),
        homeboy_lifecycle_contract::RunExecutionState::Queued
    );
    let waiting_for = |minutes: i64| {
        let started = (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
        let mut wait = pending_admission_wait(
            &started,
            "runner homeboy-lab cannot accept jobs (capacity_reached)",
        );
        // The waiting Cook driver, not this test process.
        wait["owner"] = json!({"pid": owner, "start_identity": identity});
        wait
    };
    let recover = |record: &AgentTaskRunRecord| {
        lifecycle_action_eligibility(record, None)
            .actions
            .into_iter()
            .find(|entry| entry.action == ControlPlaneAction::Recover)
            .expect("recover entry")
    };

    // A fresh wait still owns its run: admission holds every transition.
    record.metadata["lab_admission_wait"] = waiting_for(1);
    assert!(admission_waiting_owner(&record).is_none());
    assert!(!CookRunState::of(&record).allows(ControlPlaneAction::Recover));

    // Past the threshold the waiting owner no longer blocks recovery.
    record.metadata["lab_admission_wait"] = waiting_for(75);
    let entry = recover(&record);
    assert_eq!(
        entry.availability,
        ControlPlaneActionAvailability::Available,
        "{}",
        entry.reason
    );
    assert!(
        entry.reason.contains(&format!("owner pid {owner}"))
            && entry.reason.contains("capacity_reached"),
        "{}",
        entry.reason
    );
    assert!(CookRunState::of(&record).allows(ControlPlaneAction::Recover));
    store.write_record(&record).expect("persist waiting owner");

    let taken = take_over_admission_waiting_owner_in_store(&store, run_id)
        .expect("take over")
        .expect("waiting owner taken over");
    assert_eq!(taken.owner_pid, owner);
    let record = store.read_record(run_id).expect("record");
    assert_ne!(
        homeboy_core::process::process_identity_state_with_start_identity(
            owner,
            None,
            Some(&identity)
        ),
        homeboy_core::process::ProcessIdentityState::Live,
        "the waiting owner is gone"
    );
    assert!(record.metadata.get("lab_admission_wait").is_none());
    assert_eq!(
        record
            .admission_wait_takeover()
            .expect("typed takeover receipt")
            .owner
            .owner_pid,
        owner
    );
    assert!(take_over_admission_waiting_owner_in_store(&store, run_id)
        .expect("idempotent")
        .is_none());
}
