use super::super::lab_selection::{
    authoritative_status_for_preflight_with_transport,
    preflight_lab_runner_availability_from_status_with_transport,
    prepare_lab_runner_for_offload_with, reconnect_after_compatible_lease_with,
    LabRunnerPreparation, LabRunnerSelection,
};
use super::*;
use crate::{
    RunnerActiveJobState, RunnerConnectReport, RunnerStatusReport, RunnerTunnelMode,
    RunnerTunnelProcessStartIdentity,
};
use homeboy_core::daemon::{
    DaemonFreshnessReport, DaemonRecoveryEvidence, DaemonRepairStep, DaemonStaleReasonCode,
};
use homeboy_core::{Error, ErrorCode};

use super::super::session::{RunnerStaleDaemonWarning, RunnerStaleRuntimePath};

#[test]
fn unreachable_runner_falls_back_for_default_and_errors_for_explicit_selection() {
    let prepare = |source| {
        prepare_lab_runner_for_offload_with(
            &selection(source),
            |runner_id| Ok(status_report(runner_id, false, None)),
            |runner_id| Ok((ssh_failure_connect_report(runner_id), 20)),
        )
    };

    let LabRunnerPreparation::FallBackLocal { refusal } =
        prepare(LabRunnerSelectionSource::Default).expect("prepared")
    else {
        panic!("expected a local fallback");
    };
    assert!(refusal.transient);
    let err =
        prepare(LabRunnerSelectionSource::Explicit).expect_err("explicit runner should error");
    assert_eq!(
        err.message,
        "lab refused: not connected (SSH connectivity check failed)"
    );
    assert_eq!(err.details["refused_by"], "readiness");
    assert_eq!(err.details["runner_state"]["connected"], false);
    assert_eq!(err.details["runner_state"]["ready"], false);
    assert_eq!(
        err.details["runner_state"]["free_slots"],
        serde_json::Value::Null
    );
    assert_eq!(
        homeboy_core::lab_offload::LabRefusal::from_details(&err.details),
        Some(refusal)
    );
}

const PREFLIGHT_HEALTH: &str = r#"{"freshness":{"fresh":true,"restartable":false,"lease_id":"lease-fresh","pid":1467759,"active_jobs":0,"repair_plan":[]},"pid":1467759,"build_identity":{"display":"homeboy 0.0.0+test"}}"#;

fn preflight_describe_body(count: usize, queued: bool) -> String {
    preflight_describe_body_with_job(count, queued.then_some("queued"))
}

fn preflight_describe_body_with_job(count: usize, job_status: Option<&str>) -> String {
    let jobs = match job_status {
        Some(status) => serde_json::json!([{
            "runner_id": "lab", "job_id": format!("{status}-job"), "operation": "runner.exec",
            "source": "daemon", "kind": "runner", "status": status, "command": "fixture",
            "started_at_ms": 0, "elapsed_ms": 0
        }]),
        None => serde_json::json!([]),
    };
    serde_json::json!({"success": true, "data": {"body": {
        "schema": homeboy_runner_contract::RUNNER_SERVICE_OBSERVATION_SCHEMA,
        "lease_id": "lease-fresh", "freshness": {
            "fresh": true, "restartable": false, "lease_id": "lease-fresh", "pid": 1467759,
            "daemon_build_identity": "homeboy 0.0.0+test", "active_jobs": count, "repair_plan": []
        },
        "active_runner_job_count": count, "active_runner_jobs": jobs, "stale_runner_jobs": []
    }}})
    .to_string()
}

#[test]
fn successful_auto_connect_reprobes_count_skew_and_admits_queued_work() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("daemon listener");
    let address = listener.local_addr().expect("daemon address");
    let daemon = std::thread::spawn(move || {
        let inconsistent = preflight_describe_body(0, true);
        let queued = preflight_describe_body(1, true);
        for body in [&inconsistent, &queued] {
            serve_preflight_probe(&listener, "/health", PREFLIGHT_HEALTH);
            serve_preflight_probe(&listener, "/runner/describe", body);
        }
    });
    let mut stale_projection = connected_direct_status("lab", None);
    stale_projection.connected = false;
    stale_projection.state = super::super::RunnerSessionState::Disconnected;
    stale_projection.session = Some(connected_direct_session(
        "lab",
        Some(&format!("http://{address}")),
    ));
    let session = stale_projection.session.as_mut().expect("direct session");
    session.local_port = Some(address.port());
    session.remote_daemon_pid = Some(1467759);
    session.remote_daemon_lease_id = Some("lease-fresh".to_string());
    stale_projection.daemon_freshness = Some(DaemonFreshnessReport {
        fresh: true,
        stale_reason_code: None,
        restartable: false,
        lease_id: Some("lease-fresh".to_string()),
        pid: Some(1467759),
        recovery_evidence: None,
        ownership_evidence: None,
        daemon_version: None,
        daemon_build_identity: None,
        runtime_paths: None,
        // Status is stale; admission must use the current typed snapshot.
        active_jobs: 1,
        termination_evidence: None,
        repair_plan: Vec::new(),
    });
    stale_projection.active_job_state = RunnerActiveJobState::NotQueried;
    let mut connect = connected_direct_connect_report("lab");
    connect.local_url = Some(format!("http://{address}"));
    connect.remote_daemon_pid = Some(1467759);

    let selection = LabRunnerSelection {
        runner_id: "lab".to_string(),
        source: LabRunnerSelectionSource::Explicit,
        mode: RunnerTunnelMode::DirectSsh,
    };
    let mut observations = 0;
    let connections = std::cell::Cell::new(0);
    let (availability, admitted) = homeboy_core::substrate_wait::wait_through(
        "Lab handoff",
        std::time::Duration::from_secs(10),
        || false,
        |error, _, _| {
            observations += 1;
            assert_eq!(error.retryable, Some(true));
            let expected = if observations == 1 {
                "did not converge"
            } else {
                "count and job identities disagree"
            };
            assert!(error.message.contains(expected), "{error:?}");
            Ok(())
        },
        || {
            let LabRunnerPreparation::Ready { connect_authority } =
                prepare_lab_runner_for_offload_with(
                    &selection,
                    |_| Ok(stale_projection.clone()),
                    |_| {
                        let mut observed = connect.clone();
                        if connections.replace(connections.get() + 1) == 0 {
                            observed.remote_daemon_pid = Some(42);
                        }
                        Ok((observed, 0))
                    },
                )?
            else {
                panic!("fixture runner connected");
            };
            preflight_lab_runner_availability_from_status_with_transport(
                &selection,
                |_| Ok(stale_projection.clone()),
                Some(2),
                connect_authority.as_ref(),
                true,
            )
        },
    )
    .expect("fresh connect evidence becomes authoritative on retry");
    assert_eq!(observations, 2);
    assert_eq!(connections.get(), 3);

    daemon.join().expect("daemon");
    assert!(admitted.connected);
    assert_eq!(admitted.active_job_state, RunnerActiveJobState::Available);
    assert_eq!(admitted.active_job_count, 1);
    assert!(
        availability.accepts_jobs,
        "health's zero count does not block admission"
    );
    assert_eq!(
        admitted.session.expect("session").local_url.as_deref(),
        Some(format!("http://{address}").as_str())
    );
}

