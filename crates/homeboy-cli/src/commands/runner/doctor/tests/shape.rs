use super::super::*;
use std::collections::BTreeMap;
use types::{RunnerDoctorStatus, RunnerRepairAction};

/// A healthy local report without checks, for tests of the projection. They set
/// the fields they project, so none of them probes the host.
fn healthy_report() -> types::RunnerDoctorOutput {
    types::RunnerDoctorOutput {
        variant: "doctor",
        command: "runner.doctor",
        runner_id: "local".to_string(),
        runner: types::RunnerTargetSummary {
            target_type: "local",
            registry: Some(types::RunnerRegistrySummary {
                id: "local".to_string(),
                kind: RunnerKind::Local,
                concurrency_limit: None,
            }),
            server: None,
        },
        status: RunnerDoctorStatus::Ok,
        failure: None,
        capabilities: Default::default(),
        resources: Default::default(),
        checks: Vec::new(),
        secret_env_migration: None,
        diagnostics: None,
        daemon_recovery: None,
        admission_summary: None,
        provider_readiness: None,
        pressure: None,
        repairs: Vec::new(),
    }
}

#[test]
fn local_alias_report_has_stable_top_level_shape() {
    let (report, exit_code) = run("local").expect("local doctor report");
    assert_eq!(exit_code, 0);
    let value = serde_json::to_value(report).expect("serialize report");
    assert_eq!(value["command"], "runner.doctor");
    assert_eq!(value["runner_id"], "local");
    assert!(value.get("status").is_some());
    assert!(value["capabilities"]["local_execution"].is_boolean());
    assert!(value["capabilities"]["homeboy_available"].is_boolean());
    assert!(value.get("resources").is_some());
    assert!(value
        .get("checks")
        .and_then(|checks| checks.as_array())
        .is_some());
}

#[test]
fn runner_health_verdict_doctor_renders_one_line_for_compact_and_full_reports() {
    for full in [false, true] {
        for (connected, reserved) in [
            (true, None),
            (true, Some(29)),
            (true, Some(24)),
            (false, None),
        ] {
            let mut report = healthy_report();
            report.runner_id = "homeboy-lab".to_string();
            report.runner.target_type = "ssh";
            report.failure = None;
            report.checks.clear();
            let status = homeboy::runner::runners::RunnerStatusReport {
                runner_id: report.runner_id.clone(),
                connected,
                state: if connected {
                    homeboy::runner::runners::RunnerSessionState::Connected
                } else {
                    homeboy::runner::runners::RunnerSessionState::Disconnected
                },
                session: None,
                stale_daemon: None,
                configured_job_binary_build_identity: None,
                daemon_freshness: connected.then(|| {
                    serde_json::from_value(serde_json::json!({
                        "fresh": true, "restartable": false, "active_jobs": 6,
                        "lease_id": "live", "daemon_version": "0.542.2"
                    }))
                    .unwrap()
                }),
                active_jobs: Vec::new(),
                active_runner_jobs: Vec::new(),
                stale_runner_jobs: Vec::new(),
                active_job_count: 6,
                stale_runner_job_count: 0,
                active_job_state: homeboy::runner::runners::RunnerActiveJobState::Available,
                active_job_source: None,
                active_job_error: None,
                recent_observation_failure: None,
                session_path: String::new(),
            };
            report.admission_summary = Some(status.admission_summary());
            report.daemon_recovery = status.daemon_freshness;
            let expected = if connected {
                report.runner.registry.as_mut().unwrap().concurrency_limit = Some(32);
                if let Some(reserved) = reserved {
                    let mut check = checks::ok("lab_capacity", "Capacity".to_string(), None);
                    check.details.insert(
                        "observation".to_string(),
                        serde_json::json!({"observation": {"gate_reserve": {"cpu_weight": {
                            "cpus": 32, "reserved": reserved,
                            "gates": [{"admitted": false, "cpu_weight": 8, "light": false}],
                        }}}})
                        .to_string(),
                    );
                    report.checks.push(check);
                }
                if reserved == Some(29) {
                    "homeboy-lab: healthy (connected, ready, 26/32 slots free, gate CPU 29/32 reserved, daemon 0.542.2)"
                } else {
                    "homeboy-lab: healthy (connected, ready, 26/32 free, daemon 0.542.2)"
                }
            } else {
                report
                    .checks
                    .push(checks::warning("pressure", "Unavailable".to_string(), None));
                report.checks.push(checks::error(
                    "daemon.recovery",
                    "Disconnected\nfrom daemon".to_string(),
                    Some("homeboy runner connect homeboy-lab".to_string()),
                    BTreeMap::new(),
                ));
                report.checks.push(checks::error(
                    "workspace",
                    "Not checked".to_string(),
                    None,
                    BTreeMap::new(),
                ));
                "homeboy-lab: unhealthy: daemon.recovery (Disconnected from daemon); fix: homeboy runner connect homeboy-lab"
            };
            report.status = checks::overall_status(&report.checks);
            let payload = output_projection(report, full);
            assert_eq!(payload["verdict"], expected);
            assert_eq!(render_verdict(&payload).unwrap(), format!("{expected}\n"));
        }
    }
}

