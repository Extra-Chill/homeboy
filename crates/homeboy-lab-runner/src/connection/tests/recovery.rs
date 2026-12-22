#![cfg(test)]

use std::collections::HashMap;
#[cfg(unix)]
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use super::*;

/// One current session per runner, reattached through the same
/// runner-scoped restart recovery lock production pollers take.
#[cfg(unix)]
struct FakeRecoveryOperations {
    sessions: std::sync::Mutex<HashMap<String, RunnerSession>>,
    reconnects: AtomicUsize,
    closed: std::sync::Mutex<Vec<u32>>,
    fail_persist: bool,
    check_remote_lock: bool,
    fail_open: Option<TransportFailure>,
}

#[cfg(unix)]
impl FakeRecoveryOperations {
    fn new(sessions: impl IntoIterator<Item = (String, RunnerSession)>) -> Arc<Self> {
        Arc::new(Self {
            sessions: std::sync::Mutex::new(sessions.into_iter().collect()),
            reconnects: AtomicUsize::new(0),
            closed: std::sync::Mutex::new(Vec::new()),
            fail_persist: false,
            check_remote_lock: false,
            fail_open: None,
        })
    }

    fn current(&self, runner_id: &str) -> Option<RunnerSession> {
        self.sessions
            .lock()
            .expect("sessions")
            .get(runner_id)
            .cloned()
    }

    fn recover(self: &Arc<Self>, runner_id: &str) -> Result<RunnerSession> {
        super::super::transport::ensure_transport_with(
            runner_id,
            TransportLifetime::Persisted,
            self.as_ref(),
        )
    }
}

#[cfg(unix)]
impl super::super::transport::TransportOperations for FakeRecoveryOperations {
    fn current_session(&self, runner_id: &str) -> Result<Option<RunnerSession>> {
        Ok(self.current(runner_id))
    }

    fn is_live(&self, session: &RunnerSession) -> bool {
        if self.check_remote_lock {
            assert_restart_lock_available(&session.runner_id);
        }
        session.local_url.as_deref() == Some("http://live")
    }

    fn open(&self, runner_id: &str, owner: &RunnerSession) -> Result<RunnerSession> {
        if self.check_remote_lock {
            assert_restart_lock_available(runner_id);
        }
        let sequence = self.reconnects.fetch_add(1, Ordering::SeqCst);
        if let Some(failure) = self.fail_open {
            return Err(super::super::transport::transport_error(
                "runner-a",
                failure,
                format!("open failed: {failure:?}"),
            ));
        }
        let mut session = owner.clone();
        session.local_url = Some("http://live".to_string());
        session.tunnel_pid = Some(80_000 + sequence as u32);
        Ok(session)
    }

    fn persist(&self, runner_id: &str, session: &RunnerSession) -> Result<RunnerSession> {
        if self.fail_persist {
            return Err(Error::internal_unexpected("persist failed"));
        }
        Ok(self
            .sessions
            .lock()
            .expect("sessions")
            .insert(runner_id.to_string(), session.clone())
            .expect("current session"))
    }

    fn close(&self, session: &RunnerSession) {
        if let Some(pid) = session.tunnel_pid {
            self.closed.lock().expect("closed").push(pid);
        }
    }
}

#[cfg(unix)]
fn assert_restart_lock_available(runner_id: &str) {
    use std::os::fd::AsRawFd;
    let path = crate::runner_state_lock::runner_state_dir_in_root(
        &homeboy_core::paths::homeboy().expect("root"),
        runner_id,
    )
    .join("restart-recovery.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .expect("restart lock");
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0,
        "remote I/O must not hold the restart lock"
    );
}

#[cfg(unix)]
fn stale_recovery_session(lease: &str, pid: u32) -> RunnerSession {
    let mut session = direct_ssh_session(lease);
    session.runner_id = "runner-a".to_string();
    session.local_url = Some("http://stale".to_string());
    session.tunnel_pid = Some(pid);
    session
}