#[test]
fn non_loopback_transport_rejects_missing_tunnel_pid() {
    let mut status = unreachable_health_status("lab", false);
    let session = status.session.as_mut().expect("session");
    session.remote_daemon_pid = Some(1467759);
    session.remote_daemon_lease_id = Some("lease-fresh".to_string());
    status.daemon_freshness = Some(fresh_daemon_freshness());
    let mut connect = connected_direct_connect_report("lab");
    connect.local_url = session.local_url.clone();
    connect.remote_daemon_pid = session.remote_daemon_pid;

    let error = authoritative_status_for_preflight_with_transport(status, Some(&connect), false)
        .expect_err("remote SSH requires an owned tunnel");

    assert!(error.message.contains("no tunnel PID for a non-loopback"));
}

#[test]
fn mixed_or_differing_tunnel_evidence_is_rejected_before_endpoint_probing() {
    for (connect_tunnel_pid, loopback) in [
        (None, true),
        (Some(std::process::id().saturating_add(1)), false),
    ] {
        let mut status = unreachable_health_status("lab", false);
        let session = status.session.as_mut().expect("session");
        session.tunnel_pid = Some(std::process::id());
        session.tunnel_process_start_identity = Some(current_process_tunnel_identity());
        session.remote_daemon_pid = Some(1467759);
        session.remote_daemon_lease_id = Some("lease-fresh".to_string());
        status.daemon_freshness = Some(fresh_daemon_freshness());
        let mut connect = connected_direct_connect_report("lab");
        connect.local_url = session.local_url.clone();
        connect.remote_daemon_pid = session.remote_daemon_pid;
        connect.tunnel_pid = connect_tunnel_pid;

        let error =
            authoritative_status_for_preflight_with_transport(status, Some(&connect), loopback)
                .expect_err("mixed tunnel evidence cannot establish ownership");

        assert!(
            error.message.contains("tunnel evidence is mixed"),
            "{connect_tunnel_pid:?}"
        );
    }
}

#[cfg(unix)]
fn serve_preflight_probe(listener: &std::net::TcpListener, path: &str, body: &str) {
    use std::io::{Read, Write};
    let (mut stream, _) = listener.accept().expect("daemon request");
    let mut request = [0; 4096];
    let length = stream.read(&mut request).expect("read request");
    assert!(
        String::from_utf8_lossy(&request[..length]).starts_with(&format!("GET {path} HTTP/1.1"))
    );
    stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}").as_bytes()).expect("daemon response");
}