#[test]
fn artifact_store_probe_accepts_missing_intermediate_directories_without_creating_them() {
    let root = tempfile::tempdir().expect("fixture root");
    let store = root.path().join("missing/data/homeboy/artifacts");
    assert!(probes::local_path_or_parent_writable(&store));
    assert!(!root.path().join("missing").exists());
    let file = root.path().join("file");
    std::fs::write(&file, b"not a directory").unwrap();
    assert!(!probes::local_path_or_parent_writable(&file));
    assert!(!probes::local_path_or_parent_writable(
        &file.join("artifacts")
    ));
}

#[test]
fn bare_repair_deterministically_selects_the_lab_offload_scope() {
    assert_eq!(
        repair_scope(RunnerDoctorScope::General, true),
        RunnerDoctorScope::LabOffload
    );
    assert_eq!(
        repair_scope(RunnerDoctorScope::General, false),
        RunnerDoctorScope::General
    );
    assert_eq!(
        repair_scope(RunnerDoctorScope::SecretEnv, true),
        RunnerDoctorScope::SecretEnv
    );
}

#[test]
fn compact_doctor_projection_bounds_evidence_and_renders_action() {
    let mut report = healthy_report();
    report.checks = (0..(COMPACT_CHECK_LIMIT + 5))
        .map(|index| types::RunnerCheck {
            id: format!("check-{index}"),
            status: RunnerDoctorStatus::Warning,
            message: "m".repeat(4_000),
            remediation: Some("homeboy runner doctor local --repair".to_string()),
            remediation_action: None,
            details: BTreeMap::from([("large".to_string(), "d".repeat(4_000))]),
        })
        .collect();

    // This test exercises projection, not the test host's readiness probes.
    report.status = RunnerDoctorStatus::Warning;
    let mut compact = output_projection(report, false);
    // The observed environment is the test host's; pin it so the rendered
    // summary is deterministic on every platform.
    compact["environment"] = serde_json::json!({
        "schema": homeboy_runner_contract::RUNNER_ENVIRONMENT_SCHEMA,
        "platform": "linux", "arch": "x86_64", "execution_kind": "host",
    });
    let rendered = serde_json::to_string(&compact).expect("compact JSON");
    assert_eq!(
        compact["checks"].as_array().expect("checks").len(),
        COMPACT_CHECK_LIMIT
    );
    assert_eq!(compact["truncation"]["checks"]["omitted"], 5);
    assert!(rendered.len() < 16 * 1024, "{rendered}");
    let summary = render_summary(&compact).expect("summary");
    assert!(summary.starts_with(
        "Runner doctor\nEnvironment: linux / x86_64 / host\nStatus: degraded\nChecks needing attention: 12\n  [warn] check-0: "
    ), "{summary}");
    assert!(
        summary.contains("    Fix: homeboy runner doctor local --repair"),
        "{summary}"
    );
    assert!(
        summary.ends_with("Next: homeboy runner doctor local --repair"),
        "{summary}"
    );
    assert!(projection_envelope_bytes(&compact).unwrap() <= COMPACT_PROJECTION_BYTES);
}

