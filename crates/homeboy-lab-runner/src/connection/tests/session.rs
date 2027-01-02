#![cfg(test)]

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use crate::RunnerDaemonVerification;

use super::*;

/// A disconnected session, a describe that lost a healthy tunnel, or a session
/// removed by a concurrent rotation each reconnect once and re-observe the
/// same daemon before admission.
#[test]
fn admission_reconnects_a_lost_tunnel_to_the_same_proven_daemon() {
    let session = direct_ssh_session("lease-live");
    let mut describe_lost = admission_status(&session, true);
    describe_lost.active_job_state = RunnerActiveJobState::Unavailable;
    let mut rotated = admission_status(&session, false);
    rotated.session = None;
    for (case, first) in [
        ("disconnected", admission_status(&session, false)),
        ("describe lost the tunnel", describe_lost),
        ("session rotated away", rotated),
    ] {
        let mut observations = [first, admission_status(&session, true)].into_iter();
        let mut reconnects = 0;
        let admitted = status_for_admission_with(
            "homeboy-lab",
            |_| Ok(observations.next().expect("bounded to two observations")),
            |_| {
                reconnects += 1;
                Ok(())
            },
        )
        .expect("admission reconnects the lost tunnel");

        assert_eq!(reconnects, 1, "{case}");
        assert!(admitted.connected, "{case}");
        assert_ne!(
            admitted.active_job_state,
            RunnerActiveJobState::Unavailable,
            "{case}"
        );
        assert_eq!(
            admitted
                .session
                .as_ref()
                .and_then(|session| session.remote_daemon_lease_id.as_deref()),
            Some("lease-live"),
            "{case}"
        );
    }
}

/// Admission with a recorded session only re-establishes the transport to
/// that daemon. An identity mismatch from `ensure_transport` is the answer:
/// admission never falls back to the full `connect` that could replace it.
#[test]
fn admission_with_a_recorded_session_never_reaches_connect() {
    let session = direct_ssh_session("lease-recorded");
    let error = status_for_admission_with(
        "homeboy-lab",
        |_| Ok(admission_status(&session, false)),
        |runner_id| {
            reach_runner_with(
                runner_id,
                |_| Ok(true),
                |runner_id| {
                    Err(transport::transport_error(
                        runner_id,
                        TransportFailure::IdentityMismatch,
                        "remote daemon health identity changed".to_string(),
                    ))
                },
                |_| panic!("admission with a recorded session must never reach connect"),
            )
        },
    )
    .expect_err("identity mismatch fails admission closed");

    assert_eq!(
        TransportFailure::of(&error),
        Some(TransportFailure::IdentityMismatch)
    );
}

#[test]
fn admission_refuses_a_lease_mismatch_without_retrying_status() {
    let session = direct_ssh_session("lease-recorded");
    let calls = std::cell::Cell::new(0);
    let error = status_for_admission_with(
        "homeboy-lab",
        |_| {
            calls.set(calls.get() + 1);
            Ok(admission_status(&session, false))
        },
        |_| {
            Err(Error::validation_invalid_argument(
                "runner",
                "live remote daemon lease `lease-live` does not match persisted session lease `lease-recorded`; refusing to replace the live daemon",
                Some("homeboy-lab".to_string()),
                None,
            ))
        },
    )
    .expect_err("lease mismatch remains fail-closed");

    assert_eq!(calls.get(), 1);
    assert!(error
        .message
        .contains("does not match persisted session lease"));
}

fn admission_status(session: &RunnerSession, connected: bool) -> RunnerStatusReport {
    RunnerStatusReport {
        runner_id: session.runner_id.clone(),
        connected,
        state: if connected {
            RunnerSessionState::Connected
        } else {
            RunnerSessionState::Disconnected
        },
        session: Some(session.clone()),
        stale_daemon: None,
        configured_job_binary_build_identity: None,
        daemon_freshness: None,
        active_jobs: Vec::new(),
        active_runner_jobs: Vec::new(),
        stale_runner_jobs: Vec::new(),
        active_job_count: 0,
        stale_runner_job_count: 0,
        active_job_state: RunnerActiveJobState::NotQueried,
        active_job_source: None,
        active_job_error: None,
        recent_observation_failure: None,
        session_path: "test".to_string(),
    }
}

#[test]
fn parses_daemon_envelope_after_noisy_stdout_preamble() {
    let envelope = parse_envelope(
        "Setting up Swift test infrastructure...\nSwift unavailable; Swift extension installed but not ready...\n{\"success\":true,\"data\":{\"action\":\"start\",\"address\":\"127.0.0.1:49152\",\"pid\":123,\"lease_id\":\"lease-1\"}}\n",
    )
    .expect("parse envelope after preamble");

    assert!(envelope.success);
    assert_eq!(
        envelope
            .data
            .unwrap()
            .get("address")
            .and_then(Value::as_str),
        Some("127.0.0.1:49152")
    );
}

#[test]
fn extracts_current_daemon_version_shape() {
    assert_eq!(
        daemon_version_from_body(&serde_json::json!({"version":"0.204.0"})),
        Some("0.204.0")
    );
    assert_eq!(
        daemon_version_from_body(&serde_json::json!({
            "success": true,
            "data": {"version": "0.281.2"}
        })),
        Some("0.281.2")
    );
    assert_eq!(
        daemon_identity_from_body(
            &serde_json::json!({"version":"0.228.13","build_identity":{"display":"homeboy 0.228.13+f7569a5e"}})
        ),
        Some("homeboy 0.228.13+f7569a5e")
    );
    assert_eq!(
        daemon_identity_from_body(&serde_json::json!({
            "success": true,
            "data": {
                "build_identity": {"display": "homeboy 0.281.2+b078972b3edd"}
            }
        })),
        Some("homeboy 0.281.2+b078972b3edd")
    );
    assert_eq!(
        daemon_identity_from_body(&serde_json::json!({"version":"0.228.13"})),
        None
    );
}