#[test]
fn in_process_connect_authority_keeps_its_owned_tunnel_alive_through_admission_and_cleanup() {
    use std::net::TcpListener;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("daemon listener");
    let address = listener.local_addr().expect("daemon address");
    let daemon = std::thread::spawn(move || {
        // Health counts no restart blockers; the describe snapshot still
        // shows restart-safe work occupying capacity. Only a running job
        // holds a slot; a queued one is a waiter (#19863).
        serve_preflight_probe(&listener, "/health", PREFLIGHT_HEALTH);
        serve_preflight_probe(
            &listener,
            "/runner/describe",
            &preflight_describe_body_with_job(1, Some("running")),
        );
    });
    let tunnel = Arc::new(Mutex::new(None));
    let session = Arc::new(Mutex::new(None));
    let mut connected = connected_direct_status("lab", None);
    connected.connected = true;
    connected.state = super::super::RunnerSessionState::Connected;
    connected.daemon_freshness = Some(DaemonFreshnessReport {
        fresh: true,
        stale_reason_code: None,
        restartable: false,
        lease_id: Some("lease-fresh".to_string()),
        pid: Some(1467759),
        recovery_evidence: None,
        ownership_evidence: None,
        daemon_version: None,
        daemon_build_identity: None,
        runtime_paths: None,
        active_jobs: 0,
        termination_evidence: None,
        repair_plan: Vec::new(),
    });
    connected.active_job_state = RunnerActiveJobState::Available;
    let selection = LabRunnerSelection {
        runner_id: "lab".to_string(),
        source: LabRunnerSelectionSource::Explicit,
        mode: RunnerTunnelMode::DirectSsh,
    };
    let initial = RunnerStatusReport {
        runner_id: "lab".to_string(),
        connected: false,
        state: super::super::RunnerSessionState::Disconnected,
        session: None,
        stale_daemon: None,
        configured_job_binary_build_identity: None,
        daemon_freshness: None,
        active_jobs: Vec::new(),
        active_runner_jobs: Vec::new(),
        active_job_count: 0,
        stale_runner_jobs: Vec::new(),
        stale_runner_job_count: 0,
        active_job_state: RunnerActiveJobState::NotQueried,
        active_job_source: None,
        active_job_error: None,
        recent_observation_failure: None,
        session_path: "/tmp/lab.json".to_string(),
    };
    let connect_tunnel = Arc::clone(&tunnel);
    let connect_session = Arc::clone(&session);
    let prepared = prepare_lab_runner_for_offload_with(
        &selection,
        |_| Ok(initial.clone()),
        |_| {
            let mut child = Command::new("sh");
            child.args(["-c", "sleep 60"]);
            unsafe {
                child.pre_exec(|| {
                    if libc::setpgid(0, 0) == 0 {
                        Ok(())
                    } else {
                        Err(std::io::Error::last_os_error())
                    }
                });
            }
            let child = child.spawn().expect("spawn owned tunnel");
            let tunnel_pid = child.id();
            let tunnel_identity = match (0..10)
                .find_map(|_| {
                    let identity = homeboy_core::process::process_start_identity(tunnel_pid)
                        .expect("inspect tunnel");
                    if identity.is_none() {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    identity
                })
                .expect("live tunnel identity")
            {
                homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks } => {
                    RunnerTunnelProcessStartIdentity::Linux { starttime_ticks }
                }
                homeboy_core::process::ProcessStartIdentity::Macos {
                    start_seconds,
                    start_microseconds,
                } => RunnerTunnelProcessStartIdentity::Macos {
                    start_seconds,
                    start_microseconds,
                },
            };
            let mut session = connected_direct_session("lab", Some(&format!("http://{address}")));
            session.local_port = Some(address.port());
            session.tunnel_pid = Some(tunnel_pid);
            session.tunnel_process_start_identity = Some(tunnel_identity);
            session.remote_daemon_pid = Some(1467759);
            session.remote_daemon_lease_id = Some("lease-fresh".to_string());
            let mut report = connected_direct_connect_report("lab");
            report.local_url = session.local_url.clone();
            report.tunnel_pid = Some(tunnel_pid);
            report.remote_daemon_pid = session.remote_daemon_pid;
            *connect_tunnel.lock().expect("tunnel lock") = Some(child);
            *connect_session.lock().expect("session lock") = Some(session);
            Ok((report, 0))
        },
    )
    .expect("in-process connect authority preparation");

    assert!(matches!(prepared, LabRunnerPreparation::Ready { .. }));
    let session = session
        .lock()
        .expect("session lock")
        .clone()
        .expect("prepared session");
    let tunnel_pid = session.tunnel_pid.expect("tunnel PID");
    let mut report = connected_direct_connect_report("lab");
    report.local_url = session.local_url.clone();
    report.tunnel_pid = Some(tunnel_pid);
    report.remote_daemon_pid = session.remote_daemon_pid;
    connected.session = Some(session.clone());
    let (availability, admitted) = preflight_lab_runner_availability_from_status_with_transport(
        &selection,
        |_| Ok(connected.clone()),
        Some(1),
        Some(&report),
        false,
    )
    .expect("live owned tunnel reconciles capacity after connect returns");
    assert_eq!(admitted.active_job_count, 1);
    assert!(
        !availability.accepts_jobs,
        "the restart-safe job still occupies the slot"
    );
    assert!(homeboy_engine_primitives::command::process_is_running(
        tunnel_pid
    ));
    assert_eq!(
        admitted.session.expect("session").tunnel_pid,
        Some(tunnel_pid)
    );

    crate::connection::terminate_tunnel_if_owned(&session);
    let _ = tunnel
        .lock()
        .expect("tunnel lock")
        .as_mut()
        .expect("owned tunnel")
        .wait()
        .expect("reap tunnel");
    assert!(!homeboy_engine_primitives::command::process_is_running(
        tunnel_pid
    ));
    daemon.join().expect("daemon");
}

#[test]
fn stale_disconnected_projection_rejects_reused_tunnel_identity_before_health() {
    let mut status = unreachable_health_status("lab", false);
    let session = status.session.as_mut().expect("session");
    session.local_url = Some("http://127.0.0.1:55626".to_string());
    session.local_port = Some(55626);
    session.tunnel_pid = Some(std::process::id());
    session.tunnel_process_start_identity = Some(RunnerTunnelProcessStartIdentity::Macos {
        start_seconds: 1,
        start_microseconds: 2,
    });
    session.remote_daemon_pid = Some(1467759);
    session.remote_daemon_lease_id = Some("lease-fresh".to_string());
    status.daemon_freshness = Some(DaemonFreshnessReport {
        fresh: true,
        stale_reason_code: None,
        restartable: false,
        lease_id: Some("lease-fresh".to_string()),
        pid: Some(1467759),
        recovery_evidence: None,
        ownership_evidence: None,
        daemon_version: None,
        daemon_build_identity: None,
        runtime_paths: None,
        active_jobs: 0,
        termination_evidence: None,
        repair_plan: Vec::new(),
    });
    let mut connect = connected_direct_connect_report("lab");
    connect.local_url = Some("http://127.0.0.1:55626".to_string());
    connect.tunnel_pid = Some(std::process::id());
    connect.remote_daemon_pid = Some(1467759);

    let error = authoritative_status_for_preflight_with_transport(status, Some(&connect), false)
        .expect_err("reused tunnel identity is rejected before endpoint probing");

    assert!(error.message.contains("tunnel is no longer owned"));
}