#[test]
fn compact_doctor_projection_leaves_inode_accounting_in_full_output() {
    let mut report = healthy_report();
    let filesystem = serde_json::json!({
        "path": "/fixture",
        "total_bytes": 11_000, "used_bytes": 1_000, "free_bytes": 10_000,
        "total_inodes": 100, "used_inodes": 96, "free_inodes": 4,
    });
    let pressure = serde_json::from_value(serde_json::json!({
        "schema": homeboy::core::runner_inventory::PRESSURE_SCHEMA,
        "disk": filesystem,
        "roots": [{
            "name": "controller-scratch", "root": "/fixture/scratch",
            "bytes": 500, "entries": 90, "inodes": 91, "filesystem": filesystem,
            "measurement": "measured", "source": "walk", "complete": true, "errors": 0,
        }],
        "deadline_ms": 2_000, "elapsed_ms": 1,
    }))
    .expect("pressure fixture");
    report.pressure = Some(pressure);

    let compact = compact_projection(&report);
    let compact_disk = &compact["pressure"]["disk"];
    let compact_root = &compact["pressure"]["roots"][0];
    assert_eq!(compact_disk["free_bytes"], 10_000);
    assert_eq!(compact_root["entries"], 90);
    for key in ["total_inodes", "used_inodes", "free_inodes"] {
        assert!(compact_disk.get(key).is_none());
    }
    assert!(compact_root.get("inodes").is_none());
    assert!(compact_root.get("filesystem").is_none());

    let full = output_projection(report, true);
    assert_eq!(full["pressure"]["disk"], filesystem);
    assert_eq!(full["pressure"]["roots"][0]["inodes"], 91);
    assert_eq!(full["pressure"]["roots"][0]["filesystem"], filesystem);
}

#[test]
fn doctor_projection_retains_provider_readiness_in_compact_and_full_modes() {
    for full in [false, true] {
        let mut report = healthy_report();
        report.provider_readiness = Some(types::RunnerDoctorProviderReadiness {
            ready_for: vec!["ready.provider".to_string()],
            blocked_for: vec!["blocked.provider".to_string()],
            unverified_for: vec!["unverified.provider".to_string()],
            unverified_remediation: Some("Authentication has not been verified.".to_string()),
        });

        let projection = output_projection(report, full);

        assert_eq!(
            projection["provider_readiness"]["ready_for"],
            serde_json::json!(["ready.provider"]),
            "full={full}"
        );
        assert_eq!(
            projection["provider_readiness"]["blocked_for"],
            serde_json::json!(["blocked.provider"]),
            "full={full}"
        );
        assert_eq!(
            projection["provider_readiness"]["unverified_for"],
            serde_json::json!(["unverified.provider"]),
            "full={full}"
        );
        if !full {
            assert_eq!(
                projection["provider_readiness"]["guidance"],
                "Authentication has not been verified."
            );
        }
    }
}

#[test]
fn compact_doctor_puts_blockers_and_remediation_before_informational_checks() {
    let mut report = healthy_report();
    report.checks = (0..COMPACT_CHECK_LIMIT)
        .map(|index| types::RunnerCheck {
            id: format!("ok-{index}"),
            status: RunnerDoctorStatus::Ok,
            message: "ready".to_string(),
            remediation: None,
            remediation_action: None,
            details: BTreeMap::new(),
        })
        .chain(std::iter::once(types::RunnerCheck {
            id: "blocked".to_string(),
            status: RunnerDoctorStatus::Error,
            message: "runner is unavailable".to_string(),
            remediation: Some("homeboy runner doctor local --repair".to_string()),
            remediation_action: None,
            details: BTreeMap::new(),
        }))
        .collect();

    let compact = output_projection(report, false);
    assert_eq!(compact["checks"][0]["id"], "blocked");
    assert_eq!(
        compact["checks"][0]["remediation"],
        "homeboy runner doctor local --repair"
    );
    assert_eq!(compact["truncation"]["checks"]["omitted"], 1);
}