#[test]
fn extracts_daemon_lab_capabilities_from_supported_response_shapes() {
    let capabilities = serde_json::json!([
        {"id": "daemon-protocol", "version": 1},
        {"id": "artifact-transport", "version": 1}
    ]);

    for body in [
        serde_json::json!({"lab_handoff_capabilities": capabilities.clone()}),
        serde_json::json!({
            "success": true,
            "data": {"lab_handoff_capabilities": capabilities}
        }),
    ] {
        let parsed = daemon_lab_handoff_capabilities_from_body(&body)
            .expect("supported daemon capability response");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "daemon-protocol");
        assert_eq!(parsed[1].id, "artifact-transport");
    }
}

#[test]
fn missing_daemon_capabilities_are_empty_and_malformed_capabilities_fail() {
    let missing = daemon_lab_handoff_capabilities_from_body(&serde_json::json!({
        "success": true,
        "data": {}
    }))
    .expect("a successful observation can omit capabilities");
    assert!(missing.is_empty());

    let malformed = daemon_lab_handoff_capabilities_from_body(&serde_json::json!({
        "success": true,
        "data": {"lab_handoff_capabilities": "daemon-protocol"}
    }))
    .expect_err("malformed capabilities must fail closed");
    assert!(malformed.contains("malformed"));
}

#[test]
fn parses_self_identity_json_envelope() {
    let identity = parse_self_identity_output(
        r#"{"success":true,"data":{"machine_id":"machine-123","version":"0.228.13","display":"homeboy 0.228.13+19a41cd5102d"}}"#,
    )
    .expect("identity");

    assert_eq!(identity.version, "0.228.13");
    assert_eq!(identity.machine_id.as_deref(), Some("machine-123"));
    assert_eq!(
        identity.build_identity.as_deref(),
        Some("homeboy 0.228.13+19a41cd5102d")
    );
}

#[test]
fn release_only_display_resolves_identity_only_from_a_reported_commit() {
    for (body, expected) in [
        (
            r#"{"success":true,"data":{"version":"0.294.0","git_commit":"19a41cd5102d","git_dirty":false,"display":"homeboy 0.294.0"}}"#,
            Some("homeboy 0.294.0+19a41cd5102d"),
        ),
        (
            r#"{"success":true,"data":{"version":"0.294.0","display":"homeboy 0.294.0"}}"#,
            None,
        ),
    ] {
        let identity = parse_self_identity_output(body).expect("identity");
        assert_eq!(identity.build_identity.as_deref(), expected, "{body}");
    }
}

#[test]
fn identity_comparison_distinguishes_match_unverifiable_and_mismatch() {
    let exact = Some("homeboy 0.294.0+19a41cd5102d");
    assert_eq!(compare_identities(exact, exact), IdentityComparison::Match);
    assert_eq!(
        compare_identities(exact, None),
        IdentityComparison::Unverifiable
    );
    assert_eq!(
        compare_identities(exact, Some("homeboy 0.294.0+different")),
        IdentityComparison::Mismatch
    );
}

#[test]
fn identical_rendered_runtime_identities_are_current_without_refresh() {
    let identity = "homeboy 0.328.0+1e63f1ae0369";
    let warning = RunnerStaleDaemonWarning::new(
        "homeboy-lab",
        "0.328.0".to_string(),
        "0.328.0".to_string(),
        Some(identity.to_string()),
        Some(identity.to_string()),
    );

    assert_eq!(
        warning.mismatch_predicate,
        "daemon_configured_identity == equal"
    );
    assert!(warning.recovery_commands.is_empty());
    assert!(warning.refresh_command.is_empty());
    assert!(warning.message.contains("equal immutable identities"));
}

#[test]
fn persisted_session_version_drift_rejects_admission_with_bounded_recovery() {
    let identity = "homeboy 0.328.0+1e63f1ae0369";
    let warning = RunnerStaleDaemonWarning::new(
        "homeboy-lab",
        "0.328.0".to_string(),
        "0.328.0".to_string(),
        Some(identity.to_string()),
        Some(identity.to_string()),
    )
    .with_persisted_session_version("homeboy-lab", "0.327.9".to_string());

    assert_eq!(
        warning.mismatch_predicate,
        "session_homeboy_version != job_command_binary_version"
    );
    assert_eq!(warning.session_homeboy_version, "0.327.9");
    assert_eq!(warning.active_daemon_control_plane_version, "0.328.0");
    let actions = warning.safe_recovery_actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].id, "runner.refresh_homeboy");
    assert_eq!(
        actions[0].args,
        [
            "runner",
            "refresh-homeboy",
            "homeboy-lab",
            "--ref",
            &crate::controller_refresh_ref(),
        ]
    );
}

#[test]
fn observed_matching_daemon_identity_reconciles_stale_session_metadata() {
    let mut session = direct_ssh_session("lease-live");
    session.homeboy_version = "0.298.0".to_string();
    session.homeboy_build_identity = Some("homeboy 0.298.0+old".to_string());
    let configured = RemoteHomeboyIdentity {
        machine_id: None,
        version: "0.298.1".to_string(),
        build_identity: Some("homeboy 0.298.1+7d7b8e656466".to_string()),
        handoff: None,
    };

    assert!(reconcile_session_metadata(
        &mut session,
        "0.298.1",
        "homeboy 0.298.1+7d7b8e656466",
        &configured,
    ));
    assert_eq!(session.homeboy_version, "0.298.1");
    assert_eq!(
        session.homeboy_build_identity.as_deref(),
        Some("homeboy 0.298.1+7d7b8e656466")
    );
}

#[test]
fn different_build_identities_are_evidence_not_runtime_incompatibility() {
    let warning = RunnerStaleDaemonWarning::new(
        "homeboy-lab",
        "0.296.3".to_string(),
        "0.296.3".to_string(),
        Some("homeboy 0.296.3+daemon-build".to_string()),
        Some("homeboy 0.296.3+job-build".to_string()),
    );

    assert!(warning.message.contains("build identity"));
    assert!(warning.message.contains("homeboy 0.296.3+daemon-build"));
    assert!(warning.message.contains("homeboy 0.296.3+job-build"));
    assert!(!warning.message.contains("version `0.296.3` differs"));
    assert_eq!(
        warning.mismatch_predicate,
        "active_daemon_control_plane_build_identity != job_command_binary_build_identity"
    );
    let diagnostics = serde_json::to_value(&warning).expect("serialize rejection diagnostics");
    assert_eq!(
        diagnostics["active_daemon_control_plane_build_identity"],
        "homeboy 0.296.3+daemon-build"
    );
    assert_eq!(
        diagnostics["job_command_binary_build_identity"],
        "homeboy 0.296.3+job-build"
    );
    assert_eq!(
        diagnostics["mismatch_predicate"],
        "active_daemon_control_plane_build_identity != job_command_binary_build_identity"
    );
}

