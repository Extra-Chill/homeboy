use super::*;
use homeboy::core::error::posix_quote_arg;
use types::*;

pub fn report(
    runner_id: &str,
    runner: &Runner,
    server: &Server,
    client: &SshClient,
    options: &RunnerDoctorOptions,
    controller: &homeboy_product_identity::BuildIdentity,
) -> RunnerDoctorOutput {
    let scoped = options.scope == RunnerDoctorScope::LabOffload;
    let (per_probe, overall) = probe_limits(options.scope);
    let observation_deadline = std::time::Instant::now() + overall;
    let _probe_limits = client.scoped_probe_limits(
        per_probe,
        overall,
        options.verbose.then_some("runner doctor"),
    );
    let ssh_execution = client.execute("printf ok");
    if !ssh_execution.success || ssh_execution.stdout.trim() != "ok" {
        let report = unreachable_report(runner_id, runner, server, ssh_execution);
        return with_shared_ssh_check(report, client);
    }
    let mut ssh_details = common::detail_map(&[]);
    if homeboy::core::server::client::used_clean_ssh_session(&ssh_execution) {
        ssh_details.insert(
            "transport".to_string(),
            "clean_session_fallback".to_string(),
        );
    }

    // Lab doctor needs the same full admission observation as `runner status`:
    // a persisted session alone has no active-job view and must fail closed.
    // The snapshot captures the live status and its admission summary together,
    // while the Lab status probes retain their read-only bounds within doctor.
    let admission_snapshot = runner::runner_admission_snapshot(
        runner_id,
        Some(observation_deadline),
        runner::RunnerAdmissionReadiness::Observation,
    )
    .ok();
    let persisted_status = admission_snapshot.as_ref().map(|snapshot| &snapshot.status);
    let disconnected = (!persisted_status.is_some_and(|status| status.is_connected())).then(|| {
        disconnected_report(
            runner_id,
            runner,
            server,
            persisted_status.and_then(|status| status.daemon_freshness.clone()),
            admission_snapshot
                .as_ref()
                .map(|snapshot| snapshot.summary.clone()),
        )
    });
    let mut checks = match disconnected {
        Some(report) if scoped => {
            return with_unit_check(with_shared_ssh_check(report, client), client)
        }
        Some(report) => report.checks,
        None => Vec::new(),
    };
    let workspace_root = runner
        .workspace_root
        .clone()
        .unwrap_or_else(|| ".".to_string());
    let artifact_root = if scoped {
        "~/.local/share/homeboy/artifacts".to_string()
    } else {
        default_artifact_root(client)
    };
    if persisted_status.is_some_and(|status| status.is_connected()) {
        if let Ok(response) = runner::daemon_api_get(runner_id, "/store-peers") {
            let peers = response
                .pointer("/body/peers")
                .or_else(|| response.get("peers"));
            if let Some(peers) =
                peers.and_then(|peers| serde_json::from_value::<Vec<_>>(peers.clone()).ok())
            {
                checks.extend(checks::shared_daemon_store(&peers));
            }
        }
    }
    if let Ok(owners) = runner::daemon_api_get(runner_id, "/exec-owners") {
        if let Some(jobs) = owners
            .pointer("/body/jobs")
            .or_else(|| owners.get("jobs"))
            .and_then(serde_json::Value::as_array)
        {
            for job in jobs.iter().filter(|job| job["owner_missing"] == true) {
                checks.push(checks::warning(
                    "daemon.exec_owner",
                    "Attached exec has no live client heartbeat".to_string(),
                    Some(
                        job["cancel_command"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    ),
                ));
            }
        }
    }
    let mut tools = BTreeMap::new();

    checks.push(shared_ssh_check(client));
    checks.push(checks::ok_with_details(
        "ssh.execution",
        format!("SSH runner {} is reachable", runner_id),
        ssh_details,
    ));
    checks.push(checks::runner_unit_check(
        runner_id,
        homeboy::runner::probe_runner_unit_state(client),
    ));

    let homeboy_command = runner.settings.homeboy_path.as_deref().unwrap_or("homeboy");
    let local_homeboy_version = controller.version.as_str();
    let homeboy = HomeboyProbe {
        version: common::remote_line(
            client,
            &format!(
                "{} --version | awk '{{print $2}}'",
                common::shell_word(homeboy_command)
            ),
        )
        .unwrap_or_else(|| "unknown".to_string()),
        path: runner
            .settings
            .homeboy_path
            .clone()
            .or_else(|| common::remote_line(client, "command -v homeboy")),
    };
    if let Some(session) = persisted_status.and_then(|status| status.session.as_ref()) {
        checks.push(store_schema::probe(
            client,
            runner_id,
            session,
            homeboy_command,
        ));
    }
    if let Some(status) = persisted_status.filter(|status| status.session.is_some()) {
        match runner::runner_capability_handshake_with_controller(
            runner,
            status,
            homeboy_command,
            controller,
        ) {
            Ok(handshake) => {
                checks.extend(checks::homeboy_version_skew_checks(
                    local_homeboy_version,
                    &handshake,
                    runner_id,
                ));
            }
            Err(error) => checks.extend(build_observation_errors(&error.to_string())),
        }
    } else {
        checks.extend(build_observation_errors(
            "runner daemon status is unavailable",
        ));
    }

    checks.push(if homeboy.path.is_some() {
        checks::ok(
            "homeboy",
            "Homeboy is available on the remote runner".to_string(),
            None,
        )
    } else {
        checks::warning(
            "homeboy",
            "Homeboy was not found on the remote runner PATH".to_string(),
            Some("Install Homeboy on the remote runner or configure runner.homeboy_path/server.env.PATH".to_string()),
        )
    });
    // Lab scope reports this with the rest of its PATH checks below.
    if options.scope != RunnerDoctorScope::LabOffload {
        checks.extend(probes::homeboy_path_shadow_probe(
            client,
            runner_id,
            &server.id,
            homeboy_command,
            local_homeboy_version,
            &homeboy,
        ));
    }

    let system = if scoped {
        SystemProbe::default()
    } else {
        SystemProbe {
            os: common::remote_line(client, "uname -s").unwrap_or_else(|| "unknown".to_string()),
            arch: common::remote_line(client, "uname -m").unwrap_or_else(|| "unknown".to_string()),
            kernel: common::remote_line(client, "uname -r"),
        }
    };
    if !scoped {
        checks.push(checks::ok(
            "system",
            format!("{} {} runner detected", system.os, system.arch),
            None,
        ));
    }

    let cpu = if scoped {
        CpuProbe::default()
    } else {
        CpuProbe {
        count: common::remote_line(client, "getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1),
    }
    };
    if !scoped {
        checks.push(checks::ok(
            "cpu",
            format!("{} CPU cores detected", cpu.count),
            None,
        ));
    }

    let memory = (!scoped)
        .then(|| probes::remote_memory_probe(client))
        .flatten();
    if !scoped {
        checks.push(match &memory {
            Some(memory) => checks::ok(
                "memory",
                format!("{} MB RAM detected", memory.total_mb),
                None,
            ),
            None => checks::warning(
                "memory",
                "RAM totals could not be detected".to_string(),
                Some(
                    "Ensure /proc/meminfo or sysctl is available on the remote runner".to_string(),
                ),
            ),
        });
    }

    checks.push(super::system_temp::remote(client));

    let disk = (!scoped)
        .then(|| probes::remote_disk_probe(client, &workspace_root))
        .flatten();
    if !scoped {
        checks.push(match &disk {
            Some(disk) => checks::ok(
                "disk.workspace_root",
                format!("{} MB available at workspace root", disk.available_mb),
                None,
            ),
            None => checks::warning(
                "disk.workspace_root",
                "Workspace disk capacity could not be detected".to_string(),
                Some("Ensure df is available on the remote runner".to_string()),
            ),
        });
    }

    if !scoped {
        for spec in homeboy_lab_runner::RunnerToolRegistry::doctor_tools(runner) {
            if spec.id == "homeboy" {
                continue;
            }
            let probe = probes::remote_tool_probe(client, &spec.command, &spec.version_args);
            checks.push(checks::tool_check(spec.clone(), &probe));
            tools.insert(spec.id.to_string(), probe);
        }
    }

    for command in normalized_required_tools(&options.required_tools) {
        let version_args = probes::required_tool_version_args(&command);
        let probe = probes::remote_tool_probe(client, &command, &version_args);
        checks.push(checks::required_tool_check(&command, &probe));
        tools.entry(command).or_insert(probe);
    }

    let mut declared_tools = BTreeMap::new();
    if !scoped {
        for (source, specs) in probes::declared_tool_specs_by_source() {
            let mut source_tools = BTreeMap::new();
            for spec in specs {
                let probe = probes::remote_tool_probe(client, &spec.command, &spec.version_args);
                source_tools.insert(spec.id.clone(), probe.clone());
                tools.entry(spec.id.clone()).or_insert(probe);
            }
            declared_tools.insert(source, source_tools);
        }
    }

    // No intrinsic tool declares Playwright, so probe it here rather than
    // report a CLI that was never looked for as missing.
    let playwright = probes::tool_available(&tools, "playwright")
        || (!scoped && probes::remote_tool_probe(client, "playwright", &[]).available);
    let browser_ready = (!scoped)
        .then(|| probes::remote_browser_ready(client))
        .unwrap_or(false);
    let display_ready = (!scoped)
        .then(|| probes::remote_display_ready(client))
        .unwrap_or(false);
    let xvfb_ready = (!scoped)
        .then(|| probes::remote_xvfb_ready(client))
        .unwrap_or(false);
    let headed_browser_ready = probes::headed_browser_ready(display_ready, xvfb_ready);
    if !scoped {
        checks.push(checks::playwright_check(playwright, browser_ready));
        checks.push(checks::headed_browser_check(
            headed_browser_ready,
            display_ready,
            xvfb_ready,
        ));
    }

    // A Lab repair must not report success for a runner that cannot accept a
    // workspace. Keep this lightweight check in the otherwise bounded scope.
    let staging = format!("{}/.homeboy-tmp", workspace_root.trim_end_matches('/'));
    let staging_writable = client
        .execute(&format!(
            "mkdir -p {} && test -w {}",
            common::shell_word(&staging),
            common::shell_word(&staging)
        ))
        .success;
    let staging_probe = probes::remote_disk_probe(client, &staging);
    checks.push(match staging_probe {
        Some(disk) if staging_writable && checks::staging_has_capacity(&disk) => checks::ok(
            "disk.staging",
            format!("{} MB available at {}", disk.available_mb, staging),
            None,
        ),
        probe => checks::error(
            "disk.staging",
            format!(
                "Staging {staging} has {} MB available (requires writable storage, 1024 MB and 1% free)",
                probe
                    .map(|disk| disk.available_mb.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
            Some("Free runner staging capacity before gate work".into()),
            BTreeMap::new(),
        ),
    });
    let workspace_writable = probes::remote_path_writable(client, &workspace_root);
    checks.push(checks::path_writable_check(
        "workspace.writable",
        workspace_writable,
        Path::new(&workspace_root),
        "Make the remote workspace root writable by the runner user",
    ));

    let artifact_store_available = probes::remote_artifact_store_available(client, &artifact_root);
    checks.push(checks::path_writable_check(
        "artifact_store.available",
        artifact_store_available,
        Path::new(&artifact_root),
        "Create the artifact root or configure HOMEBOY_ARTIFACT_ROOT to a writable directory",
    ));

    if options.scope == RunnerDoctorScope::LabOffload {
        checks.extend(probes::lab_homeboy_path_checks(
            client,
            runner_id,
            &server.id,
            homeboy_command,
            local_homeboy_version,
            &homeboy,
        ));
        let parity_cwd = options.path.as_deref().unwrap_or(workspace_root.as_str());
        let parity_checks = normalized_extension_ids(&options.extensions)
            .iter()
            .map(|extension_id| {
                extension_parity::remote_live_readiness_check(
                    client,
                    runner_id,
                    runner,
                    homeboy_command,
                    Some(parity_cwd),
                    extension_id,
                )
            })
            .collect::<Vec<_>>();
        checks.extend(parity_checks);
    }

    let pressure = (!scoped)
        .then(|| {
            remote_pressure(
                persisted_status
                    .as_ref()
                    .and_then(|status| status.session.as_ref()),
                &workspace_root,
                client.remaining_probe_budget(),
                &mut checks,
            )
        })
        .flatten();

    let daemon_timeout = client
        .remaining_probe_budget()
        .unwrap_or(std::time::Duration::from_secs(5))
        .min(std::time::Duration::from_secs(5));
    let daemon_checks = persisted_status
        .as_ref()
        .and_then(|status| status.session.as_ref())
        .map(|session| {
            probes::connected_daemon_health_checks_with_timeout(runner_id, session, daemon_timeout)
        })
        .unwrap_or_default();
    let daemon_timed_out = daemon_checks.iter().any(|check| {
        check.details.get("reason_code").map(String::as_str)
            == Some("runner_doctor.overall_timeout")
    });
    checks.extend(daemon_checks);

    if options.scope != RunnerDoctorScope::LabOffload {
        for extension_id in normalized_extension_ids(&options.extensions) {
            checks.push(extension_parity::remote_check(
                client,
                homeboy_command,
                options.path.as_deref(),
                &extension_id,
            ));
        }
    }

    let capabilities = probes::capabilities_from(
        false,
        true,
        homeboy.path.is_some(),
        workspace_writable,
        artifact_store_available,
    );
    let resources = RunnerResources {
        homeboy,
        system,
        cpu,
        memory,
        disk,
        workspace_root: workspace_root.clone(),
        artifact_root,
        tools,
        declared_tools,
    };

    let mut timed_out_probes = client
        .timed_out_probes()
        .into_iter()
        .map(|probe| types::RunnerDoctorTimedOutProbe {
            reason_code: probe.reason_code.to_string(),
            command: probe.command.clone(),
            replay_command: format!(
                "homeboy ssh {} -- {}",
                server.id,
                posix_quote_arg(&probe.command)
            ),
        })
        .collect::<Vec<_>>();
    if daemon_timed_out {
        timed_out_probes.push(types::RunnerDoctorTimedOutProbe {
            reason_code: "runner_doctor.overall_timeout".to_string(),
            command: "daemon.exec".to_string(),
            replay_command: format!(
                "homeboy runner doctor {} --scope lab-offload",
                posix_quote_arg(runner_id)
            ),
        });
    }
    let diagnostics = Some(types::RunnerDoctorDiagnostics {
        status: if timed_out_probes.is_empty() {
            "complete"
        } else {
            "partial"
        },
        completed_checks: checks.len(),
        timed_out_probes,
    });

    RunnerDoctorOutput {
        variant: "doctor",
        command: "runner.doctor",
        runner_id: runner_id.to_string(),
        runner: runner_summary("ssh", Some(runner), Some(server)),
        status: checks::overall_status(&checks),
        failure: None,
        capabilities,
        resources,
        checks,
        secret_env_migration: None,
        diagnostics,
        daemon_recovery: persisted_status.and_then(|status| status.daemon_freshness.clone()),
        admission_summary: admission_snapshot.map(|snapshot| snapshot.summary),
        provider_readiness: None,
        pressure,
        repairs: Vec::new(),
    }
}

/// Runner pressure as the runner's own daemon observes it. The daemon bounds
/// its walk; this bounds the request by the doctor's remaining budget.
fn remote_pressure(
    session: Option<&RunnerSession>,
    workspace_root: &str,
    remaining: Option<std::time::Duration>,
    checks: &mut Vec<RunnerCheck>,
) -> Option<homeboy::core::runner_inventory::PressureReport> {
    let timeout = remaining.unwrap_or(PRESSURE_TIMEOUT).min(PRESSURE_TIMEOUT);
    let observed = session
        .and_then(|session| session.local_url.as_deref())
        .ok_or_else(|| "runner daemon session is not connected".to_string())
        .and_then(|url| {
            runner::daemon_pressure(url, Some(workspace_root), timeout)
                .map_err(|error| error.message)
        })
        .and_then(|value| {
            serde_json::from_value::<homeboy::core::runner_inventory::PressureReport>(value)
                .map_err(|error| {
                    format!("runner daemon pressure response is not a pressure report: {error}")
                })
        });
    match observed {
        Ok(report) => Some(report),
        Err(reason) => {
            checks.push(checks::warning(
                "pressure",
                format!("Runner pressure could not be observed: {reason}"),
                None,
            ));
            None
        }
    }
}

/// The daemon walks for two seconds; leave headroom for the round trip.
const PRESSURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

pub(super) fn probe_limits(scope: RunnerDoctorScope) -> (std::time::Duration, std::time::Duration) {
    match scope {
        RunnerDoctorScope::LabOffload => (
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
        ),
        RunnerDoctorScope::General | RunnerDoctorScope::SecretEnv => (
            std::time::Duration::from_secs(5),
            std::time::Duration::from_secs(60),
        ),
    }
}

pub(super) fn unreachable_report(
    runner_id: &str,
    runner: &Runner,
    server: &Server,
    output: homeboy::core::server::CommandOutput,
) -> RunnerDoctorOutput {
    let recovery_command = format!("homeboy server connect {}", posix_quote_arg(&server.id));
    RunnerDoctorOutput {
        variant: "doctor",
        command: "runner.doctor",
        runner_id: runner_id.to_string(),
        runner: runner_summary("ssh", Some(runner), Some(server)),
        status: RunnerDoctorStatus::Error,
        failure: None,
        capabilities: RunnerCapabilities::default(),
        resources: RunnerResources::default(),
        checks: vec![checks::error(
            "ssh.execution",
            format!("SSH runner {} is not reachable", runner_id),
            Some(format!(
                "SSH transport/authentication failed. Re-establish the configured session with {recovery_command}, then rerun runner doctor."
            )),
            common::detail_map(&[
                ("phase", "ssh_transport"),
                ("stderr", output.stderr.trim()),
                ("stdout", output.stdout.trim()),
                ("recovery_command", &recovery_command),
            ]),
        )
        .with_action(types::RunnerRepairAction::Reconnect)],
        secret_env_migration: None,
        diagnostics: Some(types::RunnerDoctorDiagnostics {
            status: "partial",
            completed_checks: 1,
            timed_out_probes: Vec::new(),
        }),
        daemon_recovery: None,
        admission_summary: None,
        provider_readiness: None,
        pressure: None,
        repairs: Vec::new(),
    }
}

fn with_shared_ssh_check(mut report: RunnerDoctorOutput, client: &SshClient) -> RunnerDoctorOutput {
    report.checks.push(shared_ssh_check(client));
    if let Some(diagnostics) = &mut report.diagnostics {
        diagnostics.completed_checks += 1;
    }
    report
}

fn shared_ssh_check(client: &SshClient) -> RunnerCheck {
    let state = if client.is_local || client.auth.is_none() {
        "not configured"
    } else if client
        .check_managed_session()
        .is_ok_and(|status| status.live)
    {
        "live"
    } else {
        "not live"
    };
    checks::ok(
        "ssh.shared_connection",
        format!("Shared SSH connection: {state}"),
        None,
    )
}

/// A disconnected SSH runner also reports why its unit is down.
fn with_unit_check(mut report: RunnerDoctorOutput, client: &SshClient) -> RunnerDoctorOutput {
    report.checks.push(checks::runner_unit_check(
        &report.runner_id,
        homeboy::runner::probe_runner_unit_state(client),
    ));
    report
}

pub(super) fn disconnected_report(
    runner_id: &str,
    runner: &Runner,
    server: &Server,
    daemon_recovery: Option<homeboy::core::daemon::DaemonFreshnessReport>,
    admission_summary: Option<homeboy::runner::runners::RunnerAdmissionSummary>,
) -> RunnerDoctorOutput {
    let mut details = BTreeMap::new();
    let (message, remediation) = match daemon_recovery.as_ref() {
        Some(recovery) => {
            details.insert("active_jobs".to_string(), recovery.active_jobs.to_string());
            if let Some(reason_code) = recovery.stale_reason_code {
                let reason_code = serde_json::to_value(reason_code)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_else(|| "unknown".to_string());
                details.insert("reason_code".to_string(), reason_code);
            }
            if let Some(lease_id) = &recovery.lease_id {
                details.insert("lease_id".to_string(), lease_id.clone());
            }
            if let Some(pid) = recovery.pid {
                details.insert("pid".to_string(), pid.to_string());
            }
            if let Some(version) = &recovery.daemon_version {
                details.insert("daemon_version".to_string(), version.clone());
            }
            if let Some(identity) = &recovery.daemon_build_identity {
                details.insert("daemon_build_identity".to_string(), identity.clone());
            }
            if let Some(evidence) = &recovery.ownership_evidence {
                details.insert("ownership_evidence".to_string(), evidence.clone());
            }
            if let Some(evidence) = &recovery.termination_evidence {
                details.insert(
                    "termination_evidence".to_string(),
                    serde_json::to_string(evidence)
                        .unwrap_or_else(|_| "unavailable: serialization failed".to_string()),
                );
            }
            (
                "Disconnected runner was checked through bounded remote lease recovery".to_string(),
                match recovery.repair_plan.as_slice() {
                    [step] if step.code != daemon_repair_codes::RUNNER_DIAGNOSE => {
                        Some(step.command.clone())
                    }
                    _ => None,
                },
            )
        }
        None => (
            "Disconnected runner has no remote daemon recovery evidence".to_string(),
            Some(format!(
                "homeboy runner connect {}",
                posix_quote_arg(runner_id)
            )),
        ),
    };
    RunnerDoctorOutput {
        variant: "doctor",
        command: "runner.doctor",
        runner_id: runner_id.to_string(),
        runner: runner_summary("ssh", Some(runner), Some(server)),
        status: RunnerDoctorStatus::Error,
        failure: None,
        capabilities: RunnerCapabilities::default(),
        resources: RunnerResources::default(),
        checks: vec![checks::error(
            "daemon.recovery",
            message,
            remediation,
            details,
        )],
        secret_env_migration: None,
        diagnostics: None,
        daemon_recovery,
        admission_summary,
        provider_readiness: None,
        pressure: None,
        repairs: Vec::new(),
    }
}

fn default_artifact_root(client: &SshClient) -> String {
    remote_home_dir(client)
        .and_then(|home| default_artifact_root_for_home(&home))
        .unwrap_or_else(|| "~/.local/share/homeboy/artifacts".to_string())
}

fn remote_home_dir(client: &SshClient) -> Option<String> {
    common::remote_line(
        client,
        "home=${HOME:-}; if [ -z \"$home\" ]; then home=$(getent passwd \"$(id -u)\" 2>/dev/null | cut -d: -f6); fi; if [ -z \"$home\" ]; then home=$(cd ~ 2>/dev/null && pwd -P); fi; [ -n \"$home\" ] && printf '%s\n' \"$home\"",
    )
}

pub(super) fn default_artifact_root_for_home(home: &str) -> Option<String> {
    let home = home.trim();
    if home.is_empty() {
        return None;
    }
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return Some("/.local/share/homeboy/artifacts".to_string());
    }
    Some(format!("{home}/.local/share/homeboy/artifacts"))
}

fn build_observation_errors(reason: &str) -> Vec<RunnerCheck> {
    ["homeboy.controller_daemon", "homeboy.daemon_command"]
        .into_iter()
        .map(|id| {
            checks::error(
                id,
                format!("Could not observe runner builds: {reason}"),
                Some("Restore runner connectivity and re-run doctor".to_string()),
                BTreeMap::new(),
            )
        })
        .collect()
}