#[test]
fn compact_doctor_retains_safe_typed_runner_convergence_action() {
    let mut report = healthy_report();
    report.checks = vec![types::RunnerCheck {
        id: "homeboy.daemon_command".to_string(),
        status: RunnerDoctorStatus::Warning,
        message: "controller is ahead".to_string(),
        remediation: Some("refresh runner".to_string()),
        remediation_action: Some(RunnerRepairAction::RefreshHomeboy {
            git_ref: Some("abc1234".to_string()),
            allow_downgrade: false,
        }),
        details: BTreeMap::new(),
    }];

    let compact = output_projection(report, false);

    assert_eq!(
        compact["checks"][0]["remediation_action"]["action"],
        "refresh_homeboy"
    );
    assert_eq!(
        compact["checks"][0]["remediation_action"]["git_ref"],
        "abc1234"
    );
    assert_eq!(
        compact["checks"][0]["remediation_action"]["allow_downgrade"],
        false
    );
}

#[test]
fn doctor_emits_refresh_next_action_for_version_skew() {
    let mut report = healthy_report();
    report.status = RunnerDoctorStatus::Error;
    report.failure = None;
    report.checks = vec![types::RunnerCheck {
        id: "homeboy.daemon_command".to_string(),
        status: RunnerDoctorStatus::Error,
        message: "controller is ahead".to_string(),
        remediation: Some("refresh runner".to_string()),
        remediation_action: Some(RunnerRepairAction::RefreshHomeboy {
            git_ref: Some("abc1234".to_string()),
            allow_downgrade: false,
        }),
        details: BTreeMap::new(),
    }];

    let projection = output_projection(report, true);
    assert_eq!(
        projection["failure"]["next_actions"][0]["command"],
        "homeboy runner refresh-homeboy local --ref abc1234"
    );

    let data = serde_json::to_value(crate::commands::runner::types::RunnerCommandOutput::Doctor(
        Box::new(projection),
    ))
    .expect("doctor output serializes");
    let envelope = compact_command_run(Ok(data), 1)
        .with_identity(
            &crate::commands::utils::response::CommandIdentity::with_operation("runner", "doctor"),
        )
        .stdout_envelope();
    let envelope = serde_json::to_value(envelope).expect("envelope serializes");
    assert_eq!(
        envelope["next_actions"][0]["command"],
        "homeboy runner refresh-homeboy local --ref abc1234"
    );
}

#[test]
fn compact_doctor_retains_failed_repair_cause_and_remediation() {
    let mut report = healthy_report();
    report.repairs.push(types::RunnerRepair {
        transport_failure: None,
        id: "repair.daemon".to_string(),
        status: RunnerDoctorStatus::Error,
        message: "promotion lease remained contended after the bounded wait".to_string(),
        commands: vec!["homeboy runner doctor local --scope lab-offload --repair".to_string()],
    });

    let compact = output_projection(report, false);

    assert_eq!(compact["repairs"][0]["id"], "repair.daemon");
    assert_eq!(
        compact["repairs"][0]["message"],
        "promotion lease remained contended after the bounded wait"
    );
    assert_eq!(
        compact["repairs"][0]["commands"][0],
        "homeboy runner doctor local --scope lab-offload --repair"
    );
}

