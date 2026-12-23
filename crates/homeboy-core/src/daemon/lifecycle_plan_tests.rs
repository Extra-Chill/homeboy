//! The lifecycle verdict, its mutation gate, and its wire shape.

use super::*;
use std::path::PathBuf;

fn attestation() -> Plan {
    Plan::NeedsAttestation(Attestation {
        state_dir: PathBuf::from("/daemon"),
        job_ids: vec![Uuid::nil()],
    })
}

#[test]
fn unleased_processes_refuse_mutation() {
    let planned = Plan::Blocked {
        cause: BlockCause::UnleasedProcess,
        reason: "pid 7 holds no lease".to_string(),
    };
    assert!(mutation_refusal(&planned).is_some(), "{planned:?}");
    let error = ensure_mutation_allowed_with("daemon ensure-running", || planned.clone())
        .expect_err("refused");
    assert_eq!(error.details["classification"], "lifecycle_refused");
    assert!(error
        .message
        .contains("daemon ensure-running refused by the daemon lifecycle plan"));
}

#[test]
fn other_verdicts_leave_mutation_to_the_entry_points_own_gates() {
    for planned in [
        Plan::Converged,
        attestation(),
        Plan::Wait {
            cause: WaitCause::BusyStaleDaemon,
            reason: "stale daemon owns jobs".to_string(),
        },
        Plan::Blocked {
            cause: BlockCause::Unreadable,
            reason: "corrupt lease".to_string(),
        },
        Plan::Blocked {
            cause: BlockCause::Unauthorized,
            reason: "no authorized recovery".to_string(),
        },
        Plan::Transition {
            step: Step::Repair {
                lease_id: Some("lease".to_string()),
                codes: vec!["daemon_ensure_running".to_string()],
            },
        },
    ] {
        assert_eq!(mutation_refusal(&planned), None, "{planned:?}");
        ensure_mutation_allowed_with("entry", || planned.clone()).expect("not refused");
    }
}

/// Remote callers parse `daemon plan` with this exact shape.
#[test]
fn plans_serialize_with_stable_tags() {
    assert_eq!(
        serde_json::to_value(attestation()).unwrap(),
        serde_json::json!({
            "plan": "needs_attestation",
            "state_dir": "/daemon",
            "job_ids": [Uuid::nil()],
        })
    );
    assert_eq!(
        serde_json::to_value(Plan::Transition {
            step: Step::Repair {
                lease_id: None,
                codes: vec!["daemon_ensure_running".to_string()],
            }
        })
        .unwrap(),
        serde_json::json!({
            "plan": "transition",
            "step": { "step": "repair", "codes": ["daemon_ensure_running"] }
        })
    );
    assert_eq!(
        serde_json::to_value(Plan::Converged).unwrap(),
        serde_json::json!({ "plan": "converged" })
    );
}