#[test]
fn runtime_path_drift_is_stale_and_names_the_changed_generation() {
    let warning = RunnerStaleDaemonWarning::new(
        "homeboy-lab",
        "0.296.3".to_string(),
        "0.296.3".to_string(),
        Some("homeboy 0.296.3+same-build".to_string()),
        Some("homeboy 0.296.3+same-build".to_string()),
    )
    .with_runtime_paths(
        "homeboy-lab",
        vec![RunnerStaleRuntimePath {
            env: "HOMEBOY_EXTENSION_PATH".to_string(),
            path: "/srv/extensions".to_string(),
            loaded_fingerprint: "sha256:old".to_string(),
            current_fingerprint: "sha256:new".to_string(),
        }],
        Vec::new(),
    );

    assert!(!daemon_runtime_is_current(
        &warning.stale_runtime_paths,
        &warning.changed_runtime_paths,
    ));
    assert!(warning.message.contains("HOMEBOY_EXTENSION_PATH"));
    assert!(warning.message.contains("sha256:old"));
    assert!(warning.message.contains("sha256:new"));
    assert!(warning.message.contains("runtime paths are stale"));
    assert_eq!(
        warning.mismatch_predicate,
        "runtime_paths.loaded != runtime_paths.configured"
    );
    assert_eq!(
        warning.recovery_commands,
        [format!(
            "homeboy runner refresh-homeboy homeboy-lab --ref {}",
            crate::controller_refresh_ref()
        )]
    );
}

#[test]
fn runtime_path_diagnostics_redact_sensitive_values_without_hiding_path_drift() {
    let warning = RunnerStaleDaemonWarning::new(
        "homeboy-lab",
        "0.328.0".to_string(),
        "0.328.0".to_string(),
        Some("homeboy 0.328.0+1e63f1ae0369".to_string()),
        Some("homeboy 0.328.0+1e63f1ae0369".to_string()),
    )
    .with_runtime_paths(
        "homeboy-lab",
        Vec::new(),
        vec![RunnerChangedRuntimePath {
            env: "HOMEBOY_EXTENSION_PATH".to_string(),
            loaded_path: Some("/srv/extensions?token=old-secret".to_string()),
            configured_path: Some("/srv/extensions?token=new-secret".to_string()),
        }],
    );

    let serialized = serde_json::to_string(&warning).expect("serialize path diagnostics");
    assert!(!serialized.contains("old-secret"));
    assert!(!serialized.contains("new-secret"));
    assert!(serialized.contains("/srv/extensions?token=[REDACTED]"));
    let actions = warning.safe_recovery_actions();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].id, "runner.refresh_homeboy");
}

#[test]
fn unverifiable_identity_warning_is_actionable_without_claiming_a_mismatch() {
    let warning = RunnerStaleDaemonWarning::new(
        "homeboy-lab",
        "0.294.0".to_string(),
        "0.294.0".to_string(),
        Some("homeboy 0.294.0+19a41cd5102d".to_string()),
        None,
    )
    .with_identity_unverifiable("homeboy-lab", "/opt/homeboy", true);

    assert!(warning.message.contains("could not be verified"));
    assert!(!warning.message.contains("different Homeboy build"));
    assert!(warning.message.contains("/opt/homeboy self identity"));
    assert_eq!(warning.safe_recovery_commands().len(), 1);
    let diagnostics = serde_json::to_value(warning.sanitized_for_output())
        .expect("serialize unverifiable identity");
    assert_eq!(
        diagnostics["mismatch_predicate"],
        "immutable_build_identity(active_daemon_control_plane_build_identity) && immutable_build_identity(job_command_binary_build_identity) == false"
    );
    assert_eq!(
        diagnostics["recovery_commands"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn stale_daemon_warning_with_unverified_ref_withholds_refresh_recovery_command() {
    let warning = RunnerStaleDaemonWarning::new(
        "homeboy-lab",
        "homeboy 0.201.3".to_string(),
        "homeboy 0.204.0".to_string(),
        Some("homeboy 0.201.3+old".to_string()),
        Some("homeboy 0.204.0+new".to_string()),
    );

    assert_eq!(warning.severity, "info");
    assert!(warning.message.contains("version `homeboy 0.201.3`"));
    assert!(warning.message.contains("version `homeboy 0.204.0`"));
    assert!(warning.message.contains("daemon control plane"));
    assert!(warning.message.contains("job command binary"));
    assert!(warning.message.contains("informational"));
    assert!(warning.safe_recovery_commands().is_empty());
    let diagnostics =
        serde_json::to_value(warning.sanitized_for_output()).expect("serialize stale warning");
    assert!(diagnostics.get("refresh_command").is_none());
    assert!(diagnostics.get("recovery_commands").is_none());
}

#[test]
fn parses_daemon_runtime_stale_paths_from_version_body() {
    let paths = daemon_runtime_stale_paths_from_body(&serde_json::json!({
        "version": "0.228.13",
        "runtime_paths": {
            "stale": [{
                "env": "HOMEBOY_SAMPLE_RUNTIME_COMPONENT_PATH",
                "path": "/home/chubes/Developer/sample-runtime",
                "loaded_fingerprint": "files=10",
                "current_fingerprint": "files=11"
            }]
        }
    }));

    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].env, "HOMEBOY_SAMPLE_RUNTIME_COMPONENT_PATH");
    assert_eq!(paths[0].loaded_fingerprint, "files=10");
    assert_eq!(paths[0].current_fingerprint, "files=11");
}

#[test]
fn changed_runtime_paths_reports_runner_config_changes_since_daemon_start() {
    let mut runner_env = HashMap::new();
    runner_env.insert(
        "HOMEBOY_SAMPLE_RUNTIME_COMPONENT_PATH".to_string(),
        "/home/chubes/Developer/sample-runtime@new".to_string(),
    );
    let loaded = daemon_runtime_loaded_paths_from_body(&serde_json::json!({
        "runtime_paths": {
            "loaded": [{
                "env": "HOMEBOY_SAMPLE_RUNTIME_COMPONENT_PATH",
                "path": "/home/chubes/Developer/sample-runtime@old",
                "fingerprint": "files=10"
            }]
        }
    }));

    let changed = changed_runtime_paths(&runner_env, &loaded);

    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].env, "HOMEBOY_SAMPLE_RUNTIME_COMPONENT_PATH");
    assert_eq!(
        changed[0].loaded_path.as_deref(),
        Some("/home/chubes/Developer/sample-runtime@old")
    );
    assert_eq!(
        changed[0].configured_path.as_deref(),
        Some("/home/chubes/Developer/sample-runtime@new")
    );
}