#[test]
fn doctor_failure_projection_lifts_actionable_root_causes_in_compact_and_full_modes() {
    for (check_id, reason_code, remediation, expected_code) in [
        (
            "daemon.recovery",
            Some("pid_dead"),
            "homeboy runner connect local",
            "runner.doctor.daemon_recovery.pid_dead",
        ),
        (
            "provider.auth",
            Some("authentication_denied"),
            "homeboy runner doctor local --scope lab-offload",
            "runner.doctor.provider_auth.authentication_denied",
        ),
        (
            "daemon.exec",
            Some("runner_doctor.daemon_timeout"),
            "homeboy runner doctor local --scope lab-offload",
            "runner.doctor.daemon_exec.runner_doctor_daemon_timeout",
        ),
        (
            "inventory.stale",
            Some("stale_inventory"),
            "homeboy runner doctor local --scope lab-offload",
            "runner.doctor.inventory_stale.stale_inventory",
        ),
    ] {
        for full in [false, true] {
            let mut report = healthy_report();
            report.status = RunnerDoctorStatus::Error;
            report.checks = vec![types::RunnerCheck {
                id: check_id.to_string(),
                status: RunnerDoctorStatus::Error,
                message: format!("{check_id} failed"),
                remediation: Some(remediation.to_string()),
                remediation_action: None,
                details: BTreeMap::from([(
                    "reason_code".to_string(),
                    reason_code.expect("fixture reason").to_string(),
                )]),
            }];

            let projection = output_projection(report, full);
            assert_eq!(
                projection["failure"]["code"], expected_code,
                "{check_id}, full={full}"
            );
            let data = serde_json::to_value(
                crate::commands::runner::types::RunnerCommandOutput::Doctor(Box::new(projection)),
            )
            .expect("doctor output serializes");
            let envelope = compact_command_run(Ok(data), 1)
                .with_identity(
                    &crate::commands::utils::response::CommandIdentity::with_operation(
                        "runner", "doctor",
                    ),
                )
                .stdout_envelope();
            let envelope = serde_json::to_value(envelope).expect("envelope serializes");
            assert_eq!(
                envelope["diagnostics"]["code"], expected_code,
                "{check_id}, full={full}"
            );
            assert_eq!(
                envelope["next_actions"][0]["command"], remediation,
                "{check_id}, full={full}"
            );
        }
    }
}

#[test]
fn doctor_failure_projection_names_an_invariant_violation_without_failed_checks() {
    let mut report = healthy_report();
    report.status = RunnerDoctorStatus::Error;
    report.checks.clear();

    let compact = output_projection(report, false);

    assert_eq!(compact["failure"]["code"], "runner.doctor.readiness_error");
    assert_eq!(
        compact["failure"]["next_actions"][0]["command"],
        "homeboy runner doctor local --full"
    );
}

#[test]
fn doctor_failure_does_not_promote_prose_or_unredacted_secret_details() {
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz1234567890";

    for full in [false, true] {
        let mut report = healthy_report();
        report.status = RunnerDoctorStatus::Error;
        report.checks = vec![types::RunnerCheck {
            id: "tool.required.example".to_string(),
            status: RunnerDoctorStatus::Error,
            message: format!("probe failed with token={secret}"),
            remediation: Some("Fix the shell environment, then rerun doctor.".to_string()),
            remediation_action: None,
            details: BTreeMap::from([("probe_error".to_string(), format!("token={secret}"))]),
        }];
        let projection = output_projection(report, full);
        let rendered = projection.to_string();

        assert!(!rendered.contains(secret), "full={full}");
        assert_eq!(
            projection["failure"]["next_actions"][0]["command"],
            "homeboy runner doctor local --full",
            "full={full}"
        );
        assert_eq!(projection["failure"]["next_actions"][0]["kind"], "show");
    }
}

#[test]
fn compact_doctor_hard_bounds_oversized_identity_and_command_metadata() {
    let mut report = healthy_report();
    report.runner_id = "runner-".repeat(10_000);
    report.runner.registry.as_mut().expect("registry").id = "registry-".repeat(10_000);
    report.runner.server = Some(types::RunnerServerSummary {
        id: "server-".repeat(10_000),
        host: "host-".repeat(10_000),
        user: "user-".repeat(10_000),
        port: 22,
        is_localhost: false,
    });
    report.checks = vec![types::RunnerCheck {
        id: "check-".repeat(10_000),
        status: RunnerDoctorStatus::Error,
        message: "message-".repeat(10_000),
        remediation: Some("command-".repeat(10_000)),
        remediation_action: None,
        details: BTreeMap::new(),
    }];

    let compact = output_projection(report, false);
    assert!(projection_envelope_bytes(&compact).unwrap() <= COMPACT_PROJECTION_BYTES);
    assert!(compact["runner_id"].as_str().unwrap().len() <= COMPACT_TEXT_LIMIT + 3);
    let data = serde_json::to_value(crate::commands::runner::types::RunnerCommandOutput::Doctor(
        Box::new(compact),
    ))
    .expect("doctor output serializes");
    let run = compact_command_run(Ok(data), 0).with_identity(
        &crate::commands::utils::response::CommandIdentity::with_operation("runner", "doctor"),
    );
    let wire = serde_json::to_vec(&run.stdout_envelope()).expect("doctor wire serializes");
    assert!(wire.len() <= COMPACT_PROJECTION_BYTES);
    let wire: serde_json::Value = serde_json::from_slice(&wire).expect("doctor wire round trips");
    assert_eq!(wire["command"], "runner");
    assert_eq!(wire["operation"], "doctor");
    assert!(wire["presentation"]["stdout"].is_string());
}