#[test]
fn stale_disconnected_projection_rejects_mismatched_or_omitted_health_coordinates() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    for (coordinate, health) in [
        (
            "mismatched lease",
            r#"{"freshness":{"fresh":true,"stale_reason_code":null,"restartable":false,"lease_id":"lease-other","pid":1467759,"recovery_evidence":null,"ownership_evidence":null,"daemon_version":null,"daemon_build_identity":null,"runtime_paths":null,"active_jobs":0,"termination_evidence":null,"repair_plan":[]},"pid":1467759,"build_identity":{"display":"homeboy 0.0.0+test"}}"#,
        ),
        (
            "lease",
            r#"{"freshness":{"fresh":true,"stale_reason_code":null,"restartable":false,"lease_id":null,"pid":1467759,"recovery_evidence":null,"ownership_evidence":null,"daemon_version":null,"daemon_build_identity":null,"runtime_paths":null,"active_jobs":0,"termination_evidence":null,"repair_plan":[]},"pid":1467759,"build_identity":{"display":"homeboy 0.0.0+test"}}"#,
        ),
        (
            "pid",
            r#"{"freshness":{"fresh":true,"stale_reason_code":null,"restartable":false,"lease_id":"lease-fresh","pid":null,"recovery_evidence":null,"ownership_evidence":null,"daemon_version":null,"daemon_build_identity":null,"runtime_paths":null,"active_jobs":0,"termination_evidence":null,"repair_plan":[]},"pid":null,"build_identity":{"display":"homeboy 0.0.0+test"}}"#,
        ),
        (
            "build identity",
            r#"{"freshness":{"fresh":true,"stale_reason_code":null,"restartable":false,"lease_id":"lease-fresh","pid":1467759,"recovery_evidence":null,"ownership_evidence":null,"daemon_version":null,"daemon_build_identity":null,"runtime_paths":null,"active_jobs":0,"termination_evidence":null,"repair_plan":[]},"pid":1467759}"#,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").expect("daemon listener");
        let address = listener.local_addr().expect("daemon address");
        let daemon = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("health request");
            let mut request = [0; 4096];
            let length = stream.read(&mut request).expect("read request");
            assert!(String::from_utf8_lossy(&request[..length]).starts_with("GET /health HTTP/1.1"));
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{health}").as_bytes()).expect("health response");
        });
        let mut status = connected_direct_status("lab", None);
        status.connected = false;
        status.state = super::super::RunnerSessionState::Disconnected;
        status.session = Some(connected_direct_session(
            "lab",
            Some(&format!("http://{address}")),
        ));
        let session = status.session.as_mut().expect("session");
        session.local_port = Some(address.port());
        session.tunnel_pid = Some(std::process::id());
        session.tunnel_process_start_identity = Some(current_process_tunnel_identity());
        session.remote_daemon_pid = Some(1467759);
        session.remote_daemon_lease_id = Some("lease-fresh".to_string());
        status.daemon_freshness = Some(fresh_daemon_freshness());
        let mut connect = connected_direct_connect_report("lab");
        connect.local_url = Some(format!("http://{address}"));
        connect.tunnel_pid = Some(std::process::id());
        connect.remote_daemon_pid = Some(1467759);
        let error = preflight_lab_runner_availability_from_status_with_transport(
            &selection(LabRunnerSelectionSource::Explicit),
            |_| Ok(status.clone()),
            Some(1),
            Some(&connect),
            false,
        )
        .expect_err("omitted coordinate is rejected");
        daemon.join().expect("daemon");
        assert!(
            error.message.contains("health did not match"),
            "{coordinate}"
        );
    }
}

#[test]
fn disconnected_projection_is_only_authorized_by_matching_connect_evidence() {
    let admitted = authoritative_status_for_preflight_with_transport(
        unreachable_health_status("lab", false),
        None,
        false,
    )
    .expect("ordinary status");
    assert!(!admitted.connected);

    let error = authoritative_status_for_preflight_with_transport(
        unreachable_health_status("lab", false),
        Some(&connected_direct_connect_report("lab")),
        true,
    )
    .expect_err("nonconverged daemon evidence is not admitted");
    assert!(error.message.contains("did not converge"));
}