#[cfg(unix)]
#[test]
fn persisted_transport_releases_restart_lock_during_probe_and_open() {
    crate::test_support::with_isolated_home(|_| {
        let mut operations = FakeRecoveryOperations::new([(
            "runner-a".to_string(),
            stale_recovery_session("lease-a", 101),
        )]);
        Arc::get_mut(&mut operations)
            .expect("unique fixture")
            .check_remote_lock = true;
        let recovered = operations.recover("runner-a").expect("recover");

        assert_eq!(operations.reconnects.load(Ordering::SeqCst), 1);
        assert_eq!(recovered.tunnel_pid, Some(80_000));
        assert_eq!(
            operations.closed.lock().expect("closed").as_slice(),
            [101],
            "only the replaced tunnel is retired"
        );
    });
}

#[cfg(unix)]
#[test]
fn restart_recovery_lets_different_runners_progress_independently() {
    crate::test_support::with_isolated_home(|_| {
        let operations = FakeRecoveryOperations::new([
            (
                "runner-a".to_string(),
                stale_recovery_session("lease-a", 101),
            ),
            (
                "runner-b".to_string(),
                stale_recovery_session("lease-b", 102),
            ),
        ]);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let workers = ["runner-a", "runner-b"].map(|runner_id| {
            let operations = Arc::clone(&operations);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                operations.recover(runner_id).expect("recover")
            })
        });
        barrier.wait();
        for worker in workers {
            worker.join().expect("worker");
        }

        assert_eq!(operations.reconnects.load(Ordering::SeqCst), 2);
    });
}

#[cfg(unix)]
#[test]
fn failed_recovery_persistence_closes_only_the_new_tunnel() {
    crate::test_support::with_isolated_home(|_| {
        let operations = Arc::new(FakeRecoveryOperations {
            sessions: std::sync::Mutex::new(HashMap::from([(
                "runner-a".to_string(),
                stale_recovery_session("lease-a", 101),
            )])),
            reconnects: AtomicUsize::new(0),
            closed: std::sync::Mutex::new(Vec::new()),
            fail_persist: true,
            check_remote_lock: false,
            fail_open: None,
        });

        assert!(operations.recover("runner-a").is_err());
        assert_eq!(
            operations.closed.lock().expect("closed").as_slice(),
            [80_000]
        );
    });
}

#[cfg(unix)]
#[test]
fn a_live_current_session_is_reused_without_opening_a_tunnel() {
    crate::test_support::with_isolated_home(|_| {
        let mut live = stale_recovery_session("lease-a", 101);
        live.local_url = Some("http://live".to_string());
        let operations = FakeRecoveryOperations::new([("runner-a".to_string(), live.clone())]);

        assert_eq!(operations.recover("runner-a").expect("reuse"), live);
        assert_eq!(operations.reconnects.load(Ordering::SeqCst), 0);
        assert!(operations.closed.lock().expect("closed").is_empty());
    });
}

#[cfg(unix)]
#[test]
fn a_temporary_transport_is_always_fresh_and_never_replaces_the_session() {
    crate::test_support::with_isolated_home(|_| {
        let mut live = stale_recovery_session("lease-a", 101);
        live.local_url = Some("http://live".to_string());
        let operations = FakeRecoveryOperations::new([("runner-a".to_string(), live.clone())]);

        let temporary = super::super::transport::ensure_transport_with(
            "runner-a",
            TransportLifetime::Temporary,
            operations.as_ref(),
        )
        .expect("temporary transport");

        assert_eq!(temporary.tunnel_pid, Some(80_000));
        assert_eq!(operations.current("runner-a"), Some(live));
        assert!(
            operations.closed.lock().expect("closed").is_empty(),
            "the caller closes a temporary transport"
        );
    });
}