#[test]
fn compact_doctor_falls_back_when_escaped_untrusted_fields_exceed_the_wire_budget() {
    let mut report = healthy_report();
    let escaped = "\"\\\n".repeat(10_000);
    report.checks = (0..COMPACT_CHECK_LIMIT)
        .map(|index| types::RunnerCheck {
            id: format!("{index}-{escaped}"),
            status: RunnerDoctorStatus::Error,
            message: escaped.clone(),
            remediation: Some(escaped.clone()),
            remediation_action: None,
            details: BTreeMap::new(),
        })
        .collect();

    let compact = output_projection(report, false);
    assert!(projection_envelope_bytes(&compact).unwrap() <= COMPACT_PROJECTION_BYTES);
    assert!(!compact["checks"].as_array().unwrap().is_empty());
    assert_eq!(
        compact["truncation"]["checks"]["omitted"],
        "see_full_output"
    );
}

#[test]
fn compact_doctor_size_fallback_retains_failed_repair() {
    let mut report = healthy_report();
    let escaped = "\"\\\n".repeat(10_000);
    report.checks = (0..COMPACT_CHECK_LIMIT)
        .map(|_| types::RunnerCheck {
            id: escaped.clone(),
            status: RunnerDoctorStatus::Error,
            message: escaped.clone(),
            remediation: Some(escaped.clone()),
            remediation_action: None,
            details: BTreeMap::new(),
        })
        .collect();
    report.repairs.push(types::RunnerRepair {
        transport_failure: None,
        id: "repair.daemon".to_string(),
        status: RunnerDoctorStatus::Error,
        message: "promotion wait exhausted; do not use generic reconnect".to_string(),
        commands: vec!["homeboy runner doctor local --scope lab-offload --repair".to_string()],
    });

    let compact = output_projection(report, false);

    assert!(!compact["checks"].as_array().unwrap().is_empty());
    assert_eq!(compact["repairs"][0]["id"], "repair.daemon");
    assert_eq!(
        compact["repairs"][0]["message"],
        "promotion wait exhausted; do not use generic reconnect"
    );
    assert!(projection_envelope_bytes(&compact).unwrap() <= COMPACT_PROJECTION_BYTES);
}