/// #21146: a daemon that cannot look up its own user is replaced by a caller
/// that can, and the time it spent broken is not charged to the runner.
#[test]
fn a_daemon_that_lost_its_login_session_is_replaced_without_spending_runner_budget() {
    use super::super::*;
    use crate::substrate_wait::CONTROLLER_SESSION_LOST;
    use std::cell::{Cell, RefCell};

    struct Case {
        name: &'static str,
        daemon_resolves: bool,
        caller_resolves: bool,
        manager: Option<DaemonServiceManager>,
        operations: &'static [&'static str],
    }
    let case = |name, daemon_resolves, caller_resolves, manager, operations| Case {
        name,
        daemon_resolves,
        caller_resolves,
        manager,
        operations,
    };
    for case in [
        case("healthy", true, true, None, &["start"]),
        case("lost", false, true, None, &["stop lease-old", "start"]),
        case(
            "lost under launchd",
            false,
            true,
            Some(DaemonServiceManager::Launchd),
            &["manager restart lease-old"],
        ),
        case("caller lost it too", false, false, None, &["start"]),
    ] {
        crate::test_support::with_isolated_home(|_| {
            let name = case.name;
            let path = crate::paths::daemon_state_file().unwrap();
            super::super::tests::write_test_lease("lease-old");
            let mut state: DaemonState =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            state.startup_token = "token".to_string();
            state.service_manager = case.manager;
            write_lease(&path, &state).unwrap();
            let _owner = acquire_daemon_owner_lock_at(&path, Duration::ZERO).unwrap();

            let status = read_status_with(path, crate::paths::observation_db().unwrap(), |_| {
                login_session::replaceable_loss_with(
                    || case.daemon_resolves,
                    || case.caller_resolves,
                )
            })
            .unwrap();
            let replaced = case.operations != ["start"];
            assert_eq!(
                status.freshness.stale_reason_code,
                replaced.then_some(DaemonStaleReasonCode::LoginSessionLost),
                "{name}"
            );
            assert_eq!(status.admits_work(), !replaced, "{name}");
            assert_eq!(plan(&status) != Plan::Converged, replaced, "{name}");

            let operations = RefCell::new(Vec::new());
            let started = || {
                Ok(DaemonStartResult {
                    pid: 1,
                    address: String::new(),
                    state_path: String::new(),
                    lease_id: "lease-new".to_string(),
                })
            };
            control::ensure_running_from(
                &status,
                |lease| {
                    operations
                        .borrow_mut()
                        .push(format!("manager restart {lease}"));
                    started()
                },
                |lease| {
                    operations.borrow_mut().push(format!("stop {lease}"));
                    Ok(())
                },
                || {
                    operations.borrow_mut().push("start".to_string());
                    started()
                },
            )
            .unwrap();
            assert_eq!(*operations.borrow(), case.operations, "{name}");

            // The runner's own probe fails throughout. The daemon's lookup
            // works again after three budgets, as it does in a replacement.
            let mut request = step_job::StepJobRequest::new(
                "step",
                "/bin/true",
                Vec::new(),
                "/tmp",
                Default::default(),
                step_job::STEP_RECEIPT_CONSUMER,
            );
            request.wait.runner_eligible = Some("lab".to_string());
            step_job::register_step_job_driver();
            let harness = crate::test_support::ControllerJobHarness::new(
                controller_job_driver::driver(step_job::STEP_JOB_TYPE, step_job::STEP_JOB_VERSION)
                    .unwrap(),
                serde_json::to_value(&request).unwrap(),
            )
            .unwrap();
            let budget = step_job::runner_wait_budget();
            let resolves = Arc::new(AtomicBool::new(case.daemon_resolves));
            let lookup = resolves.clone();
            let probe = step_job::eligibility_in_login_session(
                Arc::new(|_| Err("identity probe failed".to_string())),
                move || lookup.load(Ordering::SeqCst),
            );
            let elapsed = Cell::new(Duration::ZERO);
            let recovered_at = Cell::new((case.daemon_resolves).then_some(Duration::ZERO));
            let error = step_job::await_wait_with(
                &request,
                &harness.handle(),
                Some(probe),
                || elapsed.get(),
                |delay| {
                    elapsed.set(elapsed.get() + delay);
                    if recovered_at.get().is_none() && elapsed.get() > budget * 3 {
                        resolves.store(true, Ordering::SeqCst);
                        recovered_at.set(Some(elapsed.get()));
                    }
                },
                |_| false,
            )
            .unwrap_err();
            // A real runner fault still gets, and exhausts, one whole budget.
            assert_eq!(
                error.details["wait_reason"], "identity probe failed",
                "{name}"
            );
            assert_eq!(
                elapsed.get() - recovered_at.get().unwrap(),
                budget,
                "{name}"
            );
            let reasons: Vec<_> = harness
                .events()
                .unwrap()
                .into_iter()
                .filter_map(|event| event.data?["reason"].as_str().map(str::to_string))
                .collect();
            assert_eq!(
                reasons.contains(&CONTROLLER_SESSION_LOST.to_string()),
                !case.daemon_resolves,
                "{name}"
            );
        });
    }
}