/// #11106 failure mode 1: the identity probe's error was discarded and the
/// unread "current" version was replaced with the session's own recorded
/// version, which made the version comparison trivially true and published a
/// fabricated current version. The failure must now be the report.
#[test]
fn failed_identity_probe_reports_the_error_instead_of_the_session_version() {
    let probe_error = "ssh: connect to host lab port 22: Connection refused";
    let warning = RunnerStaleDaemonWarning::probe_failed(
        "homeboy-lab",
        "0.328.0".to_string(),
        Some("homeboy 0.328.0+session".to_string()),
        "/opt/homeboy/bin/homeboy",
        probe_error.to_string(),
    );

    assert_eq!(warning.probe_error.as_deref(), Some(probe_error));
    assert!(
        warning.message.contains(probe_error),
        "the real probe failure must be visible: {}",
        warning.message
    );
    // The unread side is a sentinel, never a copy of the side it failed to
    // compare against.
    assert_eq!(warning.current_homeboy_version, "unverified");
    assert_ne!(
        warning.current_homeboy_version,
        warning.session_homeboy_version
    );
    assert!(warning.current_homeboy_build_identity.is_none());
    assert_eq!(warning.severity, "unknown");
    assert_eq!(warning.verification, RunnerDaemonVerification::ProbeFailed);
    assert_eq!(
        warning.compatibility_reason,
        Some("identity_probe_failed"),
        "the vague `with_identity_unverifiable` message is not the diagnosis"
    );
    assert!(warning.is_unverified());
    assert_eq!(
        warning.recovery_commands,
        ["homeboy runner doctor homeboy-lab --scope lab-offload"],
        "the answer to an unread binary is to re-probe it, not to replace it"
    );
}

#[test]
fn parses_remote_daemon_status_lease_as_single_source_of_truth() {
    let envelope = parse_envelope(
        r#"{"success":true,"data":{"action":"status","running":true,"fresh":true,"reachable":true,"state":{"lease_id":"lease-1","address":"127.0.0.1:49152","pid":123}}}"#,
    )
    .expect("parse envelope");
    let data = envelope.data.expect("status data");
    let status = remote_daemon::remote_daemon_status_from_data(&data);
    let daemon = status.daemon.expect("lease state");

    assert_eq!(daemon.lease_id.as_deref(), Some("lease-1"));
    assert_eq!(daemon.address, "127.0.0.1:49152");
    assert_eq!(daemon.pid, Some(123));
}

#[test]
fn remote_daemon_status_compact_unleased_producer_summary_reports_no_daemon() {
    // Actual daemon-status/v1 producer shape retained by full-transport-7.
    // The non-null summary carries desired-build metadata, not a live lease.
    let status = remote_daemon::remote_daemon_status_from_data(&serde_json::json!({
        "schema":"homeboy/daemon-status/v1", "action":"status", "running":false,
        "reachable":false, "fresh":false, "admits_work":false, "active_jobs":[],
        "daemon":{"active_build":null,"active_version":null,"address":null,
            "desired_build":"homeboy fixture+source","lease_id":null,"pid":null},
        "recovery":{"restartable":true,"replacement_blocked":false,"stale_reason_code":"lease_missing"}
    }));
    assert!(status.daemon.is_none());
}

#[test]
fn remote_daemon_status_compact_dead_pid_lease_reports_the_dead_holder() {
    // Compact daemon-status/v1 from a runner whose leased daemon was killed
    // (#15768). The code lives under `recovery`, not `freshness`; missing it
    // made connect refuse with "remote daemon is unreachable" forever.
    let status = remote_daemon::remote_daemon_status_from_data(&serde_json::json!({
        "schema":"homeboy/daemon-status/v1", "action":"status", "running":false,
        "reachable":false, "fresh":false, "admits_work":false, "active_jobs":[],
        "daemon":{"active_build":"homeboy fixture+source","active_version":"0.417.16",
            "address":"127.0.0.1:38315","desired_build":"homeboy fixture+source",
            "lease_id":"lease-dead","pid":859022},
        "owner_lock":{"state":"free"},
        "recovery":{"blocker":null,"replacement_blocked":false,"restartable":true,
            "stale_reason_code":"pid_dead"}
    }));
    assert!(status.daemon.is_some());
    assert_eq!(
        status.stale_reason_code,
        Some(DaemonStaleReasonCode::PidDead)
    );
}

#[test]
fn remote_daemon_status_running_or_reachable_ambiguous_summary_retains_owner() {
    for (running, reachable) in [(true, false), (false, true), (true, true)] {
        let status = remote_daemon::remote_daemon_status_from_data(&serde_json::json!({
            "running":running, "reachable":reachable, "fresh":false, "active_jobs":[],
            "daemon":{"address":null,"lease_id":null,"pid":null,"desired_build":"homeboy fixture+source"}
        }));
        assert!(
            status.daemon.is_some(),
            "ambiguous ownership is not absence"
        );
    }
}

#[test]
fn remote_daemon_status_unleased_summary_counts_shown_and_omitted_active_work() {
    let status = remote_daemon::remote_daemon_status_from_data(&serde_json::json!({
        "running":false,"reachable":false,"fresh":false,"active_jobs":[{"id":"retained-work"}],
        "truncation":{"active_jobs":{"omitted":2}},
        "daemon":{"address":null,"lease_id":null,"pid":null}
    }));
    assert_eq!(status.active_jobs, 3);
}

