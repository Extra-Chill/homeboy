use super::*;

#[test]
fn bench_preset_plans_and_runs_with_expanded_settings() {
    #[derive(Parser)]
    struct Invocation {
        #[command(flatten)]
        bench: BenchArgs,
    }

    with_isolated_home(|home| {
        let component = TempDir::new().expect("component checkout");
        write_bench_extension(home);
        let _suffix =
            homeboy_core::test_support::EnvVarGuard::set("FIXTURE_PRESET_SUFFIX", "fixtures");
        let fixture_path = component.path().join("fixtures");
        let rig_dir = home.path().join(".config/homeboy/rigs");
        fs::create_dir_all(&rig_dir).expect("rig registry");
        let marker = component.path().join("prepared");
        fs::write(
            rig_dir.join("fixture.json"),
            serde_json::json!({
                "components": {"fixture": {
                    "path": component.path(),
                    "extensions": {"fixture-bench": {"settings": {
                        "bench_env": {"BENCH_ENV_PROJECTION": "default", "BENCH_ENV_DEFAULT_ONLY": "kept"}
                    }}}
                }},
                "bench": {"default_component": "fixture", "accepted_settings": ["bench_env", "fixture_path"]},
                "bench_setting_presets": {"smoke": {
                    "bench_env.BENCH_ENV_PROJECTION": "preset",
                    "fixture_path": "${components.fixture.path}/${env.FIXTURE_PRESET_SUFFIX}"
                }},
                "pipeline": {"bench_prepare": [{
                    "kind": "command", "label": "record fixture path",
                    "command": "printf '%s' \"$HOMEBOY_SETTINGS_FIXTURE_PATH\" > '${components.fixture.path}/prepared'"
                }]}
            }).to_string(),
        ).expect("rig config");

        let argv = [
            "bench",
            "--rig",
            "fixture",
            "--preset",
            "smoke",
            "--setting",
            "bench_env.BENCH_ENV_PROJECTION=present",
            "--iterations",
            "1",
        ];
        let plan =
            Invocation::try_parse_from(argv.into_iter().chain(["--dry-run"])).expect("plan CLI");
        let (plan, exit) = run(plan.bench).expect("preset plan");
        assert_eq!(exit, 0);
        let plan = serde_json::to_value(plan).expect("serialize plan");
        assert_eq!(plan["variant"], "plan");
        let settings = &plan["payload"]["rigs"][0]["settings"];
        assert_eq!(settings["bench_env"]["BENCH_ENV_PROJECTION"], "present");
        // The plan is the effective map, so component defaults appear too.
        assert_eq!(settings["bench_env"]["BENCH_ENV_DEFAULT_ONLY"], "kept");
        assert_eq!(settings["fixture_path"], fixture_path.to_str().unwrap());
        assert_eq!(plan["payload"]["rigs"][0]["component_id"], "fixture");

        // `--setting a.b=x` builds the same shape with or without `--preset`.
        let without_preset = [
            "bench",
            "--rig",
            "fixture",
            "--setting",
            "bench_env.BENCH_ENV_PROJECTION=present",
            "--dry-run",
        ];
        let (plain, _) = run(Invocation::try_parse_from(without_preset)
            .expect("plain plan CLI")
            .bench)
        .expect("plain plan");
        let plain = serde_json::to_value(plain).expect("serialize plain plan");
        let plain_settings = &plain["payload"]["rigs"][0]["settings"];
        assert_eq!(plain_settings["bench_env"], settings["bench_env"]);
        assert!(plain_settings
            .get("bench_env.BENCH_ENV_PROJECTION")
            .is_none());
        assert!(settings.get("bench_env.BENCH_ENV_PROJECTION").is_none());
        assert!(plain_settings.get("fixture_path").is_none());
        assert!(!marker.exists(), "dry-run must not prepare the rig");

        let (output, exit) =
            run(Invocation::try_parse_from(argv).expect("run CLI").bench).expect("preset bench");
        assert_eq!(exit, 0);
        let BenchOutput::Single(output) = output else {
            panic!("expected bench result")
        };
        assert_eq!(
            output.results.unwrap().scenarios[0]
                .metrics
                .get("bench_env_projected"),
            Some(1.0)
        );
        assert_eq!(
            fs::read_to_string(marker).unwrap(),
            fixture_path.to_str().unwrap()
        );

        let unknown = Invocation::try_parse_from(["bench", "--rig", "fixture", "--preset", "bad"])
            .expect("unknown name is checked after parsing");
        let Err(error) = run(unknown.bench) else {
            panic!("unknown preset must fail")
        };
        assert!(error.message.contains("available presets: smoke"));
        assert!(Invocation::try_parse_from(["bench", "--preset", "smoke"]).is_err());
    });
}

