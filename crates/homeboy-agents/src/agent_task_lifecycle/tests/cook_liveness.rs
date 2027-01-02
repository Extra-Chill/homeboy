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
        record
            .promotion_progress()
            .unwrap()
            .updated_at
            .as_deref()
            .expect("progress timestamp"),
    )
    .expect("rfc3339")
    .with_timezone(&chrono::Utc)
}

#[test]
fn live_phase_names_the_running_gate_its_position() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let record = gating_record(&store, "cook-live-gate");
    let now = progress_at(&record) + chrono::Duration::seconds(30);

    let live = cook_live_phase_at(&record, now).expect("live phase while gating");

    assert_eq!(live.phase, "gating");
    assert_eq!(live.gate.as_deref(), Some("npm test"));
    assert_eq!((live.gate_ordinal, live.gate_total), (Some(2), Some(3)));
    assert!(
        live.summary.starts_with("gating: gate 2/3 npm test ("),
        "{}",
        live.summary
    );
    assert_eq!(live.idle_seconds, Some(30));
    assert_eq!(live.owner_pid, Some(std::process::id()));
    assert!(live.owner_live);
    assert!(cook_continuation_stall_at(&record, now).is_none());
}

/// #20241: a long gate that keeps printing reads as active. Its durable
/// heartbeat names the time since its last output line, not its elapsed time,
/// and the continuation is not stalled however long the gate runs.
#[test]
fn chatty_long_gate_heartbeat_tracks_its_last_output_and_is_not_stalled() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-chatty-gate";
    gating_record(&store, run_id);
    let supervision = crate::agent_task_lifecycle::durable_progress_gate_supervision(
        &store,
        &crate::agent_task_gate::VerifyGateOptions::default(),
        run_id,
    );
    let heartbeat =
        |job: &str, last_progress_ms_ago| crate::agent_task_gate::AgentTaskGateLiveStatus {
            elapsed_ms: 894_909,
            runner_job_id: Some(job.into()),
            last_progress_ms_ago,
            ..Default::default()
        };

    (supervision.on_heartbeat)(&heartbeat("lab-job-1", Some(41_000))).expect("heartbeat");
    let record = store.read_record(run_id).expect("record");
    let now = progress_at(&record) + chrono::Duration::seconds(30);
    let live = cook_live_phase_at(&record, now).expect("live phase");
    assert_eq!(
        live.last_progress.as_deref(),
        Some("gate queued=unknown ran=14m54s last-progress=41000ms")
    );
    assert!(cook_continuation_stall_at(&record, now).is_none());

    // A transport that has not observed output yet does not report the
    // gate's elapsed time as its last progress.
    (supervision.on_heartbeat)(&heartbeat("lab-job-2", None)).expect("new runner job persists");
    let record = store.read_record(run_id).expect("record");
    assert_eq!(
        record.promotion_progress().unwrap().detail.as_deref(),
        Some("gate queued=unknown ran=14m54s")
    );
}

#[test]
fn an_owner_that_stops_before_admission_still_stalls() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-stalled-gate";
    gating_record(&store, run_id);
    let status = crate::agent_task_gate::AgentTaskGateLiveStatus {
        preparation_step: Some("transferring the candidate".into()),
        ..Default::default()
    };
    super::super::durable_progress::record_promotion_gate_heartbeat_in_store(
        &store, run_id, &status,
    )
    .unwrap();
    let record = store.read_record(run_id).unwrap();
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