#[test]
fn an_unreachable_runner_waits_and_an_incompatible_one_refuses() {
    use crate::lab::offload::metadata::{
        capability_admission_error, direct_runner_capability_handshake, stale_runner_homeboy_error,
    };
    use homeboy_core::admission_verdict::AdmissionVerdict;
    use homeboy_lab_contract::{negotiate_lab_capability_handshake, LAB_CONTRACT_VERSION};

    let stopped = crate::test_support::RefusedEndpoint::reserve();
    let endpoint = stopped.url();
    let mut status = unreachable_health_status("lab", false);
    let session = status.session.as_mut().unwrap();
    session.local_url = Some(endpoint.clone());
    session.local_port = reqwest::Url::parse(&endpoint).unwrap().port();
    session.remote_daemon_pid = Some(1467759);
    session.remote_daemon_lease_id = Some("lease-fresh".into());
    status.daemon_freshness = Some(fresh_daemon_freshness());
    let mut connect = connected_direct_connect_report("lab");
    connect.local_url = Some(endpoint.clone());
    connect.remote_daemon_pid = Some(1467759);
    let preflight = |status, connect: &RunnerConnectReport, loopback| {
        authoritative_status_for_preflight_with_transport(status, Some(connect), loopback)
            .unwrap_err()
    };

    // A local runner does not need an SSH command observation, so the actual
    // daemon version probe is the first network operation in this fixture.
    let mut runner = crate::test_support::ssh_runner();
    runner.kind = crate::RunnerKind::Local;
    let daemon_version =
        direct_runner_capability_handshake(&runner, &status, "homeboy").unwrap_err();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let responding = format!("http://{}", listener.local_addr().unwrap());
    let daemon = std::thread::spawn(move || {
        let body = serde_json::json!({
            "version": "incompatible-daemon",
            "lab_contract_version": LAB_CONTRACT_VERSION + 1,
        });
        for _ in 0..2 {
            serve_preflight_probe(&listener, "/version", &body.to_string());
        }
    });
    let (capabilities, contract_version) =
        crate::daemon_http_lab_handoff_capabilities(&responding).unwrap();
    let mut no_session = status.clone();
    no_session.session = None;
    let mut handshake =
        direct_runner_capability_handshake(&runner, &no_session, "homeboy").unwrap();
    handshake.daemon.lab_contract_version = contract_version;
    handshake.daemon_capabilities = capabilities;
    let incompatible = negotiate_lab_capability_handshake(&handshake);
    assert_eq!(
        incompatible.rejection_code,
        Some(homeboy_lab_contract::LabAdmissionRejection::LabContractVersionMismatch)
    );
    let missing_telemetry =
        crate::execution::daemon::require_lab_telemetry(&responding, "lab").unwrap_err();
    daemon.join().unwrap();

    let mut not_converged = connect.clone();
    not_converged.remote_daemon_pid = Some(42);
    let mut unowned_status = status.clone();
    let session = unowned_status.session.as_mut().unwrap();
    session.tunnel_pid = Some(std::process::id());
    session.tunnel_process_start_identity = Some(RunnerTunnelProcessStartIdentity::Macos {
        start_seconds: 1,
        start_microseconds: 2,
    });
    let mut unowned_connect = connect.clone();
    unowned_connect.tunnel_pid = session.tunnel_pid;
    let mut stale_paths = status.clone();
    stale_paths.stale_daemon = Some(stale_runtime_path_warning("lab"));
    let stale_binary = stale_runner_homeboy_error("lab", "homeboy", &status);
    let fresh_submission = crate::lab_selection::lab_runner_availability_error(
        "cook",
        Some(&crate::RunnerAvailability::from_status_parts(
            "lab",
            false,
            false,
            0,
            &RunnerActiveJobState::NotQueried,
            None,
        )),
        Some(&status),
        Vec::new(),
    );

    use ErrorCode::{RunnerCapabilityMissing, RunnerLabUnavailable, ValidationInvalidArgument};
    for (case, error, wait, code) in [
        (
            "daemon version probe",
            daemon_version,
            true,
            RunnerLabUnavailable,
        ),
        (
            "runner command probe",
            crate::connection::admission_probe_unavailable("runner_command", "SSH unavailable"),
            true,
            RunnerLabUnavailable,
        ),
        (
            "telemetry probe",
            crate::execution::daemon::require_lab_telemetry(&endpoint, "lab").unwrap_err(),
            true,
            RunnerLabUnavailable,
        ),
        (
            "nonconverged evidence",
            preflight(status.clone(), &not_converged, true),
            true,
            RunnerLabUnavailable,
        ),
        (
            "unowned tunnel",
            preflight(unowned_status, &unowned_connect, false),
            true,
            RunnerLabUnavailable,
        ),
        (
            "health probe",
            preflight(status.clone(), &connect, true),
            true,
            RunnerLabUnavailable,
        ),
        (
            "incompatible daemon",
            capability_admission_error("lab", &incompatible, false),
            false,
            RunnerCapabilityMissing,
        ),
        (
            "missing telemetry",
            missing_telemetry,
            false,
            RunnerCapabilityMissing,
        ),
        (
            "version drift",
            stale_binary,
            false,
            ValidationInvalidArgument,
        ),
        (
            "stale runtime paths",
            preflight(stale_paths, &connect, true),
            false,
            ValidationInvalidArgument,
        ),
        (
            "mixed tunnel",
            preflight(status.clone(), &unowned_connect, true),
            false,
            ValidationInvalidArgument,
        ),
        (
            "missing remote tunnel PID",
            preflight(status, &connect, false),
            false,
            ValidationInvalidArgument,
        ),
        (
            "fresh disconnected submission",
            fresh_submission,
            false,
            ValidationInvalidArgument,
        ),
    ] {
        assert_eq!(error.code, code, "{case}: {error:?}");
        assert_eq!(
            AdmissionVerdict::for_error(&error).is_wait(),
            wait,
            "{case}: {error:?}"
        );
        if wait {
            assert_eq!(error.details["substrate_wait"], "runner_connect", "{case}");
            assert_eq!(error.retryable, Some(true), "{case}");
        }
    }
}

#[test]
fn lab_runner_preparation_uses_already_connected_runner() {
    let prepared = prepare_lab_runner_for_offload_with(
        &selection(LabRunnerSelectionSource::Explicit),
        |runner_id| {
            Ok(status_report(
                runner_id,
                true,
                Some(connected_direct_session(
                    runner_id,
                    Some("http://127.0.0.1:1234"),
                )),
            ))
        },
        |_| panic!("connected runner should not reconnect"),
    )
    .expect("prepared");

    assert!(matches!(prepared, LabRunnerPreparation::Ready { .. }));
}

#[test]
fn lab_runner_preparation_falls_back_for_stale_default_runtime_paths() {
    let prepared = prepare_lab_runner_for_offload_with(
        &selection(LabRunnerSelectionSource::Default),
        |runner_id| {
            let mut status = status_report(
                runner_id,
                true,
                Some(connected_direct_session(
                    runner_id,
                    Some("http://127.0.0.1:1234"),
                )),
            );
            status.stale_daemon = Some(stale_runtime_path_warning(runner_id));
            Ok(status)
        },
        |_| panic!("stale runtime daemon should not dispatch or reconnect automatically"),
    )
    .expect("prepared");

    assert!(
        matches!(prepared, LabRunnerPreparation::FallBackLocal { refusal }
        if !refusal.transient && refusal.reason == format!("connected runner `lab` daemon runtime is stale after runner-side rebuilds or path changes; restart the active daemon with `homeboy runner refresh-homeboy lab --ref {}`", crate::controller_refresh_ref()))
    );
}

#[test]
fn explicit_stale_daemon_without_ownership_proof_offers_no_unauthorized_repair() {
    let mut ambiguous = restartable_daemon_freshness();
    ambiguous.stale_reason_code = Some(DaemonStaleReasonCode::LeaseCorrupt);
    ambiguous.recovery_evidence = Some(DaemonRecoveryEvidence::Unavailable);
    ambiguous.ownership_evidence = Some("ambiguous remote daemon candidates".to_string());
    ambiguous.repair_plan = vec![DaemonRepairStep::text(
        "runner_connect",
        "homeboy runner connect lab",
    )];

    for freshness in [restartable_daemon_freshness(), ambiguous] {
        let err = prepare_lab_runner_for_offload_with(
            &selection(LabRunnerSelectionSource::Explicit),
            |runner_id| {
                let mut status = status_report(
                    runner_id,
                    true,
                    Some(connected_direct_session(
                        runner_id,
                        Some("http://127.0.0.1:1234"),
                    )),
                );
                status.stale_daemon = Some(stale_daemon_warning(runner_id));
                status.daemon_freshness = Some(freshness.clone());
                Ok(status)
            },
            |_| panic!("stale daemon drift must not reconnect during handoff"),
        )
        .expect_err("explicit stale daemon should require an explicit refresh");

        // Incomplete ownership proof takes the terminal ownership-blocker
        // branch: no stale-daemon line, refresh/doctor command, or repair
        // plan step is authorized without that proof.
        let rendered = format!(
            "{} {}",
            err.message,
            serde_json::to_string(&err.details).expect("serialize error details")
        );
        assert_eq!(err.details["refused_by"], "readiness");
        assert_eq!(err.details["runner_state"]["connected"], true);
        assert!(err
            .message
            .contains("typed ownership evidence is insufficient"));
        if let Some(evidence) = &freshness.ownership_evidence {
            assert!(rendered.contains(evidence.as_str()));
        }
        assert!(!err.message.contains("daemon is stale"));
        assert!(!rendered.contains("homeboy runner doctor lab --scope lab-offload"));
        assert!(!rendered.contains("runner_connect"));
        assert!(err
            .details
            .get(homeboy_core::error::ACTIONS_DETAILS_KEY)
            .is_none());
    }
}