#[test]
fn local_rig_workloads_receive_dotted_and_typed_bench_env_settings() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component = tempfile::TempDir::new().expect("component");
        install_rig_package(home, "env-projection-rig", "studio", component.path());

        for setting_args in [
            SettingArgs {
                setting: vec![(
                    "bench_env.BENCH_ENV_PROJECTION".to_string(),
                    "present".to_string(),
                )],
                ..Default::default()
            },
            SettingArgs {
                setting_json: vec![(
                    "bench_env".to_string(),
                    serde_json::json!({ "BENCH_ENV_PROJECTION": "present" }),
                )],
                ..Default::default()
            },
        ] {
            let mut args = run_args(None, vec!["env-projection-rig".to_string()], Vec::new());
            args.run.setting_args = setting_args;
            let (output, exit_code) = run(args).expect("local rig bench should run");

            assert_eq!(exit_code, 0);
            let BenchOutput::Single(output) = output else {
                panic!("expected single bench output");
            };
            assert_eq!(
                output.results.expect("results").scenarios[0]
                    .metrics
                    .get("bench_env_projected"),
                Some(1.0),
            );
        }
    });
}

#[test]
fn single_rig_run_records_installed_rig_package_evidence_in_metadata() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        let package_root = install_rig_package(home, "studio-bfb", "studio", component_dir.path());

        let (output, exit_code) = run(run_args(None, vec!["studio-bfb".to_string()], Vec::new()))
            .expect("rig bench should run");

        assert_eq!(exit_code, 0);
        match output {
            BenchOutput::Single(result) => {
                let package_root = package_root.to_string_lossy().to_string();
                let metadata = result
                    .results
                    .expect("bench results")
                    .run_metadata
                    .expect("run metadata");
                let evidence = metadata.rig_package.expect("rig package evidence");
                assert_eq!(evidence.package_root, package_root);
                assert_eq!(evidence.rig_id, "studio-bfb");
                assert_eq!(evidence.source_root.as_deref(), Some(package_root.as_str()));
            }
            _ => panic!("expected single output"),
        }
    });
}

#[test]
fn local_git_rig_package_evidence_records_source_identity() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        let (_package_root, revision) =
            install_git_rig_package(home, "studio-bfb", "studio", component_dir.path());

        let (output, exit_code) = run(run_args(None, vec!["studio-bfb".to_string()], Vec::new()))
            .expect("rig bench should run");

        assert_eq!(exit_code, 0);
        match output {
            BenchOutput::Single(result) => {
                let metadata = result
                    .results
                    .expect("bench results")
                    .run_metadata
                    .expect("run metadata");
                let evidence = metadata.rig_package.expect("rig package evidence");
                assert_eq!(
                    evidence.installed_source_revision.as_deref(),
                    Some(revision.as_str())
                );
                assert_eq!(
                    evidence.current_source_revision.as_deref(),
                    Some(revision.as_str())
                );
                assert_eq!(evidence.source_ref.as_deref(), Some("main"));
                assert!(evidence.source_dirty);
                assert!(evidence.freshness_verified);
            }
            _ => panic!("expected single output"),
        }
    });
}

#[test]
fn run_selects_requested_scenarios_in_order() {
    let cases: &[&[&str]] = &[&["slow"], &["in-tree", "slow"]];
    for selected in cases {
        with_isolated_home(|home| {
            write_bench_extension(home);
            let component_dir = tempfile::TempDir::new().expect("component dir");
            write_registered_component(home, "studio", component_dir.path());

            let (output, exit_code) = run(run_args(
                Some("studio"),
                Vec::new(),
                selected.iter().map(|id| id.to_string()).collect(),
            ))
            .expect("selected bench should run");

            assert_eq!(exit_code, 0);
            let BenchOutput::Single(result) = output else {
                panic!("expected single output");
            };
            let scenario_ids: Vec<String> = result
                .results
                .expect("results")
                .scenarios
                .into_iter()
                .map(|scenario| scenario.id)
                .collect();
            assert_eq!(scenario_ids, *selected);
        });
    }
}