/// Reaching the daemon never restarts it: every failure class is returned
/// typed after exactly one open, and the current session, which still names
/// the one daemon, is neither replaced nor has its tunnel closed.
#[cfg(unix)]
#[test]
fn a_failed_transport_never_restarts_or_replaces_the_daemon() {
    for failure in [
        TransportFailure::Ssh,
        TransportFailure::Unreachable,
        TransportFailure::IdentityMismatch,
    ] {
        crate::test_support::with_isolated_home(|_| {
            let stale = stale_recovery_session("lease-a", 101);
            let operations = Arc::new(FakeRecoveryOperations {
                sessions: std::sync::Mutex::new(HashMap::from([(
                    "runner-a".to_string(),
                    stale.clone(),
                )])),
                reconnects: AtomicUsize::new(0),
                closed: std::sync::Mutex::new(Vec::new()),
                fail_persist: false,
                check_remote_lock: false,
                fail_open: Some(failure),
            });

            let error = operations.recover("runner-a").expect_err("transport fails");

            assert_eq!(TransportFailure::of(&error), Some(failure));
            assert_eq!(operations.reconnects.load(Ordering::SeqCst), 1);
            assert_eq!(operations.current("runner-a"), Some(stale));
            assert!(operations.closed.lock().expect("closed").is_empty());
        });
    }
}

/// Only a tunnel whose recorded start identity matches the live process is
/// signaled; a reused, missing or uninspectable identity never is.
#[test]
fn tunnel_termination_signals_only_the_exact_owned_process() {
    use homeboy_core::process::ProcessStartIdentity;
    let recorded = RunnerTunnelProcessStartIdentity::Linux {
        starttime_ticks: 123,
    };
    let reused_macos = RunnerTunnelProcessStartIdentity::Macos {
        start_seconds: 1,
        start_microseconds: 2,
    };
    type Inspected = std::result::Result<Option<ProcessStartIdentity>, String>;
    let cases: [(
        &str,
        Option<&RunnerTunnelProcessStartIdentity>,
        Inspected,
        bool,
    ); 4] = [
        (
            "matching identity",
            Some(&recorded),
            Ok(Some(ProcessStartIdentity::Linux {
                starttime_ticks: 123,
            })),
            true,
        ),
        (
            "reused PID",
            Some(&reused_macos),
            Ok(Some(ProcessStartIdentity::Macos {
                start_seconds: 3,
                start_microseconds: 4,
            })),
            false,
        ),
        ("missing identity", None, Ok(None), false),
        (
            "uninspectable process",
            None,
            Err("inspection failed".to_string()),
            false,
        ),
    ];

    for (case, expected, inspected, should_signal) in cases {
        let signaled = std::cell::Cell::new(false);
        terminate_tunnel_with_identity(42, expected, |_| inspected.clone(), |_| signaled.set(true));
        assert_eq!(signaled.get(), should_signal, "{case}");
    }
}

#[test]
fn persisted_tunnel_identity_roundtrips_and_old_sessions_default_to_none() {
    let mut session = direct_ssh_session("lease-persisted");
    session.tunnel_process_start_identity = Some(RunnerTunnelProcessStartIdentity::Macos {
        start_seconds: 1,
        start_microseconds: 2,
    });
    let persisted = serde_json::to_value(&session).expect("serialize session");
    let restored: RunnerSession = serde_json::from_value(persisted).expect("restore session");
    assert_eq!(
        restored.tunnel_process_start_identity,
        session.tunnel_process_start_identity
    );

    let mut legacy = serde_json::to_value(&session).expect("serialize legacy session");
    legacy
        .as_object_mut()
        .expect("session object")
        .remove("tunnel_process_start_identity");
    let restored: RunnerSession = serde_json::from_value(legacy).expect("restore legacy session");
    assert_eq!(restored.tunnel_process_start_identity, None);
}

#[test]
fn rejects_non_loopback_remote_daemon_address() {
    assert!(parse_loopback_daemon_addr("0.0.0.0:1234").is_err());
    assert!(parse_loopback_daemon_addr("127.0.0.1:1234").is_ok());
}

#[test]
fn reads_remote_active_job_count_from_full_or_compact_daemon_status() {
    assert_eq!(
        remote_daemon_active_jobs(&serde_json::json!({ "freshness": { "active_jobs": 2 } })),
        2
    );
    // Compact daemon-status/v1 retains shown and omitted work outside the
    // freshness object; the larger count wins so retained work is never lost.
    assert_eq!(
        remote_daemon_active_jobs(&serde_json::json!({
            "freshness": { "active_jobs": 1 },
            "active_jobs": [{ "id": "shown" }],
            "truncation": { "active_jobs": { "omitted": 2 } },
        })),
        3
    );
}

