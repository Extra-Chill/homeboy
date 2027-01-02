use super::*;

/// #18733: isolated registrations retain monorepo package paths, while an
/// unregistered sibling remains discoverable from its portable manifest.
#[test]
fn isolated_gate_resolves_monorepo_packages_by_id_and_cwd() {
    let _guard = env_mutex();
    // Component resolution reads the process cwd, so only the child changes it.
    if !rerun_alone_for_process_isolation(
        module_path!(),
        "isolated_gate_resolves_monorepo_packages_by_id_and_cwd",
    ) {
        return;
    }
    let host_home = tempfile::tempdir().unwrap();
    for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
        std::env::remove_var(name);
    }
    std::env::set_var("HOME", host_home.path());
    let host = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    for repo in [host.path(), workspace.path()] {
        homeboy_test_support::git::init(repo);
        for id in ["first", "second"] {
            let package = repo.join("plugins").join(id);
            fs::create_dir_all(&package).unwrap();
            fs::write(
                package.join("homeboy.json"),
                json!({
                    "id": id, "extensions": {"fixture-extension": {}}
                })
                .to_string(),
            )
            .unwrap();
        }
    }
    let registry = homeboy_core::paths::components().unwrap();
    fs::create_dir_all(&registry).unwrap();
    for id in ["first", "second"] {
        fs::write(
            registry.join(format!("{id}.json")),
            json!({
                "local_path": host.path().join("plugins").join(id)
            })
            .to_string(),
        )
        .unwrap();
    }
    let mut selected = selected_gate_environment(
        &AgentTaskGateEnvironmentPolicy {
            isolate_home: true,
            admitted_component_id: Some("first".to_string()),
            ..AgentTaskGateEnvironmentPolicy::default()
        },
        None,
    )
    .unwrap();
    selected
        .register_admitted_component(workspace.path())
        .unwrap();
    let isolated_root = selected
        .isolated_home
        .as_ref()
        .unwrap()
        .join(".config/homeboy");
    let registration: serde_json::Value =
        serde_json::from_slice(&fs::read(isolated_root.join("components/first.json")).unwrap())
            .unwrap();
    assert_eq!(
        registration["local_path"],
        json!(workspace.path().join("plugins/first"))
    );
    assert!(!isolated_root.join("components/second.json").exists());

    let previous = std::env::current_dir().unwrap();
    for id in ["first", "second"] {
        let package = workspace.path().join("plugins").join(id);
        // ID lookup starts at the materialized repository root. The second
        // package has no isolated registration, only its portable manifest.
        std::env::set_current_dir(workspace.path()).unwrap();
        let by_id = homeboy_core::component::resolve_effective_in_root(
            &isolated_root,
            Some(id),
            None,
            None,
        );
        std::env::set_current_dir(&package).unwrap();
        let by_cwd =
            homeboy_core::component::resolve_effective_in_root(&isolated_root, None, None, None);
        std::env::set_current_dir(&previous).unwrap();
        for component in [by_id.unwrap(), by_cwd.unwrap()] {
            assert_eq!(component.id, id);
            assert_eq!(Path::new(&component.local_path), package);
            assert!(component
                .extensions
                .unwrap()
                .contains_key("fixture-extension"));
        }
    }
}

/// #18791: a Lab host without registrations uses the Cook's package path,
/// not the checkout root, for both test and lint's component resolution.
#[test]
fn isolated_gate_resolves_unregistered_monorepo_package_from_cook_cwd() {
    let _guard = env_mutex();
    if !rerun_alone_for_process_isolation(
        module_path!(),
        "isolated_gate_resolves_unregistered_monorepo_package_from_cook_cwd",
    ) {
        return;
    }
    let host_home = tempfile::tempdir().unwrap();
    for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
        std::env::remove_var(name);
    }
    std::env::set_var("HOME", host_home.path());
    let registry = homeboy_core::paths::components().unwrap();
    fs::create_dir_all(&registry).unwrap();
    assert_eq!(fs::read_dir(&registry).unwrap().count(), 0);
    let workspace = tempfile::tempdir().unwrap();
    homeboy_test_support::git::init(workspace.path());
    let package = workspace.path().join("plugins/events");
    fs::create_dir_all(&package).unwrap();
    fs::write(
        package.join("homeboy.json"),
        json!({"id": "events", "extensions": {"fixture-extension": {}}}).to_string(),
    )
    .unwrap();
    assert!(!workspace.path().join("homeboy.json").exists());

    // Lab may have no registration, or a copied controller registration whose
    // local_path cannot exist on the runner. Both must retain the admitted path.
    for stale_registration in [false, true] {
        if stale_registration {
            fs::write(
                registry.join("events.json"),
                json!({"local_path": workspace.path().join("missing-controller-checkout/plugins/events")})
                    .to_string(),
            )
            .unwrap();
        }
        for component_cwd in [Some("plugins/events"), Some(""), None] {
            // Round-trip the request policy as a remote Lab gate does.
            let policy = AgentTaskGateEnvironmentPolicy {
                isolate_home: true,
                admitted_component_id: Some("events".to_string()),
                component_cwd: component_cwd.map(str::to_owned),
                ..AgentTaskGateEnvironmentPolicy::default()
            };
            let policy = serde_json::from_value(serde_json::to_value(policy).unwrap()).unwrap();
            let mut selected = selected_gate_environment(&policy, None).unwrap();
            selected
                .register_admitted_component(workspace.path())
                .unwrap();
            let isolated_root = selected
                .isolated_home
                .as_ref()
                .unwrap()
                .join(".config/homeboy");
            let registration: serde_json::Value = serde_json::from_slice(
                &fs::read(isolated_root.join("components/events.json")).unwrap(),
            )
            .unwrap();
            let expected = if component_cwd == Some("plugins/events") {
                &package
            } else {
                workspace.path()
            };
            assert_eq!(registration["local_path"], json!(expected));
            if component_cwd == Some("plugins/events") {
                let previous = std::env::current_dir().unwrap();
                std::env::set_current_dir(workspace.path()).unwrap();
                // Both review test and review lint resolve their component by ID.
                let resolved = homeboy_core::component::resolve_effective_in_root(
                    &isolated_root,
                    Some("events"),
                    None,
                    None,
                );
                std::env::set_current_dir(previous).unwrap();
                let component = resolved.unwrap();
                assert_eq!(component.id, "events");
                assert_eq!(Path::new(&component.local_path), package);
                assert!(component
                    .extensions
                    .unwrap()
                    .contains_key("fixture-extension"));
            }
        }
    }
    assert_eq!(fs::read_dir(&registry).unwrap().count(), 1);
}

/// #15882: a registry-only component (no portable `homeboy.json`) resolves
/// inside the isolated gate HOME at the gate checkout, so the canonical
/// `homeboy review test <component>` gate passes preflight as it does in the
/// operator's shell.
#[cfg(unix)]
#[test]
fn gate_probe_resolves_a_registry_only_component_under_isolated_home() {
    let _guard = env_mutex();
    if !rerun_alone_for_process_isolation(
        module_path!(),
        "gate_probe_resolves_a_registry_only_component_under_isolated_home",
    ) {
        return;
    }
    let host_home = tempfile::tempdir().expect("host home");
    for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
        std::env::remove_var(name);
    }
    std::env::set_var("HOME", host_home.path());
    let registry = host_home.path().join(".config/homeboy/components");
    fs::create_dir_all(&registry).expect("host registry");
    fs::write(
        registry.join("registry-only.json"),
        r#"{"local_path":"/host/checkout","remote_url":"https://example.test/registry-only.git"}"#,
    )
    .expect("host registration");
    let workspace = tempfile::tempdir().expect("workspace");
    let bin = tempfile::tempdir().expect("bin");
    // Stands in for the real CLI: the component resolves only when it is
    // registered, at the gate checkout, in the HOME the probe runs under.
    homeboy_test_support::write_executable(
        &bin.path().join("homeboy"),
        r#"#!/bin/sh
record="${HOMEBOY_CONFIG_ROOT:-$HOME/.config/homeboy}/components/$3.json"
grep -q "\"local_path\": \"$PWD\"" "$record" 2>/dev/null \
  && grep -q '"remote_url": "https://example.test/registry-only.git"' "$record" \
  && { echo '{"success":true,"data":{"preflight":"ready"}}'; exit 0; }
echo '{"success":false,"summary":"Component not found"}'
exit 2
"#,
        0o755,
    )
    .expect("homeboy");
    std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.path().display()));

    let gates = VerifyGateOptions {
        verify: vec!["homeboy review test registry-only".to_string()],
        gate_environment: AgentTaskGateEnvironmentPolicy {
            isolate_home: true,
            admitted_component_id: Some("registry-only".to_string()),
            ..AgentTaskGateEnvironmentPolicy::default()
        },
        ..VerifyGateOptions::default()
    };
    preflight_verify_gate_options(workspace.path(), &gates)
        .expect("the probe resolves the registered component at the gate checkout");
}