#[test]
fn only_visual_scenario_emits_a_non_empty_comparison_directory() {
    for (scenario_id, expects_dir) in [("visual", true), ("slow", false)] {
        with_isolated_home(|home| {
            write_bench_extension(home);
            let component_dir = tempfile::TempDir::new().expect("component dir");
            write_registered_component(home, "studio", component_dir.path());

            let (output, exit_code) = run(run_args(
                Some("studio"),
                Vec::new(),
                vec![scenario_id.to_string()],
            ))
            .expect("selected bench should run");

            assert_eq!(exit_code, 0);
            let BenchOutput::Single(result) = output else {
                panic!("expected single output");
            };
            let mut results = result.results.expect("results");
            let scenario = results.scenarios.remove(0);
            match scenario.artifacts.get("visual_comparison_dir") {
                Some(artifact) => {
                    assert!(expects_dir, "{scenario_id} must omit the optional artifact");
                    let path = artifact
                        .path
                        .as_deref()
                        .expect("visual comparison directory path");
                    assert!(!path.trim().is_empty());
                    assert!(std::path::Path::new(path).is_dir());
                }
                None => assert!(!expects_dir, "{scenario_id} must emit the artifact"),
            }
        });
    }
}

#[test]
fn selected_scenario_workload_failure_preserves_runner_error() {
    with_isolated_home(|home| {
        write_failing_bench_extension(home);
        let component_dir = tempfile::Builder::new()
            .prefix("static-site-importer@fix-491-")
            .tempdir()
            .expect("component dir");
        write_registered_component(home, "studio", component_dir.path());

        let (output, exit_code) = run(run_args(
            Some("studio"),
            Vec::new(),
            vec!["studio-agent-site-build".to_string()],
        ))
        .expect("runner failure should return structured bench output");

        assert_eq!(exit_code, 7);
        match output {
            BenchOutput::Single(result) => {
                assert_eq!(result.status, "failed");
                assert_eq!(result.exit_code, 7);
                assert_eq!(result.results.expect("partial results").scenarios.len(), 0);
                let failure = result.failure.expect("runner failure metadata");
                assert_eq!(
                    failure.scenario_id.as_deref(),
                    Some("studio-agent-site-build")
                );
                for expected in [
                    "WORKLOAD_ERROR",
                    "phase `warmup`",
                    "artifact key `visual_comparison_dir`",
                    "Omit optional artifacts",
                ] {
                    assert!(failure.stderr_tail.contains(expected), "missing {expected}");
                }
            }
            _ => panic!("expected single output"),
        }
    });
}

#[test]
fn runtime_failure_surfaces_envelope_error_chain_and_envelope_artifact() {
    with_isolated_home(|home| {
        write_failing_envelope_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        write_registered_component(home, "studio", component_dir.path());

        let (output, exit_code) = run(run_args(Some("studio"), Vec::new(), Vec::new()))
            .expect("runtime failure should return structured bench output");

        assert_eq!(exit_code, 1);
        let BenchOutput::Single(result) = output else {
            panic!("expected single output");
        };
        let failure = result.failure.expect("runner failure metadata");
        let chain = failure
            .error_chain
            .expect("error chain from output envelope");
        assert_eq!(
            chain.message,
            "Runtime creation failed before recipe workflow execution."
        );
        assert_eq!(chain.code.as_deref(), Some("recipe-runtime-create-failed"));
        assert_eq!(chain.causes.len(), 1);
        assert_eq!(chain.causes[0].name.as_deref(), Some("SyntaxError"));
        assert_eq!(chain.causes[0].message, "Unexpected identifier 'source'");
        assert!(chain.causes[0]
            .stack_head
            .as_deref()
            .is_some_and(|stack| stack.contains("compileSourceTextModule")));

        let run_id = result.persisted_run.expect("persisted run").run_id;
        let artifacts = homeboy::core::observation::ObservationStore::open_initialized()
            .expect("store")
            .list_artifacts(&run_id)
            .expect("artifacts");
        let envelope = artifacts
            .iter()
            .find(|artifact| artifact.kind == "bench_output_envelope")
            .expect("listed output envelope artifact");
        let persisted: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&envelope.path).expect("read envelope"))
                .expect("parse envelope");
        assert_eq!(persisted["error"]["cause"]["name"], "SyntaxError");
    });
}