#[test]
fn remote_dead_lease_recovery_is_repaired_by_reconnecting() {
    let status = remote_daemon_status_for_test_with_reason(
        false,
        false,
        1,
        "lease-dead",
        4545,
        Some(DaemonStaleReasonCode::PidDead),
    );

    let recovery = remote_daemon_recovery_freshness_from_status("homeboy-lab", &status);

    assert_eq!(recovery.lease_id.as_deref(), Some("lease-dead"));
    assert_eq!(recovery.pid, Some(4545));
    assert_eq!(recovery.active_jobs, 1);
    assert_eq!(
        recovery.recovery_evidence,
        Some(homeboy_core::daemon::DaemonRecoveryEvidence::ProvenDead)
    );
    assert_eq!(
        plan_of(&recovery),
        vec![("runner_connect", "homeboy runner connect homeboy-lab")]
    );
}

#[test]
fn remote_status_without_reason_is_evidence_unavailable_and_non_adoptable() {
    let status = remote_daemon_status_for_test(false, false, 1, "lease-unknown", 4545);

    let recovery = remote_daemon_recovery_freshness_from_status("homeboy-lab", &status);

    assert_eq!(recovery.lease_id.as_deref(), Some("lease-unknown"));
    assert_eq!(recovery.pid, Some(4545));
    assert_eq!(recovery.active_jobs, 1);
    assert_eq!(
        recovery.recovery_evidence,
        Some(homeboy_core::daemon::DaemonRecoveryEvidence::Unavailable)
    );
    assert!(recovery.repair_plan.is_empty());
}

#[test]
fn fresh_idle_remote_daemon_is_recoverable_by_reconnect() {
    // #8694: a remote daemon that self-reports fresh with zero authoritatively
    // idle jobs, while the controller session is lost, must be recoverable via
    // a plain reconnect — not reported as a non-restartable dead end with the
    // nonsensical "active jobs are protected" message.
    let mut status = remote_daemon_status_for_test(true, true, 0, "lease-live", 4545);
    status.work_evidence = crate::connection::remote_daemon::RemoteDaemonWorkEvidence::idle();

    let recovery = remote_daemon_recovery_freshness_from_status("homeboy-lab", &status);

    assert_eq!(recovery.active_jobs, 0);
    assert!(recovery.fresh);
    assert_eq!(
        recovery.recovery_evidence,
        Some(homeboy_core::daemon::DaemonRecoveryEvidence::Recoverable)
    );
    assert_eq!(
        plan_of(&recovery),
        vec![("runner_connect", "homeboy runner connect homeboy-lab")]
    );
    let ownership = recovery
        .ownership_evidence
        .as_deref()
        .expect("recovery guidance");
    assert!(
        ownership.contains("safely reconnected"),
        "ownership evidence must describe the reconnect recovery: {ownership}"
    );
    assert!(
        !ownership.contains("active jobs are protected"),
        "must not claim protected jobs when there are provably zero: {ownership}"
    );
}

#[test]
fn remote_missing_or_corrupt_lease_with_active_jobs_is_repaired_by_starting_the_daemon() {
    for reason in [
        DaemonStaleReasonCode::LeaseMissing,
        DaemonStaleReasonCode::LeaseCorrupt,
    ] {
        let mut status = remote_daemon_status_for_test_with_reason(
            false,
            false,
            1,
            "legacy-lease",
            4545,
            Some(reason),
        );
        status.daemon = None;

        let recovery = remote_daemon_recovery_freshness_from_status("homeboy-lab", &status);

        assert_eq!(recovery.active_jobs, 1, "{reason:?}");
        assert_eq!(
            recovery.recovery_evidence,
            Some(homeboy_core::daemon::DaemonRecoveryEvidence::Unavailable),
            "recovery remains explicit until remote ownership probes pass ({reason:?})"
        );
        assert_eq!(
            plan_of(&recovery),
            vec![("runner_connect", "homeboy runner connect homeboy-lab")],
            "{reason:?}"
        );
        assert!(recovery
            .ownership_evidence
            .as_deref()
            .expect("recovery guidance")
            .contains("owner lock"));
    }
}

fn plan_of(report: &homeboy_core::daemon::DaemonFreshnessReport) -> Vec<(&str, &str)> {
    report
        .repair_plan
        .iter()
        .map(|step| (step.code.as_str(), step.command.as_str()))
        .collect()
}