#[test]
fn a_slow_step_before_admission_is_not_a_stall() {
    use crate::agent_task_gate::{AgentTaskGateLiveStatus, GateAdmissionWait, VerifyGateOptions};

    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-slow-preparation";
    gating_record(&store, run_id);
    let supervision = super::super::durable_progress_gate_supervision(
        &store,
        &VerifyGateOptions::default(),
        run_id,
    );
    let started =
        chrono::Utc::now() - chrono::Duration::seconds(COOK_CONTINUATION_STALL_SECONDS as i64 + 60);
    (supervision.on_heartbeat)(&AgentTaskGateLiveStatus {
        runner_job_id: Some("already-recorded".into()),
        lab_run_id: Some("lab-gate-original".into()),
        ..Default::default()
    })
    .unwrap();
    (supervision.on_heartbeat)(&AgentTaskGateLiveStatus {
        admission_wait: Some(GateAdmissionWait {
            waiting_for: "not_connected".into(),
            waiting_since: Some(started),
            next_check_at: chrono::Utc::now(),
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    store
        .advance_when(
            run_id,
            AgentTaskAdvance::PromotionProgress,
            |record, write| {
                let progress = record.promotion_progress_mut(write).unwrap();
                progress.started_at = Some(started.to_rfc3339());
                progress.updated_at = Some(started.to_rfc3339());
                true
            },
        )
        .unwrap();
    let before = store.read_record(run_id).unwrap();
    assert_eq!(
        cook_continuation_stall(&before).unwrap().reason,
        CookStallReason::NoProgress
    );

    (supervision.on_heartbeat)(&AgentTaskGateLiveStatus {
        preparation_step: Some("transferring the candidate".into()),
        ..Default::default()
    })
    .unwrap();
    let record = store.read_record(run_id).unwrap();
    let now = progress_at(&record);
    let live = cook_live_phase_at(&record, now).unwrap();
    assert_eq!(
        live.last_progress.as_deref(),
        Some("gate transferring the candidate")
    );
    assert!(live.admission_wait.is_none());
    assert!(live.continuation_elapsed_seconds.unwrap() >= COOK_CONTINUATION_STALL_SECONDS);
    // Diagnose gets its stall/recover recommendation from this shared verdict.
    assert!(cook_continuation_stall_at(&record, now).is_none());
    let progress = record.promotion_progress().unwrap();
    let previous = before.promotion_progress().unwrap();
    assert_eq!(progress.runner_job_id.as_deref(), Some("already-recorded"));
    assert_eq!(progress.gate_runner_job, previous.gate_runner_job);
    assert_eq!(progress.gate_restarts.count, 0);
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
    record.set_promotion_progress_for_test(None);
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

fn heartbeat(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    runner_job_id: Option<&str>,
    queued: bool,
) {
    super::super::durable_progress::record_promotion_gate_heartbeat_in_store(
        store,
        run_id,
        &crate::agent_task_gate::AgentTaskGateLiveStatus {
            runner_job_id: runner_job_id.map(str::to_string),
            admission_wait: queued.then(|| crate::agent_task_gate::GateAdmissionWait {
                waiting_for: "queued_for_runner_capacity".into(),
                next_check_at: chrono::Utc::now(),
                cpu_weight: None,
                weight_source: None,
                runner_id: None,
                detail: None,
                ..Default::default()
            }),
            output_tail: "running".into(),
            ..Default::default()
        },
    )
    .expect("gate heartbeat");
}

/// #20227: a pass whose wall time passed the deadline only while it waited
/// in the admission queue has spent no execution deadline, so neither the
/// verdict nor its enforcer fences it.
#[test]
fn admission_queue_time_never_spends_the_continuation_deadline() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-queued-past-deadline";
    gating_record(&store, run_id);
    // Queued for runner capacity from one minute into the pass until now.
    heartbeat(&store, run_id, Some("job-queued"), true);
    let wall = DEFAULT_COOK_CONTINUATION_DEADLINE_SECONDS as i64 + 3600;
    let started = chrono::Utc::now() - chrono::Duration::seconds(wall);
    store
        .advance_when(
            run_id,
            AgentTaskAdvance::PromotionProgress,
            |record, write| {
                let progress = record.promotion_progress_mut(write).unwrap();
                progress.started_at = Some(started.to_rfc3339());
                progress.execution_clock.queued_since =
                    Some((started + chrono::Duration::seconds(60)).to_rfc3339());
                true
            },
        )
        .expect("aged queued pass");
    let record = store.read_record(run_id).expect("record");

    let now = chrono::Utc::now();
    assert!(cook_live_phase_at(&record, now)
        .and_then(|live| live.continuation_elapsed_seconds)
        .is_some_and(|elapsed| elapsed < 120));
    assert!(cook_continuation_stall_at(&record, now).is_none());
    assert!(enforce_cook_continuation_deadline_in_store(&store, run_id)
        .expect("enforcer")
        .is_none());

    // Admission ends: the closed queued interval still never counts.
    heartbeat(&store, run_id, Some("job-queued"), false);
    let record = store.read_record(run_id).expect("record");
    assert!(
        record
            .promotion_progress()
            .unwrap()
            .execution_clock
            .queued_seconds as i64
            >= wall - 120,
        "{:?}",
        record.promotion_progress()
    );
    assert!(cook_continuation_stall_at(&record, chrono::Utc::now()).is_none());
    assert!(record.controller_failure().is_none());

    // The same wall time spent executing is past the deadline.
    let mut executing = record.clone();
    executing
        .promotion_progress_mut(&SealedWrite::for_test())
        .unwrap()
        .execution_clock = Default::default();
    let stall = cook_continuation_stall_at(&executing, chrono::Utc::now()).expect("deadline");
    assert_eq!(stall.reason, CookStallReason::DeadlineExceeded);
}

/// #20227: a gate whose runner job is replaced for the same attempt records
/// one `gate_restarted` (attempt, old job -> new job, reason), and status
/// shows the restart count and the last reason.
#[test]
fn replaced_gate_runner_job_records_one_gate_restart_status_shows() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-gate-restart";
    gating_record(&store, run_id);
    heartbeat(&store, run_id, Some("job-old"), false);
    heartbeat(&store, run_id, Some("job-old"), false);
    heartbeat(&store, run_id, Some("job-new"), true);
    heartbeat(&store, run_id, Some("job-new"), false);

    let record = store.read_record(run_id).expect("record");
    let live = cook_live_phase_at(&record, chrono::Utc::now()).expect("live phase");
    assert_eq!(live.gate_restart_count, Some(1));
    let restart = live.last_gate_restart.clone().expect("last restart");
    assert_eq!(restart["event"], "gate_restarted");
    assert_eq!(restart["attempt"], 2);
    assert_eq!(restart["old_runner_job_id"], "job-old");
    assert_eq!(restart["new_runner_job_id"], "job-new");
    assert_eq!(restart["reason"], "runner_job_replaced");
    assert!(
        live.summary.contains("gate restarted 1x") && live.summary.contains("job-old -> job-new"),
        "{}",
        live.summary
    );
    let events = logs_in_store(&store, run_id).expect("logs").events;
    let restarts = events
        .iter()
        .filter(|event| event.kind == "gate.restarted")
        .collect::<Vec<_>>();
    assert_eq!(restarts.len(), 1, "{events:?}");
    assert_eq!(
        restarts[0].data["gate_restarted"]["new_runner_job_id"],
        "job-new"
    );

    // The gate started again: its next job is a rerun of the same gate.
    record_promotion_gate_start_in_store(
        &store,
        run_id,
        "npm test",
        PromotionGatePosition {
            ordinal: Some(2),
            total: 3,
        },
    )
    .expect("gate restart");
    heartbeat(&store, run_id, Some("job-third"), false);
    let live = cook_live_phase_at(&store.read_record(run_id).unwrap(), chrono::Utc::now())
        .expect("live phase");
    assert_eq!(live.gate_restart_count, Some(2));
    let restart = live.last_gate_restart.expect("last restart");
    assert_eq!(restart["reason"], "gate_rerun");
    assert_eq!(restart["attempt"], 3);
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
        Some(AdmissionWait {
            started_at: started,
            blocker: Some("runner homeboy-lab cannot accept jobs (capacity_reached)".to_string()),
            // The waiting Cook driver, not this test process.
            owner: Some(
                serde_json::from_value(json!({"pid": owner, "start_identity": identity}))
                    .expect("owner"),
            ),
        })
    };
    let recover = |record: &AgentTaskRunRecord| {
        lifecycle_action_eligibility_fenced(record, None, false)
            .actions
            .into_iter()
            .find(|entry| entry.action == ControlPlaneAction::Recover)
            .expect("recover entry")
    };

    // A fresh wait still owns its run: admission holds every transition.
    record.set_admission_wait_for_test(waiting_for(1));
    assert!(admission_waiting_owner(&record).is_none());
    assert!(!CookRunState::of(&record).allows(ControlPlaneAction::Recover));

    // Past the threshold the waiting owner no longer blocks recovery.
    record.set_admission_wait_for_test(waiting_for(75));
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
    assert!(record.admission_wait().is_none());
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

/// A run that started executing, for a promotion to gate.
fn running_run(store: &AgentTaskLifecycleStore, run_id: &str) {
    store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    let mut record = store.read_record(run_id).expect("record");
    set_run_state(
        &mut record,
        homeboy_lifecycle_contract::RunExecutionState::Running,
    );
    store.write_record(&record).expect("running");
}

fn settle(
    store: &AgentTaskLifecycleStore,
    run_id: &str,
    outcome: homeboy_lifecycle_contract::RunExecutionState,
) {
    let record = store.read_record(run_id).expect("record");
    store
        .transition(
            run_id,
            record.revision,
            AgentTaskTransition::Terminate {
                outcome,
                metadata: Vec::new(),
            },
        )
        .expect("settle the run");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn annotating_a_finished_run_does_not_scan_processes() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "annotated-finished-run";
    running_run(&store, run_id);
    settle(&store, run_id, RunExecutionState::Succeeded);
    let before = super::super::run_processes::release_checks();
    for i in 0..3 {
        assert!(store
            .mutate_record(run_id, |record| {
                record.annotate(RunAnnotation::FinalizationError, json!(i));
                true
            })
            .unwrap()
            .is_some());
    }
    assert_eq!(super::super::run_processes::release_checks(), before);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct MarkedOrphan(u32, homeboy_core::process::ProcessStartIdentity);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl MarkedOrphan {
    fn spawn(run_id: &str) -> Self {
        let output = std::process::Command::new("sh")
            .args(["-c", "sleep 30 </dev/null >/dev/null 2>&1 & echo $!"])
            .env("HOMEBOY_RUN_ID", run_id)
            .output()
            .expect("spawn run-owned background process");
        assert!(output.status.success());
        let pid = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let identity = homeboy_core::process::process_start_identity(pid)
            .unwrap()
            .expect("background process identity");
        let orphan = Self(pid, identity);
        assert!(orphan.is_live());
        super::super::run_processes::FIXTURE_ORPHAN_PID.set(Some(pid));
        orphan
    }

    fn is_live(&self) -> bool {
        homeboy_core::process::process_identity_state_with_start_identity(
            self.0,
            None,
            Some(&self.1),
        ) == homeboy_core::process::ProcessIdentityState::Live
    }

    fn assert_released(&self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.is_live() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!self.is_live(), "run process {} was not released", self.0);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for MarkedOrphan {
    fn drop(&mut self) {
        super::super::run_processes::FIXTURE_ORPHAN_PID.set(None);
        if self.is_live() {
            unsafe { libc::kill(self.0 as libc::pid_t, libc::SIGKILL) };
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_run_that_finishes_releases_its_processes_once() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = format!("finished-run-{}", uuid::Uuid::new_v4());
    running_run(&store, &run_id);
    let orphan = MarkedOrphan::spawn(&run_id);
    let before = super::super::run_processes::release_checks();
    // The terminal edge may be committed inside an outer lifecycle transaction.
    store
        .with_store_lock(|| {
            settle(&store, &run_id, RunExecutionState::Succeeded);
            Ok(())
        })
        .unwrap();
    orphan.assert_released();
    assert_eq!(super::super::run_processes::release_checks() - before, 1);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_process_orphaned_by_a_later_gate_is_released() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = format!("later-gate-{}", uuid::Uuid::new_v4());
    running_run(&store, &run_id);
    settle(&store, &run_id, RunExecutionState::Succeeded);
    let before = super::super::run_processes::release_checks();
    let gates = crate::agent_task_gate::VerifyGateOptions::default();
    let orphan = with_durable_promotion_progress(
        &store,
        &run_id,
        durable_progress_gate_supervision(&store, &gates, &run_id),
        || {
            let supervision = crate::agent_task_promotion::active_gate_supervision().unwrap();
            (supervision.on_spawn)(std::process::id(), "background test gate")?;
            Ok(MarkedOrphan::spawn(&run_id))
        },
    )
    .unwrap();
    orphan.assert_released();
    assert_eq!(super::super::run_processes::release_checks() - before, 1);
}

/// A process id nothing holds any more.
fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn owner");
    let pid = child.id();
    child.wait().expect("reap owner");
    pid
}

fn assert_promotion_ended(store: &AgentTaskLifecycleStore, run_id: &str) {
    let record = store.read_record(run_id).expect("record");
    let progress = record.promotion_progress().unwrap();
    assert!(!progress.active, "{run_id}: {progress:?}");
    assert_eq!(record.promotion_progress().unwrap().phase, "terminal");
    assert!(
        cook_live_phase(&record).is_none(),
        "{run_id}: {:?}",
        cook_live_phase(&record)
    );
}

/// #20411: however a promotion ends, passed, failed or cancelled, its durable
/// progress stops reading active and the settled run has no live phase.
#[test]
fn ended_promotions_leave_no_active_progress_and_no_live_phase() {
    use homeboy_lifecycle_contract::RunExecutionState;
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let gates = crate::agent_task_gate::VerifyGateOptions::default();
    let stopped = |message: &str| {
        Err(homeboy_core::Error::validation_invalid_argument(
            "gate",
            message.to_string(),
            None,
            None,
        ))
    };
    for (run_id, outcome) in [
        ("promotion-passed", Ok(())),
        ("promotion-failed", stopped("gate `npm test` failed")),
        (
            "promotion-cancelled",
            stopped("gate cancelled before launch"),
        ),
    ] {
        running_run(&store, run_id);
        settle(&store, run_id, RunExecutionState::Succeeded);
        let passed = outcome.is_ok();
        let result = crate::agent_task_lifecycle::with_durable_promotion_progress(
            &store,
            run_id,
            crate::agent_task_lifecycle::durable_progress_gate_supervision(&store, &gates, run_id),
            || {
                let supervision =
                    crate::agent_task_promotion::active_gate_supervision().expect("gate scope");
                (supervision.on_spawn)(std::process::id(), "npm test")?;
                let record = store.read_record(run_id)?;
                assert_eq!(
                    cook_live_phase(&record).map(|live| live.phase),
                    Some("gating".to_string())
                );
                outcome
            },
        );
        assert_eq!(result.is_ok(), passed, "{run_id}: {result:?}");
        assert_promotion_ended(&store, run_id);
    }
}

/// #20411: a promotion whose owner died is ended when its run settles, and
/// on a run that had already settled, by the daemon's deadline sweep.
#[test]
fn settled_run_with_a_dead_promotion_owner_has_no_active_progress() {
    use homeboy_lifecycle_contract::RunExecutionState;
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let gate_owned_by_the_dead = |run_id: &str| {
        record_promotion_gate_start_in_store(
            &store,
            run_id,
            "npm test",
            PromotionGatePosition::default(),
        )
        .expect("gate start");
        let mut record = store.read_record(run_id).expect("record");
        record.set_run_owner_for_test(StoredRunOwner::for_test(
            RunOwnerRole::Promotion,
            dead_pid(),
            None,
        ));
        store.write_record(&record).expect("dead owner");
    };

    // The run settles after its promotion owner died.
    running_run(&store, "settles-after-owner-died");
    gate_owned_by_the_dead("settles-after-owner-died");
    settle(
        &store,
        "settles-after-owner-died",
        RunExecutionState::Failed,
    );
    assert_promotion_ended(&store, "settles-after-owner-died");

    // The owner dies after the run settled.
    running_run(&store, "owner-died-after-settling");
    settle(
        &store,
        "owner-died-after-settling",
        RunExecutionState::Succeeded,
    );
    gate_owned_by_the_dead("owner-died-after-settling");
    let record = store.read_record("owner-died-after-settling").unwrap();
    assert!(cook_live_phase(&record).is_some_and(|live| !live.owner_live));
    assert!(
        enforce_cook_continuation_deadline_in_store(&store, "owner-died-after-settling")
            .expect("sweep")
            .is_none()
    );
    assert_promotion_ended(&store, "owner-died-after-settling");
}

/// #20561: a gate queued in Lab daemon admission reports where it waits, for
/// how long, and the daemon's own hold reason.
#[test]
fn queued_gate_live_phase_names_runner_duration_and_daemon_hold() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "cook-queued-on-pressure";
    gating_record(&store, run_id);
    let now = chrono::Utc::now();
    super::super::durable_progress::record_promotion_gate_heartbeat_in_store(
        &store,
        run_id,
        &crate::agent_task_gate::AgentTaskGateLiveStatus {
            runner_job_id: Some("job-queued".into()),
            admission_wait: Some(crate::agent_task_gate::GateAdmissionWait {
                waiting_for: "pressure".into(),
                next_check_at: now,
                cpu_weight: None,
                weight_source: None,
                runner_id: Some("homeboy-lab".into()),
                detail: Some(
                    "held by homeboy-lab pressure (observed load 1.02/CPU ≥ budget 1.00/CPU)"
                        .into(),
                ),
                waiting_since: Some(now - chrono::Duration::minutes(151)),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .expect("gate heartbeat");
    let record = store.read_record(run_id).expect("record");
    let live = cook_live_phase_at(&record, now).expect("live phase");
    let expected = "gate queued=151m0s (held by homeboy-lab pressure (observed load 1.02/CPU ≥ budget 1.00/CPU); source: homeboy-lab) ran=0s";
    assert_eq!(live.admission_wait_summary.as_deref(), Some(expected));
    assert!(live.summary.contains(expected), "{}", live.summary);
}