#[test]
fn unknown_scenario_reports_discovered_ids() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        write_registered_component(home, "studio", component_dir.path());

        let err = match run(run_args(
            Some("studio"),
            Vec::new(),
            vec!["missing".to_string()],
        )) {
            Ok(_) => panic!("unknown scenario should fail"),
            Err(err) => err,
        };
        let message = err.to_string();

        assert!(message.contains("missing"), "got: {}", message);
        assert!(message.contains("in-tree"), "got: {}", message);
        assert!(message.contains("slow"), "got: {}", message);
    });
}

#[test]
fn rig_bench_component_expands_extension_settings() {
    let monorepo = tempfile::TempDir::new().expect("monorepo dir");
    let plugin_path = monorepo.path().join("plugins").join("woocommerce");
    fs::create_dir_all(&plugin_path).expect("create plugin path");

    let spec: RigSpec = serde_json::from_value(serde_json::json!({
        "id": "example-performance",
        "components": {
            "example": {
                "path": plugin_path.to_string_lossy(),
                "extensions": {
                    "example-extension": {
                        "source_root": "${components.example.path}/../..",
                        "source_subpath": "plugins/example",
                        "file_mounts": [
                            { "source": "${components.example.path}/example.php" }
                        ]
                    }
                }
            }
        }
    }))
    .expect("parse rig spec");

    let component = homeboy::rig::resolve_workload_component(&spec, "example")
        .expect("resolve rig bench component");
    let extension = component
        .extensions
        .as_ref()
        .and_then(|extensions| extensions.get("example-extension"))
        .expect("example extension settings");

    assert_eq!(
        extension.settings.get("source_root"),
        Some(&serde_json::Value::String(
            plugin_path.join("../..").to_string_lossy().into_owned()
        ))
    );
    let expected_mount_source = plugin_path
        .join("example.php")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        extension
            .settings
            .get("file_mounts")
            .and_then(|value| value.as_array())
            .and_then(|items| items.first())
            .and_then(|item| item.get("source"))
            .and_then(|value| value.as_str()),
        Some(expected_mount_source.as_str())
    );
}

#[test]
fn run_prefers_rig_workloads_over_component_bench_script() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        write_rig_with_component_script(home, "studio-bfb", "studio", component_dir.path());

        let (output, exit_code) = run(run_args(None, vec!["studio-bfb".to_string()], Vec::new()))
            .expect("rig bench should use rig workloads");

        assert_eq!(exit_code, 0);
        match output {
            BenchOutput::Single(result) => {
                let scenarios = result.results.expect("results").scenarios;
                assert_eq!(scenarios.len(), 1);
                assert_eq!(scenarios[0].id, "rig-extra");
            }
            _ => panic!("expected single output"),
        }
    });
}

#[test]
fn run_profile_selects_rig_profile_scenarios() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        write_rig_with_profiles(
            home,
            "studio-bfb",
            "studio",
            component_dir.path(),
            r#"{ "substrate": ["rig-extra"] }"#,
        );

        let (output, exit_code) = run(run_args_with_profile(
            None,
            vec!["studio-bfb".to_string()],
            "substrate",
        ))
        .expect("profile bench should run");

        assert_eq!(exit_code, 0);
        match output {
            BenchOutput::Single(result) => {
                let scenarios = result.results.expect("results").scenarios;
                assert_eq!(scenarios.len(), 1);
                assert_eq!(scenarios[0].id, "rig-extra");
            }
            _ => panic!("expected single output"),
        }
    });
}

#[test]
fn single_rig_runs_preserve_run_level_summaries_after_selection() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        write_rig(home, "rig-a", "studio", component_dir.path());
        let mut args = run_args(
            None,
            vec!["rig-a".to_string()],
            vec!["rig-slow".to_string()],
        );
        args.run.runs = 3;

        let (output, exit_code) =
            run(args).expect("single-rig selected bench should run multiple runs");

        assert_eq!(exit_code, 0);
        match output {
            BenchOutput::Single(result) => {
                let scenarios = result.results.expect("results").scenarios;
                assert_eq!(scenarios.len(), 1);
                assert_eq!(scenarios[0].id, "rig-slow");
                let runs = scenarios[0].runs.as_ref().expect("per-run metrics");
                assert_eq!(runs.len(), 3);
                assert!(scenarios[0].runs_summary.as_ref().is_some_and(|summary| {
                    summary.get("p95_ms").is_some_and(|metric| metric.n == 3)
                }));
            }
            _ => panic!("expected single output"),
        }
    });
}