#[test]
fn terminal_reconciliation_routes_direct_sessions_to_the_daemon() {
    let session = direct_ssh_session("lease-live");
    let result = reconcile_terminal_jobs_for_session(&session, |url| Ok(format!("direct:{url}")))
        .expect("direct reconciliation route");

    assert!(result.starts_with("direct:http://"));
}

#[test]
fn test_open_loopback_tunnel_noops_for_local_runner() {
    let server = Server {
        id: "local".to_string(),
        aliases: Vec::new(),
        host: "127.0.0.1".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        kind: None,
        auth: None,
        env: HashMap::new(),
        runner: None,
    };

    let tunnel =
        open_loopback_tunnel_with_lifetime(&server, 49100, "127.0.0.1", 49200, true, false);

    assert!(tunnel.success);
    assert_eq!(tunnel.pid, None);
    assert_eq!(tunnel.stderr, "");
}

#[cfg(unix)]
#[test]
fn direct_ssh_tunnel_process_isolated_from_cook_command_cleanup() {
    let mut command = std::process::Command::new("sh");
    command.args(["-c", "sleep 60"]);
    let mut tunnel = super::super::remote_daemon::spawn_tunnel_process(&mut command)
        .expect("spawn tunnel process");
    let pid = tunnel.id() as libc::pid_t;

    unsafe {
        assert_eq!(libc::getpgid(pid), pid);
        assert_ne!(libc::getpgid(0), pid);
    }
    assert!(homeboy_engine_primitives::command::process_is_running(
        tunnel.id()
    ));

    super::terminate_pid(tunnel.id());
    let _ = tunnel.wait();
}

#[test]
fn connect_reports_local_runner_as_unsupported() {
    crate::test_support::with_isolated_home(|_| {
        crate::create(r#"{"id":"lab-local","kind":"local"}"#, false).expect("create runner");

        let (report, exit_code) = connect("lab-local").expect("connect report");

        assert_eq!(exit_code, 20);
        assert!(!report.connected);
        assert_eq!(report.failure_kind, Some(RunnerFailureKind::SshFailure));
        assert!(report
            .failure_message
            .as_deref()
            .unwrap_or_default()
            .contains("only SSH runners"));
    });
}

#[test]
fn full_status_projection_leaves_shared_state_and_observation_db_unchanged() {
    crate::test_support::with_isolated_home(|home| {
        crate::create(r#"{"id":"homeboy-lab","kind":"local"}"#, false).expect("create runner");
        homeboy_core::observation::ObservationStore::open_initialized()
            .expect("initialize shared observation database");
        let session = direct_ssh_session("lease-000");
        write_session(&session).expect("write disconnected direct session");
        let before = snapshot_directory(home.path());

        let report = status("homeboy-lab").expect("full runner status projection");

        assert!(!report.connected);
        assert_eq!(report.active_job_count, 0);
        assert_eq!(snapshot_directory(home.path()), before);
    });
}

#[test]
fn disconnected_session_reconcile_passes_reconcile_preflight() {
    crate::test_support::with_isolated_home(|_| {
        crate::create(r#"{"id":"homeboy-lab","kind":"local"}"#, false).expect("create runner");
        let mut session = direct_ssh_session("lease-stale");
        // The persisted stale session has no local tunnel to probe. This
        // keeps the fixture focused on disconnected recovery preflight.
        session.local_url = None;
        session.local_port = None;
        write_session(&session).expect("write disconnected direct session");

        let status = status("homeboy-lab").expect("read disconnected status");
        assert!(!status.connected);
        assert_eq!(
            status.admission_summary().next_action.as_deref(),
            Some("homeboy runner connect homeboy-lab")
        );

        let reconciled =
            reconcile_status("homeboy-lab").expect("reconciliation accepts a disconnected runner");
        assert!(!reconciled.connected);
    });
}

fn snapshot_directory(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    fn collect(
        root: &std::path::Path,
        directory: &std::path::Path,
        snapshot: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
    ) {
        for entry in std::fs::read_dir(directory).expect("read data directory") {
            let path = entry.expect("read data entry").path();
            if path.is_dir() {
                collect(root, &path, snapshot);
            } else {
                snapshot.insert(
                    path.strip_prefix(root)
                        .expect("relative data path")
                        .to_path_buf(),
                    std::fs::read(&path).expect("read data file"),
                );
            }
        }
    }

    let mut snapshot = std::collections::BTreeMap::new();
    collect(root, root, &mut snapshot);
    snapshot
}

#[test]
fn local_typed_job_timeout_records_runner_attributed_partial_status() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("request");
        let mut request = [0; 1024];
        let _ = stream.read(&mut request).expect("read request");
        std::thread::sleep(Duration::from_millis(100));
    });
    let mut session = direct_ssh_session("lease-live");
    session.local_url = Some(format!("http://{address}"));
    let client = Client::builder()
        .timeout(Duration::from_millis(10))
        .build()
        .expect("client");
    crate::readonly_probe::clear_degradations();

    assert!(
        runner_jobs_with_client("homeboy-lab", &session, &client, Duration::from_millis(10))
            .is_err()
    );

    server.join().expect("server");
    let degradations = crate::readonly_probe::take_degradations();
    assert_eq!(degradations.len(), 1);
    assert_eq!(degradations[0].probe, "runner_typed_jobs");
    assert_eq!(degradations[0].runner_id.as_deref(), Some("homeboy-lab"));
    assert_eq!(
        degradations[0].reason_code,
        crate::readonly_probe::REASON_PROBE_TIMEOUT
    );
}