/// #16268, #17569: a nested gate probe runs with the same component inputs
/// as the gate itself, including a sub-component's extensions when the
/// admitted root has none. Under HOME isolation the probe must
/// see the component's host-installed extensions, or it rejects a gate the
/// operator's own shell passes; and a failed probe reports what Homeboy
/// said on stdout rather than an empty stderr.
#[cfg(unix)]
#[test]
fn gate_probe_sees_the_components_linked_extensions_under_isolated_home() {
    let _guard = env_mutex();
    if !rerun_alone_for_process_isolation(
        module_path!(),
        "gate_probe_sees_the_components_linked_extensions_under_isolated_home",
    ) {
        return;
    }
    // This runs alone in a child process, so it owns HOME and PATH.
    let host_home = tempfile::tempdir().expect("host home");
    for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
        std::env::remove_var(name);
    }
    std::env::set_var("HOME", host_home.path());
    let extension = host_home
        .path()
        .join(".config/homeboy/extensions/probe-ext");
    fs::create_dir_all(&extension).expect("host extension");
    fs::write(
        extension.join("probe-ext.json"),
        r#"{"id":"probe-ext","name":"Probe","version":"1.0.0"}"#,
    )
    .expect("extension manifest");

    let workspace = tempfile::tempdir().expect("workspace");
    homeboy_test_support::git::run(workspace.path(), &["init"]);
    fs::write(
        workspace.path().join("homeboy.json"),
        r#"{"id":"probe-root"}"#,
    )
    .expect("admitted component without extensions");
    let sibling = workspace.path().join("sub-component");
    fs::create_dir(&sibling).expect("sub-component");
    fs::write(
        sibling.join("homeboy.json"),
        r#"{"id":"probe-component","extensions":{"probe-ext":{}}}"#,
    )
    .expect("portable component");
    let bin = tempfile::tempdir().expect("bin");
    let homeboy = bin.path().join("homeboy");
    // Stands in for the real CLI: the test capability resolves only when
    // the component's extension is installed in the HOME it runs under,
    // and a failure is reported the way Homeboy reports it, on stdout.
    homeboy_test_support::write_executable(
        &homeboy,
        r#"#!/bin/sh
manifest="${HOMEBOY_CONFIG_ROOT:-$HOME/.config/homeboy}/extensions/probe-ext/probe-ext.json"
[ -f "$manifest" ] && { echo '{"success":true,"data":{"preflight":"ready"}}'; exit 0; }
echo '{"success":false,"summary":"no linked extensions provide test support: probe-ext"}'
exit 2
"#,
        0o755,
    )
    .expect("homeboy");

    std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.path().display()));

    let gates = VerifyGateOptions {
        verify: vec!["homeboy review test probe-component --path sub-component".to_string()],
        gate_environment: AgentTaskGateEnvironmentPolicy {
            isolate_home: true,
            admitted_component_id: Some("probe-root".to_string()),
            ..AgentTaskGateEnvironmentPolicy::default()
        },
        ..VerifyGateOptions::default()
    };
    preflight_verify_gate_options(workspace.path(), &gates)
        .expect("the probe sees the extension the gate will see");
    let mut selected = selected_gate_environment(&gates.gate_environment, None)
        .expect("isolated gate environment");
    selected
        .configure_component_inputs(
            resolve_gate_component(&gates.gate_environment, workspace.path()).as_ref(),
            workspace.path(),
            &[],
            &|| false,
        )
        .unwrap();
    assert_eq!(selected.report.linked_extensions.len(), 1);
    assert_eq!(selected.report.linked_extensions[0].id, "probe-ext");
    let installed = selected
        .isolated_home
        .as_ref()
        .unwrap()
        .join(".config/homeboy/extensions/probe-ext");
    assert!(installed.is_symlink());
    assert_eq!(
        installed.canonicalize().unwrap(),
        extension.canonicalize().unwrap()
    );

    fs::remove_dir_all(&extension).expect("uninstall host extension");
    let error = preflight_verify_gate_options(workspace.path(), &gates)
        .expect_err("without the extension the gate cannot run");
    assert!(
        error.details["cause"]["message"]
            .as_str()
            .is_some_and(|message| message.contains(
                "the probe exited 2: no linked extensions provide test support: probe-ext"
            )),
        "{}",
        error.details["cause"]
    );
    assert!(
            error.message.contains(
                "missing declared extension(s) `probe-ext` (provision with `homeboy extension install <source> --id probe-ext`)"
            ),
            "{}",
            error.message
        );
}

/// #17769: a declared `homeboy review test` gate for a component whose
/// declared extension is not installed on the gate host resolves preflight
/// ready in an isolated HOME/XDG: the gate environment provisions it from
/// the controller's recorded source through the extension install path.
#[cfg(unix)]
#[test]
fn gate_env_provisions_declared_extension_so_review_test_preflight_is_ready() {
    let _guard = env_mutex();
    if !rerun_alone_for_process_isolation(
        module_path!(),
        "gate_env_provisions_declared_extension_so_review_test_preflight_is_ready",
    ) {
        return;
    }
    // This runs alone in a child process, so it owns HOME and PATH.
    let host_home = tempfile::tempdir().expect("host home");
    for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
        std::env::remove_var(name);
    }
    std::env::set_var("HOME", host_home.path());
    let controller_source = tempfile::tempdir().expect("controller extension source");
    let source = controller_source.path().join("probe-ext");
    fs::create_dir_all(&source).expect("extension source");
    let repo = |args: &[&str]| homeboy_test_support::git::run(&source, args);
    repo(&["init"]);
    repo(&["config", "user.name", "Test"]);
    repo(&["config", "user.email", "test@example.com"]);
    fs::write(
        source.join("probe-ext.json"),
        r#"{"id":"probe-ext","name":"Probe","version":"1.0.0"}"#,
    )
    .expect("extension manifest");
    homeboy_test_support::git::commit_all(&source, "pinned");
    let pinned = homeboy_core::git::head_sha(&source).unwrap();
    fs::write(
        source.join("probe-ext.json"),
        r#"{"id":"probe-ext","name":"Probe","version":"2.0.0"}"#,
    )
    .unwrap();
    homeboy_test_support::git::commit_all(&source, "newer");
    let newer = homeboy_core::git::head_sha(&source).unwrap();

    let workspace = tempfile::tempdir().expect("workspace");
    homeboy_test_support::git::run(workspace.path(), &["init"]);
    fs::write(
        workspace.path().join("homeboy.json"),
        r#"{"id":"probe-component","extensions":{"probe-ext":{}}}"#,
    )
    .expect("portable component");
    let bin = tempfile::tempdir().expect("bin");
    homeboy_test_support::write_executable(
        bin.path().join("homeboy"),
        r#"#!/bin/sh
manifest="${HOMEBOY_CONFIG_ROOT:-$HOME/.config/homeboy}/extensions/probe-ext/probe-ext.json"
[ -f "$manifest" ] && { echo '{"success":true,"data":{"preflight":"ready"}}'; exit 0; }
echo '{"success":false,"summary":"No extension provider configured for component probe-component"}'
exit 2
"#,
        0o755,
    )
    .expect("homeboy");
    std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.path().display()));

    let gates = VerifyGateOptions {
        verify: vec!["homeboy review test probe-component".to_string()],
        gate_environment: AgentTaskGateEnvironmentPolicy {
            isolate_home: true,
            isolate_xdg: true,
            admitted_component_id: Some("probe-component".to_string()),
            extension_sources: vec![AgentTaskGateExtensionSource {
                id: "probe-ext".to_string(),
                source: format!("file://{}", source.display()),
                revision: Some(pinned.clone()),
            }],
            ..AgentTaskGateEnvironmentPolicy::default()
        },
        ..VerifyGateOptions::default()
    };
    preflight_verify_gate_options(workspace.path(), &gates)
        .expect("the gate environment provisions the declared extension");
    assert!(
        !host_home
            .path()
            .join(".config/homeboy/extensions/probe-ext")
            .exists(),
        "gate preflight must not install the pin on the host"
    );
    let installed = homeboy_core::extension::lifecycle::install_with_revision(
        &format!("file://{}", source.display()),
        Some("probe-ext"),
        Some(&newer),
    )
    .unwrap();
    let revision = homeboy_core::extension::lifecycle::read_source_revision_at;
    let component = resolve_gate_component(&gates.gate_environment, workspace.path());
    let mut policy = gates.gate_environment;
    for expected in [&pinned, &newer] {
        policy.extension_sources[0].revision = Some(expected.clone());
        let mut environment = selected_gate_environment(&policy, None).unwrap();
        environment
            .configure_component_inputs(component.as_ref(), workspace.path(), &[], &|| false)
            .unwrap();
        let gate_install = environment
            .isolated_home
            .as_ref()
            .unwrap()
            .join(".config/homeboy/extensions/probe-ext");
        assert!(gate_install.is_symlink());
        assert_eq!(revision(&gate_install).as_ref(), Some(expected));
        assert_eq!(revision(&installed.path).as_ref(), Some(&newer));
    }
}

#[cfg(unix)]
struct PinnedGateFixture {
    _home: HomeGuard,
    repo: tempfile::TempDir,
    workspace: tempfile::TempDir,
    bin: tempfile::TempDir,
    policy: AgentTaskGateEnvironmentPolicy,
}

#[cfg(unix)]
impl PinnedGateFixture {
    fn new(command: &str, timeout: u64) -> Self {
        let home = HomeGuard::new();
        let repo = tempfile::tempdir().unwrap();
        let extensions = repo.path().join("extensions");
        let extension = extensions.join("pin-ext");
        fs::create_dir_all(&extension).unwrap();
        fs::create_dir_all(extensions.join("shared/lib")).unwrap();
        homeboy_test_support::write_executable(
            extensions.join("shared/lib/helper"),
            "original",
            0o755,
        )
        .unwrap();
        std::os::unix::fs::symlink("helper", extensions.join("shared/lib/helper-link")).unwrap();
        fs::write(
            extensions.join("homeboy-extension-root.json"),
            r#"{"shared_assets":["shared/lib"]}"#,
        )
        .unwrap();
        fs::write(extension.join("pin-ext.json"), json!({
            "id": "pin-ext", "name": "Pin", "version": "1.0.0",
            "isolated_home_paths": [".pin-tool"],
            "executable": {"runtime": {"setup_command": command, "setup_timeout_seconds": timeout}}
        }).to_string()).unwrap();
        homeboy_test_support::git::run(repo.path(), &["init"]);
        homeboy_test_support::git::run(repo.path(), &["config", "user.name", "Test"]);
        homeboy_test_support::git::run(repo.path(), &["config", "user.email", "test@example.com"]);
        homeboy_test_support::git::commit_all(repo.path(), "pin");
        let workspace = tempfile::tempdir().unwrap();
        let policy = AgentTaskGateEnvironmentPolicy {
            isolate_home: true,
            isolate_xdg: true,
            named_extensions: vec!["pin-ext".into()],
            extension_sources: vec![AgentTaskGateExtensionSource {
                id: "pin-ext".into(),
                source: format!("file://{}", repo.path().display()),
                revision: homeboy_core::git::head_sha(repo.path()),
            }],
            ..Default::default()
        };
        let bin = homeboy_core::test_support::exec_capable_tempdir();
        homeboy_test_support::write_executable(
            bin.path().join("setup"),
            format!("#!/bin/sh\n{command}\n"),
            0o755,
        )
        .unwrap();
        Self {
            _home: home,
            repo,
            workspace,
            bin,
            policy,
        }
    }

