#![cfg(test)]

mod recovery;
mod session;

use super::*;

use super::super::session::RunnerStaleRuntimePath;
use super::connection_daemon::{
    daemon_identity_from_body, daemon_lab_handoff_capabilities_from_body,
    daemon_runtime_loaded_paths_from_body, daemon_runtime_stale_paths_from_body,
    daemon_version_from_body,
};

#[test]
fn controller_proxy_url_rejects_userinfo_before_opening_a_forward() {
    let error = controller_proxy_from_url("socks5://user:token@127.0.0.1:8080")
        .expect_err("proxy credentials cannot cross the controller boundary");
    assert!(error.message.contains("must not include proxy credentials"));
    assert!(error.details.to_string().contains("credential-free"));
}

#[test]
fn admission_observations_share_a_total_deadline() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("listener address");
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..2 {
            let (_stream, _) = listener.accept().expect("admission request");
            accepted_tx.send(()).expect("record admission request");
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    });
    let mut session = direct_ssh_session("lease-deadline");
    session.local_url = Some(format!("http://{address}"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);

    assert!(runner_jobs_until("homeboy-lab", &session, deadline).is_err());
    assert!(runner_running_runs_until(&session, deadline).is_err());
    accepted_rx
        .recv_timeout(std::time::Duration::from_millis(10))
        .expect("first observation reached the listener");
    assert!(
        accepted_rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err(),
        "a later admission observation must not receive a fresh timeout budget"
    );
}