#[test]
fn compact_doctor_uses_pretty_stdout_bytes_at_the_boundary() {
    let mut report = healthy_report();
    let length = (1..=COMPACT_TEXT_LIMIT)
        .find(|length| {
            report.checks = (0..COMPACT_CHECK_LIMIT)
                .map(|index| types::RunnerCheck {
                    id: format!("check-{index}-{}", "x".repeat(*length)),
                    status: RunnerDoctorStatus::Error,
                    message: "m".repeat(*length),
                    remediation: Some("r".repeat(*length)),
                    remediation_action: None,
                    details: BTreeMap::new(),
                })
                .collect();
            let payload = compact_projection(&report);
            let data = serde_json::to_value(
                crate::commands::runner::types::RunnerCommandOutput::Doctor(Box::new(payload)),
            )
            .expect("doctor output serializes");
            let run = compact_command_run(Ok(data), 0).with_identity(
                &crate::commands::utils::response::CommandIdentity::with_operation(
                    "runner", "doctor",
                ),
            );
            let envelope = run.stdout_envelope();
            serde_json::to_vec(&envelope).is_ok_and(|compact| {
                compact.len() <= COMPACT_PROJECTION_BYTES
                    && envelope
                        .stdout_json()
                        .is_ok_and(|pretty| pretty.len() > COMPACT_PROJECTION_BYTES)
            })
        })
        .expect("a compact-only boundary case");
    report.checks = (0..COMPACT_CHECK_LIMIT)
        .map(|index| types::RunnerCheck {
            id: format!("check-{index}-{}", "x".repeat(length)),
            status: RunnerDoctorStatus::Error,
            message: "m".repeat(length),
            remediation: Some("r".repeat(length)),
            remediation_action: None,
            details: BTreeMap::new(),
        })
        .collect();

    let bounded = output_projection(report, false);
    assert!(projection_envelope_bytes(&bounded).unwrap() <= COMPACT_PROJECTION_BYTES);
    let kept = bounded["checks"].as_array().unwrap();
    assert!(!kept.is_empty(), "blocking checks survive the size cap");
    assert!(kept.iter().all(|check| check["status"] == "error"));
    assert_eq!(bounded["truncation"]["checks"]["shown"], kept.len());
    assert!(bounded["operator_summary"]["next_action"]
        .as_str()
        .unwrap()
        .starts_with("homeboy runner doctor local"));
}

#[test]
fn human_summary_lists_blocking_checks_and_uses_first_error_remediation() {
    let payload = serde_json::json!({
        "operator_summary": { "state": "blocked", "next_action": "homeboy runner doctor homeboy-lab --full" },
        "checks": [
            { "id": "pressure", "status": "warn", "message": "Runner pressure could not be observed", "remediation": null },
            { "id": "homeboy.controller_daemon", "status": "error", "message": "controller 0.482.3 vs daemon 0.482.0", "remediation": "homeboy runner refresh-homeboy homeboy-lab --ref v0.482.3" },
            { "id": "lab_capacity", "status": "ok", "message": "Current Lab admission capacity" },
        ],
        "lab_capacity": { "runner_id": "homeboy-lab", "observation": { "capacity": {
            "cpus": 16, "cpu_demand": 82.7, "concurrency_limit": 4, "effective_budget": 1,
            "active_slots_by_owner": { "cook-a": 1 },
        } } },
    });
    let rendered = render_summary(&payload).expect("summary");
    assert!(rendered.contains("Status: blocked"), "{rendered}");
    assert!(
        rendered.contains("Checks needing attention: 2"),
        "{rendered}"
    );
    assert!(rendered.contains("  [error] homeboy.controller_daemon: controller 0.482.3 vs daemon 0.482.0\n    Fix: homeboy runner refresh-homeboy homeboy-lab --ref v0.482.3"), "{rendered}");
    assert!(
        rendered.contains("  [warn] pressure: Runner pressure could not be observed"),
        "{rendered}"
    );
    assert!(!rendered.contains("lab_capacity:"), "{rendered}");
    assert!(
        rendered.contains(
            "Pressure: CPU demand over budget (CPU demand 82.7 vs 16 CPU(s), 1/1 slot(s) held)"
        ),
        "{rendered}"
    );
    assert!(rendered.contains("  Holders: cook-a (1)"), "{rendered}");
    assert!(
        rendered.contains("  Clears when: CPU demand falls to 16 or a holder releases its slot"),
        "{rendered}"
    );
    assert!(
        rendered.ends_with("Next: homeboy runner refresh-homeboy homeboy-lab --ref v0.482.3"),
        "{rendered}"
    );
}

#[test]
fn overall_status_promotes_errors_over_warnings() {
    let checks = vec![
        checks::warning("optional", "optional missing".to_string(), None),
        checks::error(
            "required",
            "required missing".to_string(),
            None,
            BTreeMap::new(),
        ),
    ];
    assert_eq!(checks::overall_status(&checks), RunnerDoctorStatus::Error);
}