    fn declare_sibling(&mut self) {
        self.policy.named_extensions.clear();
        homeboy_test_support::git::run(self.workspace.path(), &["init"]);
        fs::write(
            self.workspace.path().join("homeboy.json"),
            r#"{"id":"root"}"#,
        )
        .unwrap();
        let sibling = self.workspace.path().join("sub");
        fs::create_dir(&sibling).unwrap();
        fs::write(
            sibling.join("homeboy.json"),
            r#"{"id":"sibling","extensions":{"pin-ext":{}}}"#,
        )
        .unwrap();
    }

    fn install_host_extension(&self) -> PathBuf {
        let host = homeboy_core::paths::extensions().unwrap().join("pin-ext");
        fs::create_dir_all(&host).unwrap();
        fs::write(
            host.join("pin-ext.json"),
            r#"{"id":"pin-ext","name":"Runner","version":"2.0.0"}"#,
        )
        .unwrap();
        fs::write(host.join(".source-revision"), "runner-revision").unwrap();
        host
    }

    fn run(&self, command: &str) -> AgentTaskGateReport {
        Self::run_gate(
            &self.policy,
            self.workspace.path(),
            self.bin.path(),
            command,
        )
    }

    fn run_gate(
        policy: &AgentTaskGateEnvironmentPolicy,
        workspace: &Path,
        bin: &Path,
        command: &str,
    ) -> AgentTaskGateReport {
        struct ResetSetupBinary;
        impl Drop for ResetSetupBinary {
            fn drop(&mut self) {
                TEST_SETUP_BINARY.set(None);
            }
        }
        TEST_SETUP_BINARY.set(Some(bin.join("setup")));
        let _reset = ResetSetupBinary;
        // Exercise one local attempt; the outer gate runner can automatically
        // re-gate an unavailable environment before returning its report.
        run_gate_argv_local(
            workspace,
            1,
            legacy_gate_argv(command),
            command,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            GateExecution {
                promotion_source: None,
                materialized_workspace: None,
                runtime_tmpdir: None,
                timeout: None,
                supervision: None,
                baseline_timeout_diagnostic: false,
                queued: Duration::ZERO,
                cpus: None,
            },
            policy,
            &[],
            None,
        )
        .unwrap()
    }
}

#[cfg(unix)]
struct PinFetchTrace {
    file: PathBuf,
    _env: homeboy_core::test_support::EnvVarGuard,
}

#[cfg(unix)]
impl PinFetchTrace {
    fn new(fixture: &PinnedGateFixture) -> Self {
        let file = fixture.bin.path().join("git-trace.jsonl");
        let env = homeboy_core::test_support::EnvVarGuard::set("GIT_TRACE2_EVENT", &file);
        Self { file, _env: env }
    }

    fn transfers(&self) -> usize {
        fs::read_to_string(&self.file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| {
                event["event"] == "cmd_name"
                    && matches!(event["name"].as_str(), Some("fetch" | "clone"))
            })
            .count()
    }
}

#[cfg(unix)]
#[test]
fn gate_pin_source_is_fetched_once_for_two_gates() {
    use homeboy_engine_primitives::phase_timing::capture_spans;

    let fixture = PinnedGateFixture::new("true", 5);
    let source = &fixture.policy.extension_sources[0];
    // Same files, different recorded revision: the gate must compare the pin
    // before selecting the runner install, without preparing a private copy.
    let host_root = homeboy_core::paths::extensions().unwrap();
    homeboy_core::extension::lifecycle::materialize_extension_input(
        &host_root,
        &source.id,
        &source.source,
        source.revision.as_deref(),
    )
    .unwrap();
    fs::write(host_root.join("pin-ext/.source-revision"), "other").unwrap();
    let trace = PinFetchTrace::new(&fixture);
    for (command, cached, fetched) in [("true", 0, 1), ("echo second", 1, 0)] {
        let (report, timing) = capture_spans(|| fixture.run(command));
        assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
        assert_eq!(report.environment.linked_extensions[0].preparation, None);
        let span = timing.span("stage.extension_provisioning").unwrap();
        assert_eq!(span.attributes["current"], 0);
        assert_eq!(span.attributes["cached"], cached);
        assert_eq!(span.attributes["fetched"], fetched);
        assert_eq!(trace.transfers(), 1);
    }
    fs::rename(fixture.repo.path(), fixture.bin.path().join("offline-repo")).unwrap();
    let (result, timing) = capture_spans(|| {
        super::super::preflight::preflight_gate_toolchains_local(
            fixture.workspace.path(),
            &fixture.policy,
            &[AgentTaskGateToolchainRequirement {
                command: "sh".into(),
                probe_arguments: vec!["true".into()],
                resolve_only: true,
            }],
            &[],
            None,
            Duration::from_secs(5),
            false,
        )
    });
    result.unwrap();
    assert_eq!(
        timing
            .span("stage.extension_provisioning")
            .unwrap()
            .attributes["cached"],
        1
    );
    assert_eq!(trace.transfers(), 1);
}

#[cfg(unix)]
#[test]
fn a_reused_verdict_provisions_no_extension() {
    use homeboy_engine_primitives::phase_timing::capture_spans;

    let mut fixture = PinnedGateFixture::new("true", 5);
    homeboy_test_support::git::init(fixture.workspace.path());
    homeboy_test_support::git::run(
        fixture.workspace.path(),
        &["commit", "--allow-empty", "-m", "base"],
    );
    let mut gates = VerifyGateOptions {
        hydrate_dependencies: false,
        ..Default::default()
    };
    fixture.policy.hydrate_rust_cache = false;
    fixture.policy.hydrate_dependencies = false;
    fixture.policy.variables.insert(
        homeboy_engine_primitives::test_execution::SUITE_TIMEOUT_ENV.into(),
        gates.gate_timeout().as_secs().to_string(),
    );
    gates.gate_environment = fixture.policy.clone();
    let source = &fixture.policy.extension_sources[0];
    let host = fixture.install_host_extension();
    fs::write(
        host.join(".source-revision"),
        source.revision.as_ref().unwrap(),
    )
    .unwrap();
    let trace = PinFetchTrace::new(&fixture);
    let first = fixture.run("true");
    assert!(!first.verdict.unwrap().reused);
    assert_eq!(trace.transfers(), 0);
    // The verdict exists, but a fresh execution would now need to fetch the pin.
    fs::remove_dir_all(host).unwrap();
    let (preflight, timing) = capture_spans(|| {
        cached_gate(
            fixture.workspace.path(),
            1,
            &legacy_gate_argv("true"),
            None,
            &gates,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            None,
        )
    });
    assert!(preflight.unwrap().verdict.unwrap().reused);
    assert!(timing.span("stage.extension_provisioning").is_none());
    let (local, timing) = capture_spans(|| fixture.run("true"));
    assert!(local.verdict.unwrap().reused);
    assert!(timing.span("stage.extension_provisioning").is_none());
    assert_eq!(trace.transfers(), 0);
}