/// #17648: a direct observation that runs out of time against a live but
/// slow daemon endpoint is a retryable `observation_unavailable` result. It is
/// never read as missing ownership evidence.
#[test]
fn exhausted_observation_deadline_is_retryable_not_an_ownership_blocker() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("listener address");
    std::thread::spawn(move || {
        // Accept the describe request and stall past the observation budget,
        // as a daemon busy with an active job can.
        if let Ok((_stream, _)) = listener.accept() {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
    let mut session = direct_ssh_session("lease-busy");
    session.local_url = Some(format!("http://{address}"));

    for deadline in [
        std::time::Instant::now() + std::time::Duration::from_millis(100),
        std::time::Instant::now(),
    ] {
        let error = describe_direct_runner_until("homeboy-lab", &session, deadline)
            .err()
            .expect("the observation cannot complete in time");
        assert_eq!(error.retryable, Some(true), "{error:?}");
        let freshness = direct_observation_failure_freshness("homeboy-lab", &error);

        assert!(freshness.is_observation_unavailable(), "{freshness:?}");
        assert!(!freshness.has_terminal_recovery_ownership_blocker());
        assert!(
            freshness.blocks_automatic_recovery(),
            "no mutation is authorized"
        );
        assert!(freshness
            .ownership_evidence
            .as_deref()
            .is_some_and(|evidence| evidence.contains("retryable")));
    }

    // A daemon endpoint that refuses connections is not a slow observation.
    let refused = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    session.local_url = Some(format!("http://{}", refused.local_addr().expect("address")));
    drop(refused);
    let error = describe_direct_runner_until(
        "homeboy-lab",
        &session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
    .err()
    .expect("refused endpoint");
    assert!(
        !direct_observation_failure_freshness("homeboy-lab", &error).is_observation_unavailable()
    );
}

/// #17648: a job-observation failure recorded by a job path keeps the runner's
/// status degraded even when the next status probe answers.
#[test]
fn status_reports_a_recent_job_observation_failure_as_degraded() {
    crate::test_support::with_isolated_home(|_| {
        crate::create(
            &serde_json::json!({ "id": "observed-runner", "kind": "local" }).to_string(),
            false,
        )
        .expect("create runner");
        assert!(status("observed-runner")
            .expect("status")
            .recent_observation_failure
            .is_none());

        crate::observation_health::record_observation_failure(
            "observed-runner",
            crate::observation_health::CONTROLLER_DISCONNECTED,
            "lost contact with in-flight runner job `job-1`",
        );

        let report = status("observed-runner").expect("status");
        let failure = report
            .recent_observation_failure
            .clone()
            .expect("recent failure is projected");
        assert_eq!(failure.code, "controller_disconnected");
        assert_eq!(
            report.observation_degraded_reason().as_deref(),
            Some("controller_disconnected")
        );
        assert_eq!(
            report.admission_summary().degraded.as_deref(),
            Some("controller_disconnected")
        );
        let rendered = serde_json::to_value(&report).expect("serialize status");
        assert_eq!(
            rendered["recent_observation_failure"]["code"],
            "controller_disconnected"
        );
    });
}

#[test]
fn proxy_forward_reuse_rejects_a_reused_pid_with_a_different_start_identity() {
    let forward = RunnerProxyForward {
        runner_url: "http://127.0.0.1:8080".to_string(),
        tunnel_pid: 4242,
        tunnel_process_start_identity: Some(RunnerTunnelProcessStartIdentity::Macos {
            start_seconds: 1,
            start_microseconds: 2,
        }),
    };

    assert!(!proxy_forward_is_owned(&forward, |_| {
        Ok(Some(homeboy_core::process::ProcessStartIdentity::Macos {
            start_seconds: 3,
            start_microseconds: 4,
        }))
    }));
}

pub(super) fn controller_session() -> RunnerSession {
    RunnerSession {
        runner_id: "homeboy-lab".to_string(),
        mode: RunnerTunnelMode::DirectSsh,
        role: RunnerSessionRole::Controller,
        server_id: None,
        controller_id: Some("extra-chill".to_string()),
        broker_url: None,
        remote_daemon_address: None,
        local_port: None,
        local_url: Some("http://127.0.0.1:9877".to_string()),
        tunnel_pid: None,
        tunnel_process_start_identity: None,
        proxy_forward: None,
        remote_daemon_pid: None,
        remote_daemon_lease_id: None,
        homeboy_version: "test".to_string(),
        homeboy_build_identity: Some("homeboy test+abc123".to_string()),
        machine_id: None,
        connected_at: Utc::now().to_rfc3339(),
        worker_identity: Some("worker-1".to_string()),
        worker_pid: Some(1234),
        last_seen_at: Some(Utc::now().to_rfc3339()),
    }
}

pub(super) fn sample_run_summary(id: &str) -> RunSummary {
    RunSummary {
        id: id.to_string(),
        kind: "test".to_string(),
        status: "running".to_string(),
        started_at: "2026-07-03T13:00:00Z".to_string(),
        finished_at: None,
        component_id: Some("wpcom".to_string()),
        rig_id: None,
        git_sha: None,
        command: Some("homeboy test wpcom".to_string()),
        cwd: Some("/workspace/wpcom".to_string()),
        status_note: None,
    }
}

pub(super) fn sample_active_job(
    durable_run_id: Option<&str>,
    command: &str,
) -> ActiveRunnerJobSummary {
    ActiveRunnerJobSummary {
        runner_id: "homeboy-lab".to_string(),
        job_id: "job-1".to_string(),
        operation: "runner.exec".to_string(),
        source: "direct-daemon".to_string(),
        kind: "test".to_string(),
        status: JobStatus::Running,
        command: command.to_string(),
        cwd: Some("/workspace/wpcom".to_string()),
        started_at_ms: 0,
        updated_at_ms: 0,
        elapsed_ms: 0,
        heartbeat_age_ms: 0,
        claim: JobClaimMetadata {
            claim_id: None,
            claimed_by_runner_id: Some("homeboy-lab".to_string()),
            claimed_at_ms: None,
            claim_expires_at_ms: None,
        },
        claim_expires_in_ms: None,
        lifecycle: None,
        durable_run_id: durable_run_id.map(str::to_string),
        stale_reason: None,
        active_child_count: None,
        active_cell_count: None,
        re_adoptable: false,
    }
}

pub(crate) use crate::test_support::direct_ssh_session;
pub(super) fn remote_daemon_status_for_test(
    fresh: bool,
    reachable: bool,
    active_jobs: usize,
    lease_id: &str,
    pid: u32,
) -> RemoteDaemonStatus {
    remote_daemon_status_for_test_with_reason(fresh, reachable, active_jobs, lease_id, pid, None)
}

pub(super) fn remote_daemon_status_for_test_with_reason(
    fresh: bool,
    reachable: bool,
    active_jobs: usize,
    lease_id: &str,
    pid: u32,
    stale_reason_code: Option<DaemonStaleReasonCode>,
) -> RemoteDaemonStatus {
    RemoteDaemonStatus {
        runtime_paths: None,
        daemon: Some(RemoteDaemon {
            address: "127.0.0.1:49152".to_string(),
            pid: Some(pid),
            lease_id: Some(lease_id.to_string()),
            version: Some("0.284.0".into()),
            build_identity: Some("homeboy 0.284.0+test".into()),
            inspected_freshness: None,
            service_managed: true,
        }),
        stale_reason: (!fresh).then(|| "daemon is stale".to_string()),
        stale_reason_code,
        fresh,
        reachable,
        active_jobs,
        work_evidence: RemoteDaemonWorkEvidence::Unknown,
        endpoint_probe_error: None,
        termination_evidence: None,
    }
}