#[test]
fn running_runs_timeout_returns_partial_status_with_targeted_follow_up() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("request");
        let mut request = [0; 1024];
        let _ = stream.read(&mut request).expect("read request");
        std::thread::sleep(Duration::from_millis(100));
    });
    let client = Client::builder()
        .timeout(Duration::from_millis(10))
        .build()
        .expect("client");
    crate::readonly_probe::clear_degradations();

    assert!(runner_running_runs_with_client(
        "homeboy-lab",
        &format!("http://{address}"),
        &client,
        Duration::from_millis(10),
    )
    .is_err());

    server.join().expect("server");
    let degradations = crate::readonly_probe::take_degradations();
    assert_eq!(degradations.len(), 1);
    assert_eq!(degradations[0].probe, "runner_running_runs");
    assert_eq!(degradations[0].timeout_seconds, 1);
    assert_eq!(
        degradations[0].reason_code,
        crate::readonly_probe::REASON_PROBE_TIMEOUT
    );
    assert_eq!(degradations[0].deadline_ms, 10);
    assert_eq!(
        degradations[0].follow_up,
        "homeboy runner status homeboy-lab --full"
    );
}

#[test]
fn child_run_matching_accepts_durable_run_id_or_command_reference() {
    let run = sample_run_summary("run-child-1");
    let by_durable_id = sample_active_job(Some("run-child-1"), "homeboy test wpcom");
    let by_command = sample_active_job(None, "homeboy test wpcom --run run-child-1");
    let unrelated = sample_active_job(Some("other-run"), "homeboy test wpcom");

    assert!(child_run_has_active_job(&run, &[by_durable_id]));
    assert!(child_run_has_active_job(&run, &[by_command]));
    assert!(!child_run_has_active_job(&run, &[unrelated]));
}

#[test]
fn orphaned_child_run_job_reports_stale_runner_state() {
    let job = orphaned_child_run_job("homeboy-lab", sample_run_summary("run-child-1"));

    assert_eq!(job.runner_id, "homeboy-lab");
    assert_eq!(job.job_id, "orphaned-child-run-run-child-1");
    assert_eq!(job.source, "runner-observation");
    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(job.durable_run_id.as_deref(), Some("run-child-1"));
    assert_eq!(
        job.stale_reason.as_deref(),
        Some("child_run_running_without_active_runner_job")
    );
}

#[test]
fn direct_daemon_fresh_live_job_suppresses_false_orphan_inference() {
    assert!(should_infer_child_run_orphans(0, Some(0)));
    assert!(should_infer_child_run_orphans(1, Some(1)));
    assert!(should_infer_child_run_orphans(0, None));
    assert!(
        !should_infer_child_run_orphans(0, Some(1)),
        "a fresh daemon heartbeat for an untyped child is authoritative live evidence"
    );
}

#[test]
fn direct_daemon_count_remains_authoritative_when_typed_projection_lags() {
    assert_eq!(reconciled_active_job_count(1, Some(2)), 2);
    // The direct daemon count is authoritative even when the ownership
    // projection has not caught up; this conservatively retains capacity.
    assert_eq!(reconciled_active_job_count(0, Some(2)), 2);
}

fn read_fixture_request_until(
    stream: &mut TcpStream,
    deadline: std::time::Instant,
) -> std::io::Result<Vec<u8>> {
    stream.set_nonblocking(true)?;
    let mut request = Vec::new();
    let mut buffer = [0; 1024];

    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(request),
            Ok(length) => {
                let remaining = 4096 - request.len();
                request.extend_from_slice(&buffer[..length.min(remaining)]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") || request.len() >= 4096 {
                    return Ok(request);
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "timed out waiting for fixture request",
                    ));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
}

fn with_connected_identity_runner(advertise_installed: bool, check: impl FnOnce(&Path, &Path)) {
    crate::test_support::with_isolated_home(|home| {
        use homeboy_core::daemon::{RUNNER_DAEMON_STATE_DIR, RUNNER_SERVICE_BINARY_LINK};
        let _state = homeboy_core::test_support::EnvVarGuard::set(
            paths::DAEMON_STATE_DIR_ENV,
            home.path().join(RUNNER_DAEMON_STATE_DIR),
        );
        let binary = home.path().join("configured-homeboy");
        let calls = home.path().join("identity-calls");
        write_identity_fixture(&binary, &calls, "installed");
        let link = home.path().join(RUNNER_SERVICE_BINARY_LINK);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&binary, link).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let address = listener.local_addr().expect("listener address");
        let active_job = serde_json::to_value(sample_active_job(Some("run-live"), "live job"))
            .expect("serialize active job");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_server = std::sync::Arc::clone(&stop);
        let version = homeboy_product_identity::product_version().to_string();
        let build = format!("homeboy {version}+serving");
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !stop_server.load(std::sync::atomic::Ordering::Acquire)
                && std::time::Instant::now() < deadline
            {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                let request =
                    read_fixture_request_until(&mut stream, deadline).expect("read request");
                let request = String::from_utf8_lossy(&request);
                let body = if request.starts_with("GET /health ") {
                    serde_json::json!({
                        "freshness": {
                            "fresh": true,
                            "restartable": true,
                            "lease_id": "lease-live",
                            "pid": 4242,
                            "active_jobs": 2,
                        },
                        "pid": 4242,
                    })
                } else if request.starts_with("GET /runner/describe ") {
                    serde_json::json!({
                        "success": true,
                        "data": { "body": {
                            "schema": "homeboy/runner-service-observation/v1",
                            "lease_id": "lease-live",
                            "freshness": { "fresh": true, "restartable": true,
                                "lease_id": "lease-live", "pid": 4242, "active_jobs": 1 },
                            "active_runner_job_count": 1,
                            "active_runner_jobs": [active_job],
                            "stale_runner_jobs": [],
                        }},
                    })
                } else {
                    let mut body = serde_json::json!({
                        "version": version,
                        "build_identity": { "display": build },
                        "lab_contract_version": homeboy_lab_contract::LAB_CONTRACT_VERSION,
                        "lab_handoff_capabilities": homeboy_lab_contract::required_lab_handoff_capabilities(),
                    });
                    if advertise_installed {
                        // Exercise the real router and cache without asking the fixture
                        // worker to own the daemon's lifecycle or job ledger.
                        body["installed_homeboy"] = homeboy_core::daemon::route("GET", "/version")
                            .body["installed_homeboy"].clone();
                    }
                    body
                }
                .to_string();
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .expect("write response");
            }
        });

        server::create(
            r#"{"id":"homeboy-lab","host":"localhost","user":"test"}"#,
            false,
        )
        .expect("create server");
        crate::create(
            &serde_json::json!({
                "id": "homeboy-lab", "kind": "ssh", "homeboy_path": binary,
                "concurrency_limit": 1,
            })
            .to_string(),
            false,
        )
        .expect("create runner");
        let mut session = direct_ssh_session("lease-live");
        session.homeboy_version = homeboy_product_identity::product_version().to_string();
        session.homeboy_build_identity =
            Some(format!("homeboy {}+serving", session.homeboy_version));
        session.local_url = Some(format!("http://{address}"));
        session.local_port = Some(address.port());
        session.tunnel_pid = Some(std::process::id());
        session.tunnel_process_start_identity =
            capture_tunnel_process_start_identity(session.tunnel_pid).unwrap();
        write_session(&session).expect("write session");

        check(&binary, &calls);
        stop.store(true, std::sync::atomic::Ordering::Release);
        server.join().expect("daemon server");
    });
}