#[test]
fn unknown_profile_lists_available_profiles() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        write_rig_with_profiles(
            home,
            "studio-bfb",
            "studio",
            component_dir.path(),
            r#"{ "substrate": ["rig-extra"], "smoke": ["rig-slow"] }"#,
        );

        let err = match run(run_args_with_profile(
            None,
            vec!["studio-bfb".to_string()],
            "agentic",
        )) {
            Ok(_) => panic!("unknown profile should fail"),
            Err(err) => err,
        };
        let message = err.to_string();

        assert!(message.contains("agentic"), "got: {}", message);
        assert!(message.contains("substrate"), "got: {}", message);
        assert!(message.contains("smoke"), "got: {}", message);
    });
}

#[test]
fn profile_with_unknown_scenario_lists_discovered_scenarios() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let component_dir = tempfile::TempDir::new().expect("component dir");
        write_rig_with_profiles(
            home,
            "studio-bfb",
            "studio",
            component_dir.path(),
            r#"{ "broken": ["missing-scenario"] }"#,
        );

        let err = match run(run_args_with_profile(
            None,
            vec!["studio-bfb".to_string()],
            "broken",
        )) {
            Ok(_) => panic!("unknown scenario in profile should fail"),
            Err(err) => err,
        };
        let message = err.to_string();

        assert!(message.contains("missing-scenario"), "got: {}", message);
        assert!(message.contains("rig-extra"), "got: {}", message);
        assert!(message.contains("rig-slow"), "got: {}", message);
    });
}

/// The extension child resolves `node` in the caller's PATH order, and
/// bench provenance records which `node` that was.
#[cfg(unix)]
#[test]
fn extension_child_resolves_node_in_caller_path_order_and_records_it() {
    with_isolated_home(|home| {
        write_bench_extension(home);
        let script = home
            .path()
            .join(".config/homeboy/extensions/fixture-bench/bench-runner.sh");
        homeboy_test_support::write_executable(
            &script,
            r#"#!/bin/sh
resolved="$(node)"
cat > "$HOMEBOY_BENCH_RESULTS_FILE" <<JSON
{
  "component_id": "$HOMEBOY_COMPONENT_ID",
  "iterations": 1,
  "scenarios": [
    { "id": "node-$resolved", "iterations": 1, "metrics": { "p95_ms": 1.0 } }
  ]
}
JSON
"#,
            0o755,
        )
        .expect("write bench script");

        let write_node = |dir: &std::path::Path, label: &str| {
            fs::create_dir_all(dir).expect("node dir");
            let node = dir.join("node");
            homeboy_test_support::write_executable(
                &node,
                &format!(
                    "#!/bin/sh\nif [ \"$1\" = --version ]; then echo v0.0.0-{label}; else echo {label}; fi\n"
                ),
                0o755,
            )
            .expect("write fake node");
            node
        };
        let tools = tempfile::TempDir::new().expect("tools");
        let first = write_node(&tools.path().join("first"), "first");
        write_node(&tools.path().join("second"), "second");
        // A Homeboy-discovered tool dir must not shadow the caller's PATH.
        write_node(&home.path().join(".local/bin"), "discovered");
        let caller_path = std::env::join_paths(
            [tools.path().join("first"), tools.path().join("second")]
                .into_iter()
                .chain(std::env::split_paths(
                    &std::env::var_os("PATH").unwrap_or_default(),
                )),
        )
        .expect("caller PATH");
        let _path = homeboy_core::test_support::EnvVarGuard::set("PATH", &caller_path);

        let component_dir = tempfile::TempDir::new().expect("component dir");
        write_registered_component(home, "studio", component_dir.path());

        let (output, exit_code) =
            run(run_args(Some("studio"), Vec::new(), Vec::new())).expect("bench should run");

        assert_eq!(exit_code, 0);
        let BenchOutput::Single(result) = output else {
            panic!("expected single output");
        };
        let results = result.results.expect("results");
        assert_eq!(results.scenarios[0].id, "node-first");
        let node = results
            .run_metadata
            .expect("run metadata")
            .runner
            .expect("runner metadata")
            .node
            .expect("node provenance");
        assert_eq!(node.path, first.to_string_lossy());
        assert_eq!(node.version.as_deref(), Some("v0.0.0-first"));
    });
}