#[test]
fn concurrent_stale_handoffs_preserve_the_shared_tunnel() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Barrier,
    };

    let selection = selection(LabRunnerSelectionSource::Default);
    let barrier = Arc::new(Barrier::new(5));
    let reconnects = Arc::new(AtomicUsize::new(0));
    let handoffs: Vec<_> = (0..5)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let reconnects = Arc::clone(&reconnects);
            let selection = selection.clone();
            std::thread::spawn(move || {
                barrier.wait();
                prepare_lab_runner_for_offload_with(
                    &selection,
                    |runner_id| {
                        let mut status = status_report(
                            runner_id,
                            true,
                            Some(connected_direct_session(
                                runner_id,
                                Some("http://127.0.0.1:63378"),
                            )),
                        );
                        status.stale_daemon = Some(stale_daemon_warning(runner_id));
                        status.daemon_freshness = Some(restartable_daemon_freshness());
                        Ok(status)
                    },
                    |_| {
                        reconnects.fetch_add(1, Ordering::SeqCst);
                        unreachable!("stale handoff must not reconnect")
                    },
                )
            })
        })
        .collect();

    for handoff in handoffs {
        assert!(matches!(
            handoff.join().expect("handoff thread"),
            Ok(LabRunnerPreparation::FallBackLocal { .. })
        ));
    }
    assert_eq!(reconnects.load(Ordering::SeqCst), 0);
}

#[test]
fn concurrent_unreachable_health_handoffs_connect_once() {
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Barrier,
    };

    let selection = LabRunnerSelection {
        runner_id: "lab-unreachable-health".to_string(),
        source: LabRunnerSelectionSource::Explicit,
        mode: RunnerTunnelMode::DirectSsh,
    };
    let barrier = Arc::new(Barrier::new(5));
    let connected = Arc::new(AtomicBool::new(false));
    let connects = Arc::new(AtomicUsize::new(0));
    let handoffs: Vec<_> = (0..5)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let connected = Arc::clone(&connected);
            let connects = Arc::clone(&connects);
            let selection = selection.clone();
            std::thread::spawn(move || {
                barrier.wait();
                prepare_lab_runner_for_offload_with(
                    &selection,
                    |runner_id| {
                        Ok(unreachable_health_status(
                            runner_id,
                            connected.load(Ordering::SeqCst),
                        ))
                    },
                    |runner_id| {
                        connects.fetch_add(1, Ordering::SeqCst);
                        connected.store(true, Ordering::SeqCst);
                        Ok((connected_direct_connect_report(runner_id), 0))
                    },
                )
            })
        })
        .collect();

    for handoff in handoffs {
        assert!(matches!(
            handoff.join().expect("handoff thread").expect("handoff"),
            LabRunnerPreparation::Ready { .. }
        ));
    }
    assert_eq!(connects.load(Ordering::SeqCst), 1);
}