fn write_identity_fixture(path: &Path, calls: &Path, revision: &str) {
    let body = serde_json::json!({
        "version": "1.2.3", "display": format!("homeboy 1.2.3+{revision}"),
        "git_commit": revision, "git_dirty": false,
        "lab_contract_version": homeboy_lab_contract::LAB_CONTRACT_VERSION,
        "lab_handoff_capabilities": homeboy_lab_contract::required_lab_handoff_capabilities(),
    });
    homeboy_test_support::write_executable(path, format!(
        "#!/bin/sh\n[ \"$*\" = 'self identity' ] || exit 1\nprintf 'identity\\n' >> {}\nprintf '%s\\n' {}\n",
        posix_quote_arg(calls.to_str().unwrap()), posix_quote_arg(&body.to_string()),
    ), 0o755).unwrap();
}

#[test]
fn a_connected_runner_gives_its_installed_build_without_ssh() {
    with_connected_identity_runner(true, |binary, calls| {
        let report = status("homeboy-lab").unwrap();
        assert_eq!(
            report.configured_job_binary_build_identity.as_deref(),
            Some("homeboy 1.2.3+installed")
        );
        let runner = crate::load("homeboy-lab").unwrap();
        let handshake = crate::lab::offload::metadata::direct_runner_capability_handshake(
            &runner,
            &report,
            binary.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            handshake.runner_command.build_identity,
            "homeboy 1.2.3+installed"
        );
        assert_ne!(
            handshake.runner_command.build_identity,
            handshake.daemon.build_identity
        );
        assert!(homeboy_lab_contract::negotiate_lab_capability_handshake(&handshake).compatible);
        assert_eq!(
            std::fs::read_to_string(calls).unwrap().lines().count(),
            1,
            "only the daemon's first observation runs the command"
        );
    });
}

#[test]
fn a_replaced_runner_binary_is_seen_while_the_daemon_keeps_running() {
    with_connected_identity_runner(true, |binary, calls| {
        let before = status("homeboy-lab").unwrap();
        assert_eq!(
            before.configured_job_binary_build_identity.as_deref(),
            Some("homeboy 1.2.3+installed")
        );
        let replacement = binary.with_extension("next");
        write_identity_fixture(&replacement, calls, "replaced");
        std::fs::rename(replacement, binary).unwrap();
        let after = status("homeboy-lab").unwrap();
        assert_eq!(
            after.configured_job_binary_build_identity.as_deref(),
            Some("homeboy 1.2.3+replaced")
        );
        let before = before.session.unwrap();
        let after = after.session.unwrap();
        assert_eq!(after.remote_daemon_lease_id, before.remote_daemon_lease_id);
        assert_eq!(after.homeboy_build_identity, before.homeboy_build_identity);
        assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 2);
    });
}

#[test]
fn an_older_daemon_falls_back_to_the_ssh_probe() {
    with_connected_identity_runner(false, |_, calls| {
        let report = status("homeboy-lab").unwrap();
        assert!(report.connected);
        assert_eq!(
            report.configured_job_binary_build_identity.as_deref(),
            Some("homeboy 1.2.3+installed")
        );
        assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 1);
    });
}