#[test]
fn lab_offload_readiness_keeps_a_healthy_eligible_provider_ready() {
    let checks = vec![
        live_auth_provider_check("selected.provider", RunnerDoctorStatus::Ok),
        provider_check("optional.provider", RunnerDoctorStatus::Error),
    ];
    let eligible = vec![
        "selected.provider".to_string(),
        "optional.provider".to_string(),
    ];

    let (status, readiness) = checks::lab_offload_status(&checks, &eligible);

    assert_eq!(status, RunnerDoctorStatus::Ok);
    assert_eq!(readiness.ready_for, vec!["selected.provider"]);
    assert_eq!(readiness.blocked_for, vec!["optional.provider"]);
    assert!(readiness.unverified_for.is_empty());
}

#[test]
fn lab_offload_readiness_blocks_a_failed_selected_provider() {
    let checks = vec![
        live_auth_provider_check("selected.provider", RunnerDoctorStatus::Error),
        provider_check("optional.provider", RunnerDoctorStatus::Ok),
    ];
    let eligible = vec!["selected.provider".to_string()];

    let (status, readiness) = checks::lab_offload_status(&checks, &eligible);

    assert_eq!(status, RunnerDoctorStatus::Error);
    assert!(readiness.ready_for.is_empty());
    assert_eq!(readiness.blocked_for, vec!["selected.provider"]);
    assert!(readiness.unverified_for.is_empty());
}

#[test]
fn lab_offload_readiness_error_dominates_live_auth_in_any_order() {
    let eligible = vec!["selected.provider".to_string()];
    for checks in [
        vec![
            provider_check("selected.provider", RunnerDoctorStatus::Error),
            live_auth_provider_check("selected.provider", RunnerDoctorStatus::Ok),
        ],
        vec![
            live_auth_provider_check("selected.provider", RunnerDoctorStatus::Ok),
            provider_check("selected.provider", RunnerDoctorStatus::Error),
            live_auth_provider_check("selected.provider", RunnerDoctorStatus::Ok),
        ],
    ] {
        let (status, readiness) = checks::lab_offload_status(&checks, &eligible);
        assert_eq!(status, RunnerDoctorStatus::Error);
        assert!(readiness.ready_for.is_empty());
        assert_eq!(readiness.blocked_for, eligible);
    }
}

#[test]
fn lab_offload_readiness_does_not_treat_a_resolved_require_graph_as_live_auth() {
    let checks = vec![provider_check("selected.provider", RunnerDoctorStatus::Ok)];
    let eligible = vec!["selected.provider".to_string()];

    let (status, readiness) = checks::lab_offload_status(&checks, &eligible);

    assert_eq!(status, RunnerDoctorStatus::Warning);
    assert!(readiness.ready_for.is_empty());
    assert!(readiness.blocked_for.is_empty());
    assert_eq!(readiness.unverified_for, eligible);
    assert_eq!(
        readiness.unverified_remediation.as_deref(),
        Some("Provider authentication is unverified because runner doctor cannot select a model. Run the selected task's normal preflight; doctor never changes credentials.")
    );
}

#[test]
fn lab_offload_readiness_blocks_all_providers_on_a_runner_prerequisite_error() {
    let checks = vec![checks::error(
        "extension.parity",
        "required extension is stale".to_string(),
        None,
        BTreeMap::new(),
    )];
    let eligible = vec![
        "selected.provider".to_string(),
        "optional.provider".to_string(),
    ];

    let (status, readiness) = checks::lab_offload_status(&checks, &eligible);

    assert_eq!(status, RunnerDoctorStatus::Error);
    assert!(readiness.ready_for.is_empty());
    assert_eq!(readiness.blocked_for, eligible);
    assert!(readiness.unverified_for.is_empty());
}

fn provider_check(provider_id: &str, status: RunnerDoctorStatus) -> types::RunnerCheck {
    types::RunnerCheck {
        id: format!("provider.{provider_id}"),
        status,
        message: "provider readiness".to_string(),
        remediation: None,
        remediation_action: None,
        details: BTreeMap::from([("provider_id".to_string(), provider_id.to_string())]),
    }
}

fn live_auth_provider_check(provider_id: &str, status: RunnerDoctorStatus) -> types::RunnerCheck {
    let mut check = provider_check(provider_id, status);
    check
        .details
        .insert("readiness_scope".to_string(), "live_auth".to_string());
    check
}