#[test]
fn unavailable_remote_recovery_is_fail_closed() {
    let recovery = unavailable_recovery_freshness("homeboy-lab", "remote command timed out");

    assert_eq!(
        recovery.stale_reason_code,
        Some(DaemonStaleReasonCode::TransportUnreachable)
    );
    assert_eq!(
        recovery.recovery_evidence,
        Some(homeboy_core::daemon::DaemonRecoveryEvidence::Unavailable)
    );
    assert!(recovery.lease_id.is_none());
    assert!(recovery.pid.is_none());
    assert!(recovery.repair_plan.is_empty());
}

#[test]
fn failed_connect_without_recovery_omits_recovery_evidence() {
    let (report, _) = failed_connect(
        "runner",
        std::path::PathBuf::from("/session.json"),
        RunnerFailureKind::DaemonStartupFailure,
        "daemon failed".to_string(),
    );

    let serialized = serde_json::to_value(report).expect("serialize failed connect");
    assert_eq!(
        serialized["failure_evidence"]["tunnel_state"],
        "not_established"
    );
    assert_eq!(
        serialized["failure_evidence"]["recovery_command"],
        "homeboy runner connect runner"
    );
    assert!(serialized["failure_evidence"]
        .get("failure_evidence_schema_version")
        .is_none());
}

#[cfg(unix)]
#[test]
fn stale_replacement_force_stop_rejects_a_success_envelope_without_stop_action() {
    crate::test_support::with_isolated_home(|home| {
        let daemon = home.path().join("remote-homeboy");
        homeboy_test_support::write_executable(
            &daemon,
            "#!/bin/sh\nprintf '%s\\n' '{\"success\":true,\"data\":{\"action\":\"status\"}}'\n",
            0o755,
        )
        .expect("write remote Homeboy shim");

        server::create(
            &serde_json::json!({ "id": "local-runner", "host": "localhost", "user": "test" })
                .to_string(),
            false,
        )
        .expect("create local server");
        let server_config = server::load("local-runner").expect("load local server");
        let client = SshClient::from_server(&server_config, "local-runner").expect("SSH client");
        let error = remote_daemon::remote_daemon_force_stop(
            &client,
            daemon.to_str().expect("daemon path"),
            "lease-old",
        )
        .expect_err("malformed success response");
        assert!(error.contains("unexpected response"));
    });
}

#[test]
fn transport_keeps_unreachable_daemon_failures_as_transport_loss() {
    let reattach = |kind: RunnerFailureKind, stage: Option<&str>| {
        let (mut report, _) = failed_connect(
            "lab",
            std::path::PathBuf::from("/session.json"),
            kind,
            "remote daemon health endpoint failed after 4 bounded requests".to_string(),
        );
        if let Some(evidence) = report.failure_evidence.as_mut() {
            evidence.durability_stage = stage.map(str::to_string);
        }
        super::super::transport::report_error("lab", report)
    };

    for transient in [
        reattach(
            RunnerFailureKind::DaemonStartupFailure,
            Some("health_settle"),
        ),
        reattach(
            RunnerFailureKind::DaemonStartupFailure,
            Some("tunnel_durability"),
        ),
        reattach(RunnerFailureKind::TunnelFailure, None),
    ] {
        assert_eq!(
            transient.details["daemon_transport_error"]["kind"],
            "connect"
        );
        assert_eq!(transient.details["runner_id"], "lab");
        assert!(crate::daemon_health::runner_daemon_health_failure(&transient).is_some());
    }

    for authoritative in [
        reattach(
            RunnerFailureKind::DaemonStartupFailure,
            Some("health_identity"),
        ),
        reattach(
            RunnerFailureKind::DaemonStartupFailure,
            Some("endpoint_identity"),
        ),
        reattach(RunnerFailureKind::DaemonStartupFailure, None),
    ] {
        assert_eq!(
            authoritative.code,
            homeboy_core::error::ErrorCode::ValidationInvalidArgument
        );
        assert!(authoritative
            .details
            .get("daemon_transport_error")
            .is_none());
    }
}