#[test]
fn a_waiting_cook_starts_no_identity_probe_per_check() {
    with_connected_identity_runner(true, |_, calls| {
        for _ in 0..3 {
            let readiness = crate::lab_runner_readiness_for_admission("homeboy-lab").unwrap();
            assert_eq!(
                readiness.state,
                crate::LabRunnerReadinessState::CapacityBlocked,
                "{readiness:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(calls).unwrap().lines().count(),
            1,
            "capacity polls reuse the daemon's observation"
        );
    });
}

#[test]
fn status_admission_uses_one_runner_observation_of_the_current_session() {
    with_connected_identity_runner(false, |binary, _| {
        std::fs::remove_file(binary).unwrap();
        let report = status_until(
            "homeboy-lab",
            std::time::Instant::now() + Duration::from_secs(30),
        )
        .expect("status observation");
        let summary = report.admission_summary();

        assert_eq!(report.active_job_count, 1);
        assert_eq!(report.active_jobs.len(), 1);
        assert!(report.active_job_error.is_none());
        assert!(
            !summary.accepting_jobs,
            "unverified configured job binary remains fenced"
        );
        assert_eq!(summary.active_job_count, Some(1));
        assert!(
            !crate::runner_admission_availability(
                &report,
                &crate::RunnerAdmissionPolicy {
                    capacity: Some(32),
                    capabilities_ready: true,
                    exact_version: false,
                },
            )
            .accepts_jobs
        );
    });
}

#[test]
fn runner_observation_rejects_missing_jobs_wrong_lease_and_conflicting_counts() {
    let session = direct_ssh_session("owned-lease");
    let body = serde_json::json!({
        "schema": homeboy_runner_contract::RUNNER_SERVICE_OBSERVATION_SCHEMA,
        "lease_id": "owned-lease", "active_runner_job_count": 0,
        "active_runner_jobs": [], "stale_runner_jobs": [],
        "freshness": {"fresh":true,"restartable":true,"active_jobs":0,"lease_id":"owned-lease"},
    });
    assert!(parse_direct_runner_observation("homeboy-lab", &session, &body).is_ok());
    let mut missing = body.clone();
    missing
        .as_object_mut()
        .unwrap()
        .remove("active_runner_jobs");
    assert!(
        parse_direct_runner_observation("homeboy-lab", &session, &missing).is_err(),
        "missing is unknown, not idle"
    );
    let mut wrong_lease = body.clone();
    wrong_lease["lease_id"] = serde_json::json!("another-service");
    assert!(parse_direct_runner_observation("homeboy-lab", &session, &wrong_lease).is_err());
    let mut wrong_freshness_lease = body.clone();
    wrong_freshness_lease["freshness"]["lease_id"] = serde_json::json!("another-service");
    assert!(
        parse_direct_runner_observation("homeboy-lab", &session, &wrong_freshness_lease).is_err()
    );
    let mut conflicting = body;
    conflicting["freshness"]["active_jobs"] = serde_json::json!(1);
    assert!(parse_direct_runner_observation("homeboy-lab", &session, &conflicting).is_err());
    let mut generic_job =
        serde_json::to_value(sample_active_job(None, "generic controller work")).unwrap();
    generic_job["runner_id"] = serde_json::json!("daemon-local");
    conflicting["active_runner_jobs"] = serde_json::json!([generic_job]);
    conflicting["active_runner_job_count"] = serde_json::json!(1);
    let observed = parse_direct_runner_observation("homeboy-lab", &session, &conflicting)
        .expect("service-owned generic job");
    assert_eq!(
        observed.active_jobs.len(),
        1,
        "controller alias must not hide an owned command"
    );
}

#[test]
fn synthetic_active_job_run_summaries_are_not_child_runs() {
    let mut synthetic = sample_run_summary("runner-job-job-1");
    synthetic.status_note =
        Some("active runner job: source=direct-daemon kind=test runner=homeboy-lab".to_string());

    assert!(is_synthetic_active_job_run_summary(&synthetic));
    assert!(!is_synthetic_active_job_run_summary(&sample_run_summary(
        "run-child-1"
    )));
}

#[test]
fn pre_describe_upgrade_requires_stable_owned_idle_http_evidence() {
    for scenario in [
        "idle",
        "busy",
        "other_alias_job",
        "missing_jobs",
        "lease_drift",
        "pid_drift",
        "build_drift",
        "unknown_tunnel",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_stop = stop.clone();
        let build = "homeboy test+abc123";
        let job =
            serde_json::to_value(sample_active_job(None, "generic service-owned work")).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut health_reads = 0;
            while !server_stop.load(std::sync::atomic::Ordering::Acquire)
                && Instant::now() < deadline
            {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let request = read_fixture_request_until(&mut stream, deadline).unwrap();
                let body = if request.starts_with(b"GET /health ") {
                    health_reads += 1;
                    serde_json::json!({"success":true,"data":{
                        "pid":if scenario == "pid_drift" && health_reads > 1 { 9999 } else { 4242 },
                        "build_identity":{"display":if scenario == "build_drift" && health_reads > 1 { "another build" } else { build }},
                        "freshness":{"fresh":true,"restartable":true,"active_jobs":if scenario == "busy" { 1 } else { 0 },
                            "lease_id":if scenario == "lease_drift" && health_reads > 1 { "another-lease" } else { "lease-live" }}
                    }})
                } else {
                    let mut body = serde_json::json!({"success":true,"data":{"body":{"active_runner_jobs":[],"stale_runner_jobs":[]}}});
                    if scenario == "missing_jobs" { body["data"]["body"].as_object_mut().unwrap().remove("active_runner_jobs"); }
                    if scenario == "other_alias_job" {
                        let mut other = job.clone(); other["runner_id"] = serde_json::json!("another-alias");
                        body["data"]["body"]["active_runner_jobs"] = serde_json::json!([other]);
                    }
                    body
                }.to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let mut session = direct_ssh_session("lease-live");
        session.local_url = Some(format!("http://{address}"));
        session.remote_daemon_pid = Some(4242);
        session.homeboy_build_identity = Some(build.to_string());
        session.tunnel_pid = if scenario == "unknown_tunnel" {
            None
        } else {
            Some(std::process::id())
        };
        session.tunnel_process_start_identity =
            capture_tunnel_process_start_identity(session.tunnel_pid).unwrap();
        let status = RunnerStatusReport {
            runner_id: "homeboy-lab".to_string(),
            connected: true,
            state: RunnerSessionState::Connected,
            session: Some(session),
            stale_daemon: None,
            configured_job_binary_build_identity: None,
            daemon_freshness: None,
            active_jobs: Vec::new(),
            active_runner_jobs: Vec::new(),
            stale_runner_jobs: Vec::new(),
            active_job_count: 0,
            stale_runner_job_count: 0,
            active_job_state: RunnerActiveJobState::Unavailable,
            active_job_source: Some(RunnerActiveJobSource::DirectDaemon),
            active_job_error: Some(RunnerActiveJobError {
                code: PRE_DESCRIBE_CAPABILITY_MISSING.to_string(),
                message: "describe not supported".to_string(),
            }),
            recent_observation_failure: None,
            session_path: "fixture".to_string(),
        };
        let result = pre_describe_upgrade_status(&status);
        stop.store(true, std::sync::atomic::Ordering::Release);
        server.join().unwrap();
        assert_eq!(result.is_ok(), scenario == "idle", "{scenario}: {result:?}");
        assert_eq!(
            status.active_job_state,
            RunnerActiveJobState::Unavailable,
            "upgrade evidence never changes normal observation"
        );
        assert_eq!(status.admission_summary().active_job_count, None);
        if let Ok(upgrade) = result {
            assert!(upgrade.admission_summary().safe_to_rotate);
        }
    }
}

#[test]
fn active_runner_job_source_maps_the_direct_daemon_endpoint() {
    let mut direct = controller_session();
    direct.local_url = Some("http://127.0.0.1:49153".to_string());
    assert_eq!(
        active_runner_job_source(&direct),
        Some(RunnerActiveJobSource::DirectDaemon)
    );

    direct.local_url = None;
    assert_eq!(active_runner_job_source(&direct), None);
}