#[cfg(unix)]
#[test]
fn gate_pins_of_one_source_share_one_fetch() {
    let mut fixture = PinnedGateFixture::new("true", 5);
    let other = fixture.repo.path().join("extensions/other-ext");
    fs::create_dir(&other).unwrap();
    fs::write(
        other.join("other-ext.json"),
        r#"{"id":"other-ext","name":"Other","version":"1.0.0"}"#,
    )
    .unwrap();
    homeboy_test_support::git::commit_all(fixture.repo.path(), "second extension");
    fixture.policy.extension_sources[0].revision = homeboy_core::git::head_sha(fixture.repo.path());
    fixture
        .policy
        .extension_sources
        .push(AgentTaskGateExtensionSource {
            id: "other-ext".into(),
            ..fixture.policy.extension_sources[0].clone()
        });
    fixture.policy.named_extensions.push("other-ext".into());
    let trace = PinFetchTrace::new(&fixture);
    let report = fixture.run(r#"cd "$HOME/.config/homeboy/extensions" && test -f pin-ext/pin-ext.json && test -f other-ext/other-ext.json && test -x shared/lib/helper"#);
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert_eq!(trace.transfers(), 1);
    // The entry is per extension, not per set of extensions in the gate.
    fixture.policy.named_extensions.pop();
    let report = fixture.run("echo one pin");
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert_eq!(trace.transfers(), 1);
}

#[cfg(unix)]
#[test]
fn gate_pin_failed_fetch_leaves_no_cached_source() {
    let fixture = PinnedGateFixture::new("true", 5);
    fixture.install_host_extension();
    let moved = fixture.bin.path().join("offline-repo");
    fs::rename(fixture.repo.path(), &moved).unwrap();
    let trace = PinFetchTrace::new(&fixture);
    let report = fixture.run("touch gate-started");
    assert!(report.environment_unavailable(), "{report:?}");
    assert!(!fixture.workspace.path().join("gate-started").exists());
    // Both the sparse fetch and the full clone fallback fail while offline.
    assert_eq!(trace.transfers(), 2);
    fs::rename(moved, fixture.repo.path()).unwrap();
    let report = fixture.run("touch gate-started");
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert!(fixture.workspace.path().join("gate-started").is_file());
    assert_eq!(trace.transfers(), 3);
    let report = fixture.run("echo already cached");
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert_eq!(trace.transfers(), 3);
}

#[cfg(unix)]
#[test]
fn gate_pin_reuses_prepared_setup_and_home() {
    let mut fixture = PinnedGateFixture::new(
        r#"set -eu
printf 'setup\n' >> "$SETUP_CALLS"
pwd > setup-ran
mkdir -p "$HOME/.pin-tool"
echo ready > "$HOME/.pin-tool/state""#,
        5,
    );
    let calls = fixture.workspace.path().join("calls");
    fixture
        .policy
        .variables
        .insert("SETUP_CALLS".into(), calls.display().to_string());
    use AgentTaskGateExtensionPreparation::{Prepared, Reused};
    let command = r#"set -eu
extension="$HOME/.config/homeboy/extensions/pin-ext"
test -L "$extension" && test -L "$HOME/.pin-tool"
test "$(cat "$HOME/.pin-tool/state")" = ready
test "$(cat "$extension/setup-ran")" = "$(cd "$extension" && pwd -P)""#;
    let mut prepared_path = None;
    for (run, state) in [("1", Prepared), ("2", Reused)] {
        // The Lab sets these for each job; they must not defeat reuse.
        for name in [
            homeboy_core::observation::LAB_OFFLOAD_METADATA_ENV,
            homeboy_core::deps::PREPARED_DEPENDENCY_ROOTS_ENV,
        ] {
            fixture.policy.variables.insert(name.into(), run.into());
        }
        let report = fixture.run(command);
        assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
        let link = &report.environment.linked_extensions[0];
        assert_eq!(link.preparation, Some(state));
        assert_eq!(link.home_paths, [".pin-tool"]);
        assert_eq!(
            prepared_path.get_or_insert_with(|| link.source.clone()),
            &link.source
        );
    }
    assert_eq!(fs::read_to_string(&calls).unwrap(), "setup\n");

    homeboy_test_support::git::run(
        fixture.repo.path(),
        &["commit", "--allow-empty", "-m", "same tree"],
    );
    fixture.policy.extension_sources[0].revision = homeboy_core::git::head_sha(fixture.repo.path());
    let report = fixture.run(command);
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    let link = &report.environment.linked_extensions[0];
    assert_eq!(link.preparation, Some(Reused));
    assert_eq!(
        link.source_revision,
        fixture.policy.extension_sources[0].revision
    );
    assert_eq!(Some(&link.source), prepared_path.as_ref());

    fs::write(
        fixture.repo.path().join("extensions/shared/lib/helper"),
        "changed asset",
    )
    .unwrap();
    homeboy_test_support::git::commit_all(fixture.repo.path(), "changed asset");
    fixture.policy.extension_sources[0].revision = homeboy_core::git::head_sha(fixture.repo.path());
    let report = fixture.run(command);
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    let link = &report.environment.linked_extensions[0];
    assert_eq!(link.preparation, Some(Prepared));
    assert_ne!(Some(&link.source), prepared_path.as_ref());
    assert_eq!(fs::read_to_string(&calls).unwrap(), "setup\nsetup\n");

    fixture
        .policy
        .variables
        .insert("SETUP_VARIANT".into(), "alternate".into());
    let report = fixture.run(command);
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert_eq!(
        report.environment.linked_extensions[0].preparation,
        Some(Prepared)
    );
}

#[cfg(unix)]
#[test]
fn gate_pin_concurrent_gates_have_one_builder() {
    let mut fixture = PinnedGateFixture::new(
        r#"set -eu
printf 'setup\n' >> "$SETUP_CALLS"
for attempt in 1 2 3 4 5 6 7 8 9 10; do
    test -f "$SETUP_CALLS.release" && break
    sleep 0.1
done
test -f "$SETUP_CALLS.release"
touch setup-ran"#,
        10,
    );
    let calls = fixture.workspace.path().join("calls");
    fixture
        .policy
        .variables
        .insert("SETUP_CALLS".into(), calls.display().to_string());
    let command = r#"test -f "$HOME/.config/homeboy/extensions/pin-ext/setup-ran""#;
    std::thread::scope(|scope| {
        // Borrow only thread-safe fields, not the HOME guard held by this thread.
        let run = || {
            PinnedGateFixture::run_gate(
                &fixture.policy,
                fixture.workspace.path(),
                fixture.bin.path(),
                command,
            )
        };
        let first = scope.spawn(run);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !calls.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(calls.exists(), "first builder did not start");
        let second = scope.spawn(run);
        fs::write(calls.with_extension("release"), "").unwrap();
        let first = first.join().unwrap();
        let second = second.join().unwrap();
        for report in [&first, &second] {
            assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
        }
        assert_eq!(
            first.environment.linked_extensions[0].preparation,
            Some(AgentTaskGateExtensionPreparation::Prepared)
        );
        assert_eq!(
            second.environment.linked_extensions[0].preparation,
            Some(AgentTaskGateExtensionPreparation::Reused)
        );
    });
    assert_eq!(fs::read_to_string(calls).unwrap(), "setup\n");
}

#[cfg(unix)]
#[test]
fn gate_pin_reuses_host_only_when_source_content_matches() {
    let fixture = PinnedGateFixture::new(
        r#"set -eu
mkdir -p "$HOME/.pin-tool" "$XDG_CACHE_HOME" "$CARGO_HOME" "$COMPOSER_CACHE_DIR" "$npm_config_cache"
touch setup-ran "$HOME/.pin-tool/state" "$XDG_CACHE_HOME/setup-cache" "$CARGO_HOME/setup-cache" "$COMPOSER_CACHE_DIR/setup-cache" "$npm_config_cache/setup-cache""#,
        5,
    );
    let source = &fixture.policy.extension_sources[0];
    fs::write(fixture.repo.path().join("unrelated.txt"), "new commit").unwrap();
    homeboy_test_support::git::commit_all(fixture.repo.path(), "unrelated change");
    let host_root = homeboy_core::paths::extensions().unwrap();
    let host_revision = homeboy_core::git::head_sha(fixture.repo.path());
    assert_ne!(host_revision, source.revision);
    homeboy_core::extension::lifecycle::materialize_extension_input(
        &host_root,
        &source.id,
        &source.source,
        host_revision.as_deref(),
    )
    .unwrap();
    let host = host_root.join("pin-ext");
    fs::create_dir(host.join("vendor")).unwrap();
    fs::write(host.join("vendor/dependency"), "generated").unwrap();
    fs::write(host.join(".composer-install.lock"), "").unwrap();

    let report = fixture.run(r#"test -L "$HOME/.config/homeboy/extensions/pin-ext" && test -L "$HOME/.config/homeboy/extensions/shared" && test ! -e "$HOME/.config/homeboy/extensions/pin-ext/setup-ran""#);
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert!(!host.join("setup-ran").exists());
    assert!(prepared_pin_entries().is_empty());
    assert_eq!(report.environment.linked_extensions[0].preparation, None);

    // Even a mode-only shared-asset difference needs the private pin and setup.
    use std::os::unix::fs::PermissionsExt;
    let host_asset = host_root.join("shared/lib/helper");
    fs::set_permissions(&host_asset, fs::Permissions::from_mode(0o644)).unwrap();
    let report = fixture.run(r#"cd "$HOME/.config/homeboy/extensions" && test -L pin-ext && test -L shared/lib && test -f pin-ext/setup-ran && test -x shared/lib/helper && test -L shared/lib/helper-link"#);
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert!(!host.join("setup-ran").exists());
    assert_eq!(
        fs::metadata(host_asset).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let host_home = PathBuf::from(std::env::var_os("HOME").unwrap());
    for path in [
        ".pin-tool/state",
        ".cache/setup-cache",
        ".cargo/setup-cache",
        ".composer-cache/setup-cache",
        ".npm/setup-cache",
    ] {
        assert!(
            !host_home.join(path).exists(),
            "setup wrote {path} to host HOME"
        );
    }
}

#[cfg(unix)]
fn prepared_pin_entries() -> Vec<PathBuf> {
    fs::read_dir(homeboy_core::engine::temp::runtime_tmp_root().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("cache-gate-prepared-extension-")
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn a_needed_extension_that_cannot_be_provisioned_stops_the_gate() {
    let mut fixture = PinnedGateFixture::new("echo setup-broke >&2; exit 23", 5);
    fixture.declare_sibling();
    // A mismatched install is not a substitute for a pin that failed setup.
    fixture.install_host_extension();
    for command in [
        "touch gate-started; homeboy review test sibling",
        "touch gate-started; (cd sub && homeboy --placement local review lint)",
        "touch gate-started; homeboy review test --extension=pin-ext",
    ] {
        let report = fixture.run(command);
        assert!(
            !fixture.workspace.path().join("gate-started").exists(),
            "{report:?}"
        );
        assert!(report.environment_unavailable(), "{report:?}");
        assert!(report.environment.linked_extensions.is_empty());
        let diagnostic = report.failure_evidence.unwrap().summary;
        for expected in [
            "pin-ext",
            "exit code 23",
            "setup-broke",
            "homeboy extension install",
        ] {
            assert!(diagnostic.contains(expected), "{diagnostic}");
        }
    }
    fixture.policy.admitted_component_id = Some("sibling".into());
    fixture.policy.component_cwd = Some("sub".into());
    let report = fixture.run("touch gate-started");
    assert!(report.environment_unavailable(), "{report:?}");
    assert!(!fixture.workspace.path().join("gate-started").exists());
}

#[cfg(unix)]
#[test]
fn an_unrelated_siblings_extension_does_not_stop_a_gate() {
    let mut fixture = PinnedGateFixture::new("echo setup-broke >&2; exit 23", 5);
    fixture.declare_sibling();
    let report = fixture.run("touch gate-started");
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert!(fixture.workspace.path().join("gate-started").is_file());
    let [missing] = report.environment.unprovisioned_extensions.as_slice() else {
        panic!("expected one failed pin: {report:?}");
    };
    assert_eq!(missing.id, "pin-ext");
    assert!(missing.reason.as_deref().unwrap().contains("setup-broke"));

    // A dynamically invoked command can still hit the missing capability.
    let report = fixture.run(r#"printf '%s\n' '{"success":false,"diagnostics":{"code":"validation.invalid_argument","message":"Component sibling has no linked extensions that provide test support, and 1 manifest(s) could not be read: pin-ext (The extension is not installed.)"}}'; exit 2"#);
    let summary = report.failure_evidence.unwrap().summary;
    assert!(summary.contains("setup-broke"), "{summary}");
}

#[cfg(unix)]
#[test]
fn a_controller_path_is_not_an_install_source_on_a_runner() {
    let mut fixture = PinnedGateFixture::new("touch setup-ran", 5);
    let host = fixture.install_host_extension();
    fs::write(
        host.join(".source-url"),
        format!("file://{}", fixture.repo.path().display()),
    )
    .unwrap();
    let command = r#"test -L "$HOME/.config/homeboy/extensions/pin-ext" && test ! -e "$HOME/.config/homeboy/extensions/pin-ext/setup-ran""#;
    let policy = std::mem::take(&mut fixture.policy);
    let mut discovered = policy.clone();
    discovered.extension_sources.clear();
    for controller in [&policy, &discovered] {
        fixture.policy = runner_extension_policy(
            controller,
            fixture.workspace.path(),
            &[legacy_gate_argv(command)],
        );
        assert!(fixture.policy.extension_sources.is_empty());
        let report = fixture.run(command);
        assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
        let [linked] = report.environment.linked_extensions.as_slice() else {
            panic!("expected the runner install: {report:?}");
        };
        assert_eq!(linked.source_revision.as_deref(), Some("runner-revision"));
        assert!(!linked.pinned);
    }
    fixture.policy = policy;
    fixture.policy.extension_sources[0].source = fixture.repo.path().display().to_string();
    let report = fixture.run(r#"test -f "$HOME/.config/homeboy/extensions/pin-ext/setup-ran""#);
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
}

#[cfg(unix)]
#[test]
fn gate_pin_setup_failure_stops_before_gate_command() {
    let fixture = PinnedGateFixture::new(
        r#"set -eu
mkdir -p "$HOME/.pin-tool"
if ! test -f "$HOME/.pin-tool/partial"; then
    touch "$HOME/.pin-tool/partial" dirty-source
    echo setup-broke >&2
    exit 23
fi
test ! -e dirty-source
touch setup-ran"#,
        5,
    );
    let report = fixture.run("touch gate-started");
    assert!(
        !fixture.workspace.path().join("gate-started").exists(),
        "{report:?}"
    );
    assert!(report.environment_unavailable(), "{report:?}");
    let diagnostic = report.failure_evidence.unwrap().summary;
    for expected in [
        "pin-ext",
        "exit code 23",
        "setup-broke",
        "homeboy extension install",
    ] {
        assert!(diagnostic.contains(expected), "{diagnostic}");
    }
    let entries = prepared_pin_entries();
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].join("ready").exists());
    assert!(entries[0].join("home/.pin-tool/partial").is_file());
    let report = fixture.run(r#"test -f "$HOME/.pin-tool/partial" && test -f "$HOME/.config/homeboy/extensions/pin-ext/setup-ran""#);
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded, "{report:?}");
    assert!(entries[0].join("ready").is_file());
    assert_eq!(
        report.environment.linked_extensions[0].preparation,
        Some(AgentTaskGateExtensionPreparation::Prepared)
    );
}

#[cfg(unix)]
#[test]
fn gate_pin_setup_honors_manifest_timeout() {
    let fixture = PinnedGateFixture::new("sleep 30 & wait", 1);
    let report = fixture.run("touch gate-started");
    assert!(
        !fixture.workspace.path().join("gate-started").exists(),
        "{report:?}"
    );
    assert!(report.environment_unavailable(), "{report:?}");
    let diagnostic = report.failure_evidence.unwrap().summary;
    assert!(
        diagnostic.contains("pin-ext") && diagnostic.contains("setup timed out after 1 s"),
        "{diagnostic}"
    );
}

#[cfg(unix)]
#[test]
fn toolchain_preflight_runs_in_owned_scratch() {
    let _home = HomeGuard::new();
    // Deliberately hermetic: the probe is addressed by absolute path so the
    // test never mutates PATH. Sibling tests spawn `sh` without holding
    // ENV_MUTEX, so clobbering PATH here would break them under the test
    // harness's parallelism.
    let workspace = tempfile::tempdir().expect("workspace");
    let runtime_tmpdir = tempfile::tempdir_in("/tmp").expect("short runtime tmpdir");
    let bin = homeboy_core::test_support::exec_capable_tempdir();
    let tool = bin.path().join("record-tmpdir");
    homeboy_test_support::write_executable(
        &tool,
        "#!/bin/sh\nset -eu\ntest \"$TMPDIR\" = \"$TMP\"\ntest \"$TMPDIR\" = \"$TEMP\"\ntest -f \"$TMPDIR/.homeboy-run-owner-v1.json\"\n",
        0o755,
    )
    .expect("tool");

    preflight_gate_toolchains(
        workspace.path(),
        &AgentTaskGateEnvironmentPolicy::default(),
        &[AgentTaskGateToolchainRequirement {
            resolve_only: false,
            command: tool.display().to_string(),
            probe_arguments: vec!["initialize".to_string()],
        }],
        &[],
        Some(runtime_tmpdir.path()),
        Duration::from_secs(10),
    )
    .expect("preflight probes run in owned scratch");
}

#[cfg(unix)]
#[test]
fn toolchain_preflight_honors_its_deadline_reaps_descendants_and_records_failure() {
    let _home = HomeGuard::new();
    let workspace = tempfile::tempdir().expect("workspace");
    let store = homeboy_core::observation::ObservationStore::open_initialized_at(
        workspace.path().join("observe.db"),
    )
    .unwrap();
    let run_id = store
        .start_run(homeboy_core::observation::NewRunRecordBuilder::new("agent-task").build())
        .unwrap()
        .id;
    let _timing = homeboy_core::observation::phase_context::for_run(&store, &run_id);
    let bin = tempfile::tempdir().expect("bin");
    let pid_file = workspace.path().join("descendant.pid");
    let tool = bin.path().join("hung-tool");
    homeboy_test_support::write_executable(
        &tool,
        format!(
            "#!/bin/sh\n/bin/sleep 30 &\necho $! > '{}'\nwait\n",
            pid_file.display()
        ),
        0o755,
    )
    .expect("tool");

    let started = std::time::Instant::now();
    let error = preflight_gate_toolchains(
        workspace.path(),
        &AgentTaskGateEnvironmentPolicy::default(),
        &[AgentTaskGateToolchainRequirement {
            resolve_only: false,
            command: tool.display().to_string(),
            probe_arguments: Vec::new(),
        }],
        &[],
        None,
        Duration::from_millis(500),
    )
    .expect_err("hung toolchain probe must time out");

    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(error.retryable, Some(true));
    assert_eq!(
        error.details["toolchain_preflight"]["timed_out"], true,
        "{:#}",
        error.details
    );
    assert_eq!(error.details["toolchain_preflight"]["timeout_ms"], 500);
    let descendant_pid = fs::read_to_string(pid_file)
        .expect("descendant pid")
        .trim()
        .parse::<libc::pid_t>()
        .expect("numeric descendant pid");
    assert!(
        !homeboy_engine_primitives::command::process_is_running(descendant_pid as u32),
        "toolchain preflight left descendant {descendant_pid} runnable"
    );
    let spans = store.phase_spans(&run_id).unwrap();
    let preflight_span = spans
        .span("admit.gate_toolchains")
        .expect("recorded toolchain preflight span");
    assert_eq!(
        preflight_span.status,
        homeboy_engine_primitives::phase_timing::PhaseStatus::Failed
    );
    assert!(preflight_span.duration_ms.unwrap() >= 500.0);
}

#[cfg(unix)]
#[test]
fn toolchain_preflight_shares_one_total_deadline_across_probes() {
    let _home = HomeGuard::new();
    let workspace = tempfile::tempdir().expect("workspace");
    let bin = tempfile::tempdir().expect("bin");
    let first = bin.path().join("first-tool");
    let second = bin.path().join("second-tool");
    homeboy_test_support::write_executable(&first, "#!/bin/sh\n/bin/sleep 0.1\n", 0o755)
        .expect("first tool");
    homeboy_test_support::write_executable(&second, "#!/bin/sh\n/bin/sleep 0.05\nexit 7\n", 0o755)
        .expect("second tool");

    let started = std::time::Instant::now();
    let error = preflight_gate_toolchains(
        workspace.path(),
        &AgentTaskGateEnvironmentPolicy::default(),
        &[
            AgentTaskGateToolchainRequirement {
                resolve_only: false,
                command: first.display().to_string(),
                probe_arguments: Vec::new(),
            },
            AgentTaskGateToolchainRequirement {
                resolve_only: false,
                command: second.display().to_string(),
                probe_arguments: Vec::new(),
            },
        ],
        &[],
        None,
        Duration::from_secs(10),
    )
    .expect_err("second probe must consume only the first probe's remaining deadline");

    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(error.details["toolchain_preflight"]["timed_out"], false);
    assert_eq!(
        error.details["toolchain_preflight"]["command"],
        second.display().to_string()
    );
    assert!(
        error.details["toolchain_preflight"]["probe_timeout_ms"]
            .as_u64()
            .expect("per-probe timeout")
            < 10_000
    );
}

#[cfg(unix)]
#[test]
fn toolchain_preflight_bounds_output_and_reports_capture_metadata() {
    let _home = HomeGuard::new();
    let workspace = tempfile::tempdir().expect("workspace");
    let bin = tempfile::tempdir().expect("bin");
    let tool = bin.path().join("noisy-tool");
    homeboy_test_support::write_executable(
        &tool,
        "#!/bin/sh\nyes stdout | head -c 70000\nyes stderr | head -c 70000 >&2\nexit 7\n",
        0o755,
    )
    .expect("tool");

    let error = preflight_gate_toolchains(
        workspace.path(),
        &AgentTaskGateEnvironmentPolicy::default(),
        &[AgentTaskGateToolchainRequirement {
            resolve_only: false,
            command: tool.display().to_string(),
            probe_arguments: Vec::new(),
        }],
        &[],
        None,
        Duration::from_secs(10),
    )
    .expect_err("noisy failed probe must return diagnostics");

    let diagnostics = &error.details["toolchain_preflight"];
    assert_eq!(diagnostics["capture_limit_bytes"], 65_536);
    assert_eq!(diagnostics["stdout"]["bytes_seen"], 70_000);
    assert_eq!(diagnostics["stderr"]["bytes_seen"], 70_000);
    assert_eq!(diagnostics["stdout"]["bytes_retained"], 65_536);
    assert_eq!(diagnostics["stderr"]["bytes_retained"], 65_536);
    assert_eq!(diagnostics["stdout"]["truncated"], true);
    assert_eq!(diagnostics["stderr"]["truncated"], true);
    assert_eq!(
        diagnostics["stdout"]["tail"]
            .as_str()
            .expect("stdout tail")
            .len(),
        65_536
    );
    assert_eq!(
        diagnostics["stderr"]["tail"]
            .as_str()
            .expect("stderr tail")
            .len(),
        65_536
    );
}

#[test]
fn gate_environment_relocates_isolated_config_root_and_data_roots_into_gate_home() {
    let _home = HomeGuard::new();
    let runtime_tmpdir = tempfile::tempdir().expect("runtime tmpdir");
    let operator = tempfile::tempdir().expect("operator roots");
    let operator_root = |name: &str| operator.path().join(name).display().to_string();
    // The controller's ambient process environment, plus the roots a Cook
    // step injects into the gate's declared variables.
    let ambient: BTreeMap<String, String> = [
        ("PATH", "/usr/bin".to_string()),
        ("HOME", operator_root("home")),
        ("HOMEBOY_CONFIG_ROOT", operator_root("config")),
        ("HOMEBOY_DATA_DIR", operator_root("data")),
        ("HOMEBOY_ARTIFACT_ROOT", operator_root("artifacts")),
        // Set on every step child by the daemon that spawned it.
        (
            homeboy_core::paths::DAEMON_STATE_DIR_ENV,
            operator_root("daemon"),
        ),
        // The supervising Cook's own identity (set by a bound step child).
        (
            homeboy_core::daemon::step_job::LOCAL_COOK_SUPERVISOR_JOB_ID_ENV,
            "supervisor-job".to_string(),
        ),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect();
    for mode in [
        AgentTaskGateEnvironmentMode::Inherit,
        AgentTaskGateEnvironmentMode::Replace,
    ] {
        let mut policy = AgentTaskGateEnvironmentPolicy {
            mode,
            ..AgentTaskGateEnvironmentPolicy::default()
        };
        assert!(policy.isolate_home);
        for name in ["HOMEBOY_CONFIG_ROOT", "HOMEBOY_DATA_DIR"] {
            policy
                .variables
                .insert(name.to_string(), ambient[name].clone());
        }
        let selected = selected_gate_environment(&policy, Some(runtime_tmpdir.path()))
            .expect("gate environment");
        let gate_home = selected.isolated_home.clone().expect("isolated gate home");

        // Effective child environment: ambient, then the gate overlay.
        let setup = selected.hydration_environment();
        let mut effective = if setup.clear {
            BTreeMap::new()
        } else {
            ambient.clone()
        };
        for name in &setup.remove {
            effective.remove(name);
        }
        effective.extend(setup.set.clone());

        assert_eq!(
            effective.get("HOME").map(PathBuf::from),
            Some(gate_home.clone())
        );
        for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
            let value = effective
                .get(*name)
                .unwrap_or_else(|| panic!("{name} must be pinned for {mode:?}"));
            assert!(
                PathBuf::from(value).starts_with(&gate_home),
                "{name}={value} must stay inside the gate home {}",
                gate_home.display()
            );
        }
        for name in COOK_SUPERVISOR_PRIVATE_ENV_VARS {
            assert!(
                !effective.contains_key(*name),
                "{name} is the supervisor's own identity and must not reach a {mode:?} gate"
            );
        }
        for (name, value) in &effective {
            if name.starts_with("HOMEBOY_") {
                assert!(
                    !value.starts_with(operator.path().to_string_lossy().as_ref()),
                    "{name}={value} reaches the controller's roots"
                );
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn gate_command_drops_worker_identity_but_keeps_capabilities_and_policy_inputs() {
    use homeboy_core::runner_job_environment::{
        is_runner_job_identity_env, RUNNER_JOB_IDENTITY_ENV,
    };

    const WORKER: &str = "TEST_GATE_IDENTITY_WORKER";
    if std::env::var_os(WORKER).is_none() {
        let test_name = homeboy_core::test_support::harness_test_name(
            module_path!(),
            "gate_command_drops_worker_identity_but_keeps_capabilities_and_policy_inputs",
        );
        let mut worker = Command::new(std::env::current_exe().expect("test binary"));
        worker.args(["--exact", &test_name, "--nocapture"]);
        worker.env(WORKER, "1");
        let (prefixes, names) = RUNNER_JOB_IDENTITY_ENV;
        for prefix in prefixes {
            worker.env(format!("{prefix}FUTURE_CONTROL"), "worker-identity");
        }
        for name in names.iter().chain(COOK_SUPERVISOR_PRIVATE_ENV_VARS) {
            worker.env(name, "worker-identity");
        }
        worker.env("HOMEBOY_WP_CODEBOX_BIN", "/worker/codebox");
        worker.env("HOMEBOY_NO_UPDATE_CHECK", "1");
        let output = homeboy_core::test_support::run_child_test(&mut worker, &test_name);
        assert!(
            output.status.success(),
            "worker failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let _home = HomeGuard::new();
    assert_eq!(
        std::env::var("HOMEBOY_RUNNER_JOB_ID").unwrap(),
        "worker-identity"
    );
    let runtime_tmpdir = tempfile::tempdir().expect("runtime tmpdir");
    let mut policy = AgentTaskGateEnvironmentPolicy::default();
    policy
        .variables
        .insert("HOMEBOY_GATE_INPUT".into(), "declared".into());
    let selected =
        selected_gate_environment(&policy, Some(runtime_tmpdir.path())).expect("gate environment");
    let mut command = Command::new("/usr/bin/env");
    selected.apply(&mut command);
    let output = command.output().expect("gate command");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("environment output");
    let environment: BTreeMap<_, _> = stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    for name in environment.keys() {
        assert!(!is_runner_job_identity_env(name), "leaked {name}");
        assert!(
            !COOK_SUPERVISOR_PRIVATE_ENV_VARS.contains(name),
            "leaked {name}"
        );
    }
    assert_eq!(
        environment.get("HOMEBOY_WP_CODEBOX_BIN"),
        Some(&"/worker/codebox")
    );
    assert_eq!(environment.get("HOMEBOY_NO_UPDATE_CHECK"), Some(&"1"));
    assert_eq!(environment.get("HOMEBOY_GATE_INPUT"), Some(&"declared"));

    // Even an identity name is allowed when explicitly owned by gate policy.
    policy
        .variables
        .insert("HOMEBOY_RUN_ID".into(), "gate-run".into());
    let selected =
        selected_gate_environment(&policy, Some(runtime_tmpdir.path())).expect("gate environment");
    assert!(!selected
        .hydration_environment()
        .remove
        .contains(&"HOMEBOY_RUN_ID".to_string()));
    let mut command = Command::new("/usr/bin/env");
    selected.apply(&mut command);
    let output = command
        .output()
        .expect("gate command with explicit identity");
    assert!(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line == "HOMEBOY_RUN_ID=gate-run"));
}

#[test]
fn isolated_gate_download_cache_uses_injected_data_root() {
    let _home = HomeGuard::new();
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let policy = AgentTaskGateEnvironmentPolicy {
        isolate_home: true,
        ..AgentTaskGateEnvironmentPolicy::default()
    };
    let cache_env = homeboy_core::deps::DEPENDENCY_DOWNLOAD_CACHE_ROOT_ENV;
    let data_root = context.data_dir();
    let expected = data_root.join("runtime/tmp");

    let selected = verdict::with_data_root(Some(&data_root), || {
        selected_gate_environment(&policy, None).expect("gate environment")
    });
    assert_eq!(
        selected.values.get(cache_env).map(Path::new),
        Some(expected.as_path())
    );

    let selected = verdict::with_data_root(None, || {
        selected_gate_environment(&policy, None).expect("in-memory gate environment")
    });
    assert!(!selected.values.contains_key(cache_env));
}

#[cfg(unix)]
#[test]
fn isolated_gate_caches_share_only_downloads() {
    // A private home alone does not stop concurrent gates from leasing its caches.
    {
        let _guard = env_mutex();
        if !rerun_alone_for_process_isolation(
            module_path!(),
            "isolated_gate_caches_share_only_downloads",
        ) {
            return;
        }
    }
    let _home = homeboy_core::test_support::HomeGuard::new();
    let policy = AgentTaskGateEnvironmentPolicy::default();
    let first = selected_gate_environment(&policy, None).expect("first gate environment");
    let second = selected_gate_environment(&policy, None).expect("second gate environment");
    let first_home = Path::new(&first.values["HOME"]);
    let second_home = Path::new(&second.values["HOME"]);
    assert_ne!(first_home, second_home);

    let cases = [
        (
            "npm_config_cache",
            "~/.npm",
            ".npm/_cacache",
            "cache-gate-npm",
        ),
        (
            "COMPOSER_CACHE_DIR",
            "~/.composer-cache",
            ".composer-cache",
            "cache-gate-composer",
        ),
    ];
    let runtime_root = homeboy_core::engine::temp::runtime_tmp_root().unwrap();
    let cleanup = |store_name: &str| {
        homeboy_core::engine::temp::cleanup_runtime_tmp_bounded(
            homeboy_core::engine::temp::RuntimeTempCleanupOptions {
                apply: true,
                older_than_days: 0,
                managed_older_than_days: None,
                prefix: Some(store_name),
                limit: 10,
                run_max_bytes: u64::MAX,
                run_max_count: usize::MAX,
                cursor: None,
                deadline: None,
            },
        )
        .expect("runtime-temp cleanup")
    };
    for (name, setting, link, store_name) in cases {
        let store = runtime_root.join(store_name).canonicalize().unwrap();
        for (selected, home) in [(&first, first_home), (&second, second_home)] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &format!("printf '%s\\n' \"$HOME\" \"${name}\"")]);
            selected.apply(&mut command);
            let output = command.output().unwrap();
            assert!(output.status.success());
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("{}\n{setting}\n", home.display())
            );
            assert_eq!(home.join(link).canonicalize().unwrap(), store);
        }
        let mut explicit_policy = policy.clone();
        explicit_policy
            .preserve
            .insert(name.into(), "HOME/custom-cache".into());
        let explicit = selected_gate_environment(&explicit_policy, None).expect("explicit mapping");
        assert_eq!(
            Path::new(&explicit.values[name]),
            PathBuf::from(std::env::var_os("HOME").unwrap()).join("custom-cache")
        );
        assert!(!Path::new(&explicit.values["HOME"]).join(link).exists());
        assert_eq!(
            cleanup(store_name).removed_count,
            0,
            "live gates protect the cache"
        );
    }
    fs::create_dir(first_home.join(".npm/_npx")).unwrap();
    assert!(!second_home.join(".npm/_npx").exists());

    drop(first);
    for (_, _, _, store_name) in cases {
        assert_eq!(
            cleanup(store_name).removed_count,
            0,
            "the second gate still holds a lease"
        );
    }
    drop(second);
    for (_, _, _, store_name) in cases {
        assert_eq!(
            cleanup(store_name).removed_count,
            1,
            "retention can reclaim the idle cache"
        );
        assert!(!runtime_root.join(store_name).exists());
    }
}

#[cfg(unix)]
#[test]
fn gate_setup_keeps_its_xdg_cache_for_one_component() {
    let _home = homeboy_core::test_support::HomeGuard::new();
    let policy = AgentTaskGateEnvironmentPolicy {
        admitted_component_id: Some("test.component".into()),
        ..AgentTaskGateEnvironmentPolicy::default()
    };
    let setup = |policy: &AgentTaskGateEnvironmentPolicy, script: &str| {
        let hydration = GateHydrationEnvironment::prepare(policy).expect("setup environment");
        let environment = hydration.environment();
        let mut command = Command::new("/bin/sh");
        if environment.clear {
            command.env_clear();
        }
        for name in environment.remove {
            command.env_remove(name);
        }
        let status = command
            .envs(environment.set)
            .args(["-ec", script])
            .status()
            .expect("run setup command");
        assert!(status.success(), "setup command failed: {script}");
        hydration.finish(true);
    };
    setup(&policy, r#"echo cached > "$XDG_CACHE_HOME/marker""#);
    setup(
        &policy,
        r#"test "$(cat "$XDG_CACHE_HOME/marker")" = cached"#,
    );
    setup(
        &AgentTaskGateEnvironmentPolicy {
            admitted_component_id: Some("test-component".into()),
            ..policy.clone()
        },
        r#"test ! -e "$XDG_CACHE_HOME/marker""#,
    );
    let anonymous = AgentTaskGateEnvironmentPolicy {
        admitted_component_id: None,
        ..policy.clone()
    };
    setup(&anonymous, r#"touch "$XDG_CACHE_HOME/marker""#);
    setup(&anonymous, r#"test ! -e "$XDG_CACHE_HOME/marker""#);

    let gate = selected_gate_environment(&policy, None).expect("gate environment");
    let mut command = Command::new("/bin/sh");
    gate.apply(&mut command);
    assert!(command
        .args([
            "-ec",
            r#"test -d "$XDG_CACHE_HOME" && test ! -e "$XDG_CACHE_HOME/marker""#
        ])
        .status()
        .expect("run gate command")
        .success());

    let declared = tempfile::tempdir().expect("declared cache directory");
    let mut explicit = policy;
    explicit.variables.insert(
        "XDG_CACHE_HOME".into(),
        declared.path().display().to_string(),
    );
    setup(&explicit, r#"touch "$XDG_CACHE_HOME/explicit-marker""#);
    assert!(declared.path().join("explicit-marker").is_file());
    let gate = selected_gate_environment(&explicit, None).expect("explicit gate environment");
    let mut command = Command::new("/bin/sh");
    gate.apply(&mut command);
    assert!(command
        .args(["-ec", r#"test -f "$XDG_CACHE_HOME/explicit-marker""#])
        .status()
        .expect("run gate command with declared cache")
        .success());
}

#[test]
fn dependency_setup_environment_matches_the_gate_command_environment() {
    let _home = HomeGuard::new();
    let runtime_tmpdir = tempfile::tempdir().expect("runtime tmpdir");
    for mode in [
        AgentTaskGateEnvironmentMode::Inherit,
        AgentTaskGateEnvironmentMode::Replace,
    ] {
        let mut policy = AgentTaskGateEnvironmentPolicy {
            mode,
            ..AgentTaskGateEnvironmentPolicy::default()
        };
        policy
            .variables
            .insert("PATH".to_string(), "/gate-toolchain/bin".to_string());
        let selected = selected_gate_environment(&policy, Some(runtime_tmpdir.path()))
            .expect("gate environment");

        let setup = selected.hydration_environment();
        assert_eq!(setup.clear, mode == AgentTaskGateEnvironmentMode::Replace);
        assert_eq!(setup.set, selected.values);
        assert_eq!(
            setup.set.get("PATH").map(String::as_str),
            Some("/gate-toolchain/bin")
        );
        let sanitized: Vec<String> = selected
            .report
            .sanitized
            .iter()
            .map(|variable| variable.name.clone())
            .chain(
                COOK_SUPERVISOR_PRIVATE_ENV_VARS
                    .iter()
                    .map(|name| name.to_string()),
            )
            .chain([homeboy_core::paths::DAEMON_STATE_DIR_ENV.to_string()])
            .chain(std::env::vars_os().filter_map(|(name, _)| {
                let name = name.to_str()?;
                homeboy_core::runner_job_environment::is_runner_job_identity_env(name)
                    .then(|| name.to_string())
            }))
            .collect();
        assert_eq!(setup.remove, sanitized);
    }
}

#[test]
fn npm_missing_script_is_a_non_retryable_gate_declaration_failure() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::write(
        workspace.path().join("package.json"),
        r#"{"name":"fixture-package","scripts":{"test":"true"}}"#,
    )
    .expect("manifest");
    let gates = VerifyGateOptions {
        verify: vec!["npm run typecheck".to_string()],
        ..Default::default()
    };

    let error = gates
        .preflight_declarations(workspace.path())
        .expect_err("missing script is a declaration failure");

    assert_eq!(error.details["failure_classification"], "gate_declaration");
    assert_eq!(error.details["package"], "fixture-package");
    assert_eq!(error.details["missing_script"], "typecheck");
    assert!(error.details["remediation"]
        .as_str()
        .expect("remediation")
        .contains("scripts"));
}

#[cfg(unix)]
#[test]
fn isolated_gate_temp_supports_unix_sockets_with_or_without_invocation_scratch() {
    let _home = HomeGuard::new();
    let scratch = tempfile::tempdir_in("/var/tmp").expect("short disk root");
    let _env = EnvVarGuard::set(&[("HOMEBOY_RUNTIME_TMPDIR", scratch.path())]);
    let workspace = tempfile::tempdir().expect("workspace");
    let runtime = tempfile::tempdir_in("/tmp").expect("short runtime");
    let deep_runtime = runtime.path().join("deep".repeat(35));
    fs::create_dir(&deep_runtime).expect("deep runtime directory");
    let short_alias = runtime.path().join("short");
    let deep_alias = runtime.path().join("deep");
    std::os::unix::fs::symlink(runtime.path(), &short_alias).expect("short alias");
    std::os::unix::fs::symlink(&deep_runtime, &deep_alias).expect("deep alias");

    // Exercise the environment observed by a real gate, including tools that
    // resolve TMPDIR before binding an IPC socket (as opposed to using it verbatim).
    let command = r#"python3 -c '
import os, socket, stat
root = os.environ["TMPDIR"]
assert root == os.environ["TMP"] == os.environ["TEMP"]
assert os.path.isdir(root) and not os.path.islink(root)
for key in ["HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"]:
    path = os.environ[key]
    assert os.path.commonpath([root, path]) == root
    assert os.path.isdir(path) and not os.path.islink(path)
assert stat.S_IMODE(os.stat(root).st_mode) == 0o700
for parent in [root, os.path.realpath(root)]:
    path = os.path.join(parent, "tsx-1000", "123456789.sock")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(path)
    os.unlink(path)
print(root, end="")
'"#;
    let policy = AgentTaskGateEnvironmentPolicy::default();
    let mut scratch_paths = std::collections::BTreeSet::new();
    for runtime_tmpdir in [
        Some(short_alias.as_path()),
        Some(deep_alias.as_path()),
        None,
    ] {
        let report = run_gate_command_with_policy_and_runtime_tmpdir_and_environment(
            workspace.path(),
            1,
            command,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            runtime_tmpdir,
            &policy,
            &[],
        )
        .expect("gate report");
        assert_eq!(
            report.status,
            AgentTaskGateStatus::Succeeded,
            "{}",
            report.stderr
        );
        let gate_tmp = PathBuf::from(report.stdout);
        assert!(!gate_tmp.exists(), "gate scratch must be cleaned up");
        assert!(scratch_paths.insert(gate_tmp), "scratch must be unique");
    }
    assert!(!deep_runtime.join("tmp").exists());
}

/// Extra-Chill/homeboy#15393: a freshly created cache root must pass the
/// safety check whatever the umask. Run the suite under `umask 002` to
/// exercise the case that failed on the lab runner.
#[cfg(unix)]
#[test]
fn rust_cache_root_is_created_private_and_accepted() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("controller-state/gate-rust-cache");
    super::super::ensure_safe_rust_cache_root(&root).expect("fresh root is accepted");
    let mode = fs::metadata(&root).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    // Idempotent on the second call.
    super::super::ensure_safe_rust_cache_root(&root).expect("existing private root is accepted");
}

#[test]
fn unsafe_rust_cache_root_message_names_path_owner_mode_and_repair() {
    let message = super::super::unsafe_rust_cache_root_message(
        Path::new("/data/controller-state/gate-rust-cache"),
        0,
        0o40775,
        1000,
    );
    for expected in [
        "/data/controller-state/gate-rust-cache",
        "owned by uid 0",
        "mode 775",
        "expected uid 1000",
        "rm -rf",
    ] {
        assert!(
            message.contains(expected),
            "{expected} missing from: {message}"
        );
    }
}

/// Extra-Chill/homeboy#15447: the cache kept one ~2 GB identity per
/// lockfile forever. Eviction keeps the newest ones and the current one,
/// and never removes an identity whose hydration lock is held.
#[test]
fn rust_cache_eviction_keeps_recent_current_and_locked_identities() {
    use std::time::{Duration, SystemTime};
    let root = tempfile::tempdir().expect("cache root");
    let make = |name: &str, age_secs: u64| {
        let dir = root.path().join(name);
        fs::create_dir_all(dir.join("cargo")).expect("identity");
        let marker = dir.join("ready.json");
        fs::write(&marker, "{}").expect("ready marker");
        let mtime = SystemTime::now() - Duration::from_secs(age_secs);
        fs::OpenOptions::new()
            .write(true)
            .open(&marker)
            .and_then(|file| file.set_modified(mtime))
            .expect("set marker mtime");
    };
    make("current", 0);
    make("recent", 100);
    make("old", 200);
    make("older", 300);
    make("locked", 400);
    // Unhydrated: no marker, so it sorts oldest and is evicted.
    fs::create_dir_all(root.path().join("abandoned/cargo")).expect("abandoned");
    let held = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(root.path().join("locked/hydrate.lock"))
        .expect("lock file");
    assert!(held.try_lock_exclusive().expect("hold lock"));

    let mut removed = evict_stale_rust_cache_identities(root.path(), "current", 2).expect("evict");
    removed.sort();
    assert_eq!(
        removed,
        vec![
            "abandoned".to_string(),
            "old".to_string(),
            "older".to_string()
        ]
    );
    for kept in ["current", "recent", "locked"] {
        assert!(root.path().join(kept).is_dir(), "{kept} was removed");
    }
}

/// Regression for #15383: the admitted component's linked extensions and
/// their sibling shared assets are linked into the isolated HOME from the
/// executing host, without copying; other installed extensions are not.
#[cfg(unix)]
#[test]
fn linked_runner_extensions_are_exposed_under_isolated_home() {
    let host = tempfile::tempdir().expect("host extensions");
    let ext = host.path();
    std::fs::create_dir_all(ext.join("wordpress/vendor")).expect("wordpress");
    std::fs::write(ext.join("wordpress/wordpress.json"), "{}").expect("manifest");
    std::fs::create_dir_all(ext.join("rust")).expect("rust");
    std::fs::write(ext.join("rust/rust.json"), "{}").expect("rust manifest");
    std::fs::create_dir_all(ext.join("scripts/lib")).expect("shared scripts");
    std::fs::create_dir_all(ext.join("dependency-adapters")).expect("shared adapters");
    let home = tempfile::tempdir().expect("gate home");
    let destination = home.path().join(".config/homeboy/extensions");

    let ids = ["wordpress".to_string(), "missing".to_string()]
        .into_iter()
        .collect();
    let linked = link_runner_extensions(ext, &destination, &ids, &Default::default())
        .expect("link extensions");

    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].id, "wordpress");
    let wordpress = destination.join("wordpress");
    assert!(std::fs::symlink_metadata(&wordpress)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(
        wordpress.join("wordpress.json").is_file(),
        "linked tree is readable"
    );
    assert!(
        destination.join("scripts/lib").is_dir(),
        "shared assets are linked"
    );
    assert!(destination.join("dependency-adapters").is_dir());
    assert!(
        !destination.join("rust").exists(),
        "unrequested extensions stay hidden"
    );
    assert!(!destination.join("missing").exists());
}

#[cfg(unix)]
#[test]
fn explicit_extension_inputs_take_precedence_over_linked_extensions() {
    let host = tempfile::tempdir().expect("host extensions");
    std::fs::create_dir_all(host.path().join("wordpress")).expect("wordpress");
    std::fs::write(host.path().join("wordpress/wordpress.json"), "{}").expect("manifest");
    let home = tempfile::tempdir().expect("gate home");
    let destination = home.path().join(".config/homeboy/extensions");
    let ids = ["wordpress".to_string()].into_iter().collect();
    let skip = ["wordpress".to_string()].into_iter().collect();

    let linked =
        link_runner_extensions(host.path(), &destination, &ids, &skip).expect("link extensions");

    assert!(linked.is_empty());
    assert!(!destination.join("wordpress").exists());
}

/// Regression for #15824: declared test secrets survive `replace` mode
/// and HOME isolation; values never enter the report.
#[test]
fn declared_secret_env_is_carried_into_replaced_gate_environment() {
    let _home = HomeGuard::new();
    let root = tempfile::tempdir().expect("runtime root");
    let policy = AgentTaskGateEnvironmentPolicy {
        mode: AgentTaskGateEnvironmentMode::Replace,
        isolate_home: true,
        isolate_xdg: true,
        ..AgentTaskGateEnvironmentPolicy::default()
    };
    let mut selected =
        selected_gate_environment(&policy, Some(root.path())).expect("gate environment");
    let names = vec![
        "WP_CODEBOX_DB_PASSWORD".to_string(),
        "WP_CODEBOX_DB_HOST".to_string(),
        "UNSET_DECLARED_SECRET".to_string(),
    ];
    selected.carry_secret_env_names(&names, |name| match name {
        "WP_CODEBOX_DB_PASSWORD" => Some("s3cret".to_string()),
        "WP_CODEBOX_DB_HOST" => Some("127.0.0.1".to_string()),
        _ => None,
    });

    assert_eq!(
        selected
            .values
            .get("WP_CODEBOX_DB_PASSWORD")
            .map(String::as_str),
        Some("s3cret")
    );
    assert_eq!(
        selected
            .values
            .get("WP_CODEBOX_DB_HOST")
            .map(String::as_str),
        Some("127.0.0.1")
    );
    assert!(!selected.values.contains_key("UNSET_DECLARED_SECRET"));
    assert_eq!(
        selected.report.declared_secret_env,
        vec![
            "WP_CODEBOX_DB_PASSWORD".to_string(),
            "WP_CODEBOX_DB_HOST".to_string()
        ]
    );
    let report = serde_json::to_string(&selected.report).expect("report json");
    assert!(
        !report.contains("s3cret"),
        "secret values never enter the report"
    );
}

/// #20914: the isolated data root is too deep for a socket-safe temp owner, so
/// the gate is told which host root keeps its nested bulk temp on disk.
#[cfg(unix)]
#[test]
fn cook_test_delta_isolated_gate_names_the_host_runtime_temp_root() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let host = tempfile::Builder::new()
            .prefix("hb")
            .tempdir_in("/tmp")
            .expect("short host root");
        let _runtime =
            homeboy_core::test_support::EnvVarGuard::set("HOMEBOY_RUNTIME_TMPDIR", host.path());
        let selected = selected_gate_environment(
            &AgentTaskGateEnvironmentPolicy::default(),
            Some(host.path()),
        )
        .expect("gate environment");
        assert_eq!(
            selected
                .hydration_environment()
                .set
                .get(homeboy_core::engine::temp::HOST_RUNTIME_TMPDIR_ENV)
                .map(PathBuf::from),
            Some(host.path().to_path_buf())
        );
    });
}