#[test]
fn compatible_reconnect_wait_reuses_the_owner_session_without_a_second_tunnel() {
    crate::test_support::with_isolated_home(|_| {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let owner = homeboy_core::runtime_promotion::acquire("runner daemon reconnect", "lab")
            .expect("owner lease");
        let connects = Arc::new(AtomicUsize::new(0));
        connects.fetch_add(1, Ordering::SeqCst);
        let contender_connects = Arc::clone(&connects);
        let contender = std::thread::spawn(move || {
            reconnect_after_compatible_lease_with(
                "lab",
                || {
                    homeboy_core::runtime_promotion::acquire_waiting_for_compatible(
                        "runner daemon reconnect",
                        "lab",
                        std::time::Duration::from_secs(1),
                        |_| {},
                    )
                    .map(drop)
                },
                || {
                    Ok(status_report(
                        "lab",
                        true,
                        Some(connected_direct_session(
                            "lab",
                            Some("http://127.0.0.1:63378"),
                        )),
                    ))
                },
                || {
                    contender_connects.fetch_add(1, Ordering::SeqCst);
                    panic!("compatible owner session must be reused without a second connect")
                },
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(owner);

        let (report, exit_code) = contender
            .join()
            .expect("contender thread")
            .expect("compatible handoff");
        assert_eq!(exit_code, 0);
        assert!(report.connected);
        assert_eq!(report.local_url.as_deref(), Some("http://127.0.0.1:63378"));
        assert_eq!(connects.load(Ordering::SeqCst), 1);
    });
}

#[test]
fn compatible_reconnect_wait_preserves_timeout_diagnostics_without_connecting() {
    let timeout = Error::new(
        ErrorCode::RuntimePromotionWaitTimeout,
        "runtime promotion wait timed out after 30s behind pid 42 operation `runner daemon reconnect` target `lab`".to_string(),
        serde_json::json!({
            "queue_state": "timed_out_waiting_for_compatible_owner",
            "holder_pid": 42,
            "holder_operation": "runner daemon reconnect",
            "target": "lab",
        }),
    );
    let error = reconnect_after_compatible_lease_with(
        "lab",
        || Err(timeout),
        || unreachable!("timed-out wait must not read or adopt a session"),
        || unreachable!("timed-out wait must not open a second tunnel"),
    )
    .expect_err("bounded lease wait propagates its diagnostic");

    assert_eq!(error.code, ErrorCode::RuntimePromotionWaitTimeout);
    assert_eq!(
        error.details["queue_state"],
        "timed_out_waiting_for_compatible_owner"
    );
    assert_eq!(error.details["holder_pid"], 42);
}

#[test]
fn direct_session_without_daemon_url_falls_back_for_default_and_errors_for_explicit() {
    let prepare = |source| {
        prepare_lab_runner_for_offload_with(
            &selection(source),
            |runner_id| {
                Ok(status_report(
                    runner_id,
                    true,
                    Some(connected_direct_session(runner_id, None)),
                ))
            },
            |_| panic!("stale connected session should not reconnect during preflight"),
        )
    };

    assert!(
        matches!(prepare(LabRunnerSelectionSource::Default).expect("prepared"),
        LabRunnerPreparation::FallBackLocal { refusal }
        if refusal.transient && refusal.reason == "direct SSH runner `lab` has no local daemon URL; reconnect it with `homeboy runner connect lab`")
    );

    let err = prepare(LabRunnerSelectionSource::Explicit)
        .expect_err("explicit stale session should error");
    assert_eq!(err.details["refused_by"], "readiness");
    assert!(err.message.contains("no local daemon URL"));
    assert!(err
        .details
        .get("tried")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .any(|suggestion| suggestion
            .as_str()
            .is_some_and(|value| value.contains("homeboy runner connect lab"))));
}

#[test]
fn lab_runner_preparation_falls_back_when_connected_status_has_no_session() {
    let prepared = prepare_lab_runner_for_offload_with(
        &selection(LabRunnerSelectionSource::Default),
        |runner_id| Ok(status_report(runner_id, true, None)),
        |_| panic!("an incomplete connected status must not reconnect during preflight"),
    )
    .expect("automatic placement should fall back");

    assert!(
        matches!(prepared, LabRunnerPreparation::FallBackLocal { refusal }
        if refusal.transient && refusal.reason == "connected runner `lab` has no connected daemon session; reconnect it with `homeboy runner connect lab`")
    );
}

#[test]
fn lab_runner_preparation_connects_disconnected_runner() {
    let prepared = prepare_lab_runner_for_offload_with(
        &selection(LabRunnerSelectionSource::Explicit),
        |runner_id| Ok(status_report(runner_id, false, None)),
        |runner_id| {
            let mut report = connected_direct_connect_report(runner_id);
            report.local_url = Some("http://127.0.0.1:1234".to_string());
            Ok((report, 0))
        },
    )
    .expect("prepared");

    assert!(matches!(prepared, LabRunnerPreparation::Ready { .. }));
}

fn selection(source: LabRunnerSelectionSource) -> LabRunnerSelection {
    LabRunnerSelection {
        runner_id: "lab".to_string(),
        source,
        mode: RunnerTunnelMode::DirectSsh,
    }
}

fn status_report(
    runner_id: &str,
    connected: bool,
    session: Option<super::super::RunnerSession>,
) -> RunnerStatusReport {
    RunnerStatusReport {
        runner_id: runner_id.to_string(),
        connected,
        state: if connected {
            super::super::RunnerSessionState::Connected
        } else {
            super::super::RunnerSessionState::Disconnected
        },
        session,
        stale_daemon: None,
        configured_job_binary_build_identity: None,
        daemon_freshness: None,
        active_jobs: Vec::new(),
        active_runner_jobs: Vec::new(),
        active_job_count: 0,
        stale_runner_jobs: Vec::new(),
        stale_runner_job_count: 0,
        active_job_state: RunnerActiveJobState::NotQueried,
        active_job_source: None,
        active_job_error: None,
        recent_observation_failure: None,
        session_path: "/tmp/lab.json".to_string(),
    }
}

fn ssh_failure_connect_report(runner_id: &str) -> RunnerConnectReport {
    RunnerConnectReport {
        mode: None,
        role: None,
        connected: false,
        local_url: None,
        remote_daemon_address: None,
        remote_daemon_pid: None,
        homeboy_version: None,
        homeboy_build_identity: None,
        session_path: Some("/tmp/lab.json".to_string()),
        failure_kind: Some(super::super::RunnerFailureKind::SshFailure),
        failure_message: Some("SSH connectivity check failed".to_string()),
        ..connected_direct_connect_report(runner_id)
    }
}

fn connected_direct_session(
    runner_id: &str,
    local_url: Option<&str>,
) -> super::super::RunnerSession {
    super::super::RunnerSession {
        runner_id: runner_id.to_string(),
        mode: RunnerTunnelMode::DirectSsh,
        role: super::super::RunnerSessionRole::Controller,
        server_id: Some(runner_id.to_string()),
        controller_id: None,
        broker_url: None,
        remote_daemon_address: Some("127.0.0.1:5678".to_string()),
        local_port: Some(1234),
        local_url: local_url.map(str::to_string),
        tunnel_pid: None,
        tunnel_process_start_identity: None,
        proxy_forward: None,
        remote_daemon_pid: Some(42),
        remote_daemon_lease_id: Some("lease-42".to_string()),
        homeboy_version: "homeboy 0.0.0".to_string(),
        homeboy_build_identity: Some("homeboy 0.0.0+test".to_string()),
        machine_id: None,
        connected_at: "2026-06-03T00:00:00Z".to_string(),
        worker_identity: None,
        worker_pid: None,
        last_seen_at: None,
    }
}

fn connected_direct_status(
    runner_id: &str,
    stale_daemon: Option<RunnerStaleDaemonWarning>,
) -> RunnerStatusReport {
    RunnerStatusReport {
        runner_id: runner_id.to_string(),
        connected: true,
        state: super::super::RunnerSessionState::Connected,
        session: Some(super::super::RunnerSession {
            runner_id: runner_id.to_string(),
            mode: RunnerTunnelMode::DirectSsh,
            role: super::super::RunnerSessionRole::Controller,
            server_id: None,
            controller_id: None,
            broker_url: None,
            remote_daemon_address: None,
            local_port: None,
            local_url: Some("http://127.0.0.1:9877".to_string()),
            tunnel_pid: None,
            tunnel_process_start_identity: None,
            proxy_forward: None,
            remote_daemon_pid: None,
            remote_daemon_lease_id: None,
            homeboy_version: "homeboy 0.0.0".to_string(),
            homeboy_build_identity: Some("homeboy 0.0.0+test".to_string()),
            machine_id: None,
            connected_at: "2026-06-03T00:00:00Z".to_string(),
            worker_identity: Some("worker-1".to_string()),
            worker_pid: Some(1234),
            last_seen_at: Some(chrono::Utc::now().to_rfc3339()),
        }),
        stale_daemon,
        configured_job_binary_build_identity: None,
        daemon_freshness: None,
        active_jobs: Vec::new(),
        active_runner_jobs: Vec::new(),
        active_job_count: 0,
        stale_runner_jobs: Vec::new(),
        stale_runner_job_count: 0,
        active_job_state: RunnerActiveJobState::Available,
        active_job_source: None,
        active_job_error: None,
        recent_observation_failure: None,
        session_path: "/tmp/lab.json".to_string(),
    }
}

fn unreachable_health_status(runner_id: &str, connected: bool) -> RunnerStatusReport {
    RunnerStatusReport {
        runner_id: runner_id.to_string(),
        connected,
        state: if connected {
            super::super::RunnerSessionState::Connected
        } else {
            super::super::RunnerSessionState::Disconnected
        },
        session: Some(connected_direct_session(
            runner_id,
            Some("http://127.0.0.1:63378"),
        )),
        stale_daemon: None,
        configured_job_binary_build_identity: None,
        daemon_freshness: None,
        active_jobs: Vec::new(),
        active_runner_jobs: Vec::new(),
        active_job_count: 0,
        stale_runner_jobs: Vec::new(),
        stale_runner_job_count: 0,
        active_job_state: RunnerActiveJobState::Unavailable,
        active_job_source: None,
        active_job_error: None,
        recent_observation_failure: None,
        session_path: "/tmp/lab-unreachable-health.json".to_string(),
    }
}

fn connected_direct_connect_report(runner_id: &str) -> RunnerConnectReport {
    RunnerConnectReport {
        runner_id: runner_id.to_string(),
        mode: Some(RunnerTunnelMode::DirectSsh),
        role: Some(super::super::RunnerSessionRole::Controller),
        connected: true,
        recorded: None,
        local_url: Some("http://127.0.0.1:63378".to_string()),
        broker_url: None,
        controller_id: None,
        remote_daemon_address: Some("127.0.0.1:5678".to_string()),
        tunnel_pid: None,
        remote_daemon_pid: Some(42),
        homeboy_version: Some("homeboy 0.0.0".to_string()),
        homeboy_build_identity: Some("homeboy 0.0.0+test".to_string()),
        session_path: Some("/tmp/lab-unreachable-health.json".to_string()),
        failure_kind: None,
        failure_message: None,
        failure_evidence: None,
        binary_convergence: None,
    }
}

fn current_process_tunnel_identity() -> RunnerTunnelProcessStartIdentity {
    match homeboy_core::process::process_start_identity(std::process::id())
        .expect("inspect current process")
        .expect("current process is live")
    {
        homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks } => {
            RunnerTunnelProcessStartIdentity::Linux { starttime_ticks }
        }
        homeboy_core::process::ProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        } => RunnerTunnelProcessStartIdentity::Macos {
            start_seconds,
            start_microseconds,
        },
    }
}

fn stale_daemon_warning(runner_id: &str) -> RunnerStaleDaemonWarning {
    RunnerStaleDaemonWarning::new(
        runner_id,
        "homeboy 0.218.0".to_string(),
        "homeboy 0.219.0".to_string(),
        Some("homeboy 0.218.0+aaaaaaaaaaaa".to_string()),
        Some("homeboy 0.219.0+bbbbbbbbbbbb".to_string()),
    )
}

fn restartable_daemon_freshness() -> DaemonFreshnessReport {
    DaemonFreshnessReport {
        fresh: false,
        stale_reason_code: Some(DaemonStaleReasonCode::LabContractVersionMismatch),
        restartable: true,
        lease_id: Some("lease".to_string()),
        pid: None,
        recovery_evidence: None,
        ownership_evidence: None,
        daemon_version: None,
        daemon_build_identity: None,
        runtime_paths: None,
        active_jobs: 0,
        termination_evidence: None,
        repair_plan: Vec::new(),
    }
}

fn fresh_daemon_freshness() -> DaemonFreshnessReport {
    DaemonFreshnessReport {
        fresh: true,
        stale_reason_code: None,
        restartable: false,
        lease_id: Some("lease-fresh".to_string()),
        pid: Some(1467759),
        recovery_evidence: None,
        ownership_evidence: None,
        daemon_version: None,
        daemon_build_identity: None,
        runtime_paths: None,
        active_jobs: 0,
        termination_evidence: None,
        repair_plan: Vec::new(),
    }
}

fn stale_runtime_path_warning(runner_id: &str) -> RunnerStaleDaemonWarning {
    RunnerStaleDaemonWarning::new(
        runner_id,
        "homeboy 0.219.0".to_string(),
        "homeboy 0.219.0".to_string(),
        Some("homeboy 0.219.0+aaaaaaaaaaaa".to_string()),
        Some("homeboy 0.219.0+bbbbbbbbbbbb".to_string()),
    )
    .with_runtime_paths(
        runner_id,
        vec![RunnerStaleRuntimePath {
            env: "HOMEBOY_SAMPLE_RUNTIME_COMPONENT_PATH".to_string(),
            path: "/home/chubes/Developer/sample-runtime".to_string(),
            loaded_fingerprint: "files=10".to_string(),
            current_fingerprint: "files=11".to_string(),
        }],
        Vec::new(),
    )
}
