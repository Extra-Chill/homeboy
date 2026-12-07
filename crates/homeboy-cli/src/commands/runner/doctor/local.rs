use super::*;
use types::*;

/// Probe the local runner.
///
/// `artifact_root` is injected rather than resolved here: the doctor reports
/// the artifact root it probed, and a probe that answered from a root the
/// command around it never resolved is exactly the readiness lie #7505 is
/// about. `None` means the caller could not resolve one, which keeps the
/// historical workspace-relative fallback below.
pub fn report(
    runner_id: &str,
    runner: Option<&Runner>,
    options: &RunnerDoctorOptions,
    artifact_root: Option<&Path>,
) -> RunnerDoctorOutput {
    let workspace_root = runner
        .and_then(|runner| runner.workspace_root.as_ref())
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let configured_workspace_root = runner
        .and_then(|runner| runner.workspace_root.as_ref())
        .map(PathBuf::from);
    let artifact_root = artifact_root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| workspace_root.join(".homeboy-artifacts"));
    let mut checks = Vec::new();
    let mut tools = BTreeMap::new();

    let homeboy = HomeboyProbe {
        version: homeboy_product_identity::product_version().to_string(),
        path: runner
            .and_then(|runner| runner.settings.homeboy_path.clone())
            .or_else(|| env::current_exe().ok().map(common::display_path)),
    };
    checks.push(checks::ok(
        "homeboy",
        format!("Homeboy {} is running", homeboy.version),
        None,
    ));

    let system = SystemProbe {
        os: env::consts::OS.to_string(),
        arch: env::consts::ARCH.to_string(),
        kernel: common::local_command_line("uname", &["-r"]),
    };
    checks.push(checks::ok(
        "system",
        format!("{} {} runner detected", system.os, system.arch),
        None,
    ));

    let cpu = CpuProbe {
        count: std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1),
    };
    checks.push(checks::ok(
        "cpu",
        format!("{} CPU cores detected", cpu.count),
        None,
    ));

    let memory = probes::local_memory_probe();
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
                "Install platform tools such as sysctl/vm_stat or run on Linux with /proc/meminfo"
                    .to_string(),
            ),
        ),
    });

    let disk = probes::local_disk_probe(&workspace_root);
    checks.push(match &disk {
        Some(disk) => checks::ok(
            "disk.workspace_root",
            format!("{} MB available at workspace root", disk.available_mb),
            None,
        ),
        None => checks::warning(
            "disk.workspace_root",
            "Workspace disk capacity could not be detected".to_string(),
            Some("Ensure df/statvfs is available for the workspace filesystem".to_string()),
        ),
    });

    let staging = workspace_root.join(".homeboy-tmp");
    let staging_probe = std::fs::create_dir_all(&staging)
        .ok()
        .and_then(|()| probes::local_disk_probe(&staging));
    checks.push(match staging_probe {
        Some(disk) if checks::staging_has_capacity(&disk) => checks::ok(
            "disk.staging",
            format!(
                "{} MB available at {}",
                disk.available_mb,
                staging.display()
            ),
            None,
        ),
        probe => checks::error(
            "disk.staging",
            format!(
                "Staging {} has {} MB available (requires 1024 MB and 1% free)",
                staging.display(),
                probe
                    .map(|disk| disk.available_mb.to_string())
                    .unwrap_or_else(|| "unknown".into())
            ),
            Some("Free runner staging capacity before gate work".into()),
            BTreeMap::new(),
        ),
    });

    let fallback_runner;
    let runner = match runner {
        Some(runner) => runner,
        None => {
            fallback_runner = Runner {
                id: runner_id.to_string(),
                kind: RunnerKind::Local,
                server_id: None,
                workspace_root: Some(workspace_root.display().to_string()),
                settings: Default::default(),
                env: Default::default(),
                secret_env: Default::default(),
                resources: Default::default(),
                policy: Default::default(),
            };
            &fallback_runner
        }
    };

    for spec in homeboy_lab_runner::RunnerToolRegistry::doctor_tools(runner) {
        if spec.id == "homeboy" {
            continue;
        }
        let probe = probes::local_tool_probe(&spec.command, &spec.version_args);
        checks.push(checks::tool_check(spec.clone(), &probe));
        tools.insert(spec.id.to_string(), probe);
    }

    for probe in homeboy::agents::agent_task_gate::egress::probe(&options.required_egress, "local")
    {
        checks.push(checks::egress_check(
            &probe.endpoint,
            probe.reachable,
            probe.error.as_deref(),
        ));
    }

    for command in normalized_required_tools(&options.required_tools) {
        let version_args = probes::required_tool_version_args(&command);
        let probe = probes::local_tool_probe(&command, &version_args);
        checks.push(checks::required_tool_check(&command, &probe));
        tools.entry(command).or_insert(probe);
    }

    let mut declared_tools = BTreeMap::new();
    for (source, specs) in probes::declared_tool_specs_by_source() {
        let mut source_tools = BTreeMap::new();
        for spec in specs {
            let probe = probes::local_tool_probe(&spec.command, &spec.version_args);
            source_tools.insert(spec.id.clone(), probe.clone());
            tools.entry(spec.id.clone()).or_insert(probe);
        }
        declared_tools.insert(source, source_tools);
    }

    // No intrinsic tool declares Playwright, so probe it here rather than
    // report a CLI that was never looked for as missing.
    let playwright = probes::tool_available(&tools, "playwright")
        || probes::local_tool_probe("playwright", &[]).available;
    let browser_ready = probes::local_browser_ready();
    let display_ready = probes::local_display_ready();
    let xvfb_ready = probes::local_xvfb_ready();
    let headed_browser_ready = probes::headed_browser_ready(display_ready, xvfb_ready);
    checks.push(checks::playwright_check(playwright, browser_ready));
    checks.push(checks::headed_browser_check(
        headed_browser_ready,
        display_ready,
        xvfb_ready,
    ));

    let workspace_writable = probes::local_path_writable(&workspace_root);
    checks.push(checks::path_writable_check(
        "workspace.writable",
        workspace_writable,
        &workspace_root,
        "Make the workspace root writable by the runner user or choose a writable checkout path",
    ));

    let artifact_store_available = probes::local_path_or_parent_writable(&artifact_root);
    checks.push(checks::path_writable_check(
        "artifact_store.available",
        artifact_store_available,
        &artifact_root,
        "Create the artifact root or configure HOMEBOY_ARTIFACT_ROOT to a writable directory",
    ));

    let homeboy_command = homeboy.path.as_deref().unwrap_or("homeboy");
    for extension_id in normalized_extension_ids(&options.extensions) {
        checks.push(extension_parity::local_check(
            homeboy_command,
            options.path.as_deref(),
            &extension_id,
        ));
    }

    let capabilities = probes::capabilities_from(
        true,
        false,
        true,
        workspace_writable,
        artifact_store_available,
    );
    let pressure = homeboy::core::runner_inventory::pressure_report(
        configured_workspace_root,
        super::PRESSURE_BUDGET,
    )
    .map_err(|error| {
        checks.push(checks::warning(
            "pressure",
            format!("Runner pressure could not be observed: {}", error.message),
            None,
        ))
    })
    .ok();

    let resources = RunnerResources {
        homeboy,
        system,
        cpu,
        memory,
        disk,
        workspace_root: common::display_path(workspace_root),
        artifact_root: common::display_path(artifact_root),
        tools,
        declared_tools,
    };

    RunnerDoctorOutput {
        variant: "doctor",
        command: "runner.doctor",
        runner_id: runner_id.to_string(),
        runner: runner_summary("local", Some(runner), None),
        status: checks::overall_status(&checks),
        failure: None,
        capabilities,
        resources,
        checks,
        secret_env_migration: None,
        diagnostics: None,
        daemon_recovery: None,
        admission_summary: None,
        provider_readiness: None,
        pressure,
        repairs: Vec::new(),
    }
}
