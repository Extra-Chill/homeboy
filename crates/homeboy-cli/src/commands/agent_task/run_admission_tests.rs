//! #20354: one Cook admission validation. The same input fed to preview, the
//! `cook --detach` submitting process and the detached child gets one verdict.

use super::preview_tests::{cook, declare_preview_fixture_capacity, linked_preview_workspace};
use super::*;
use crate::cli_runtime::CliRuntime;

/// How each submission path judged one Cook input.
#[derive(Debug, PartialEq)]
enum Verdict {
    Admitted,
    Rejected { code: String, message: String },
}

fn rejected(error: homeboy::core::Error) -> Verdict {
    Verdict::Rejected {
        code: error.code.as_str().to_string(),
        message: error.message,
    }
}

/// Run the real CLI entry and read its rejection from the `--output` envelope.
fn cli_verdict(home: &Path, label: &str, mode: Option<&str>, request: &[&str]) -> Verdict {
    let output = home.join(format!("{label}-{}.json", mode.unwrap_or("child")));
    let mut argv = vec![
        "homeboy",
        "--placement",
        "local",
        "--output",
        output.to_str().expect("UTF-8 output"),
    ];
    argv.extend(&request[1..3]);
    argv.extend(mode);
    argv.extend(request.iter().skip(3));
    let exit = CliRuntime::new().run_from_args(argv.into_iter().map(str::to_string).collect());
    let envelope: Value =
        serde_json::from_str(&std::fs::read_to_string(&output).expect("CLI result envelope"))
            .expect("CLI result JSON");
    assert_eq!(exit, std::process::ExitCode::from(2), "{envelope}");
    assert!(envelope.get("task_id").is_none(), "{envelope}");
    assert!(!envelope.to_string().contains("handoff/v1"), "{envelope}");
    Verdict::Rejected {
        code: envelope["diagnostics"]["code"]
            .as_str()
            .unwrap_or_else(|| panic!("error code: {envelope}"))
            .to_string(),
        message: envelope["diagnostics"]["message"]
            .as_str()
            .expect("error message")
            .to_string(),
    }
}

fn lifecycle_record_count() -> usize {
    let store = homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        .expect("lifecycle store");
    homeboy::agents::agent_task_lifecycle::list_records_in_store(&store)
        .expect("lifecycle records")
        .len()
}

/// Judge one request through preview, `--detach` submission and the detached
/// child. A rejection runs every path through the real CLI entry; an admitted
/// Cook is checked through the admission each path calls, without launching.
fn verdicts(home: &Path, label: &str, request: &[&str], expect_admitted: bool) -> Vec<Verdict> {
    let with = |mode: &str| {
        let mut argv = request.to_vec();
        argv.insert(3, mode);
        cook(&argv)
    };
    let preview = match preview_cook(with("--preview"), None) {
        Ok(_) => Verdict::Admitted,
        Err(error) => rejected(error),
    };
    let admission = |args: AgentTaskCookArgs| match validate_cook_admission(&mut args.clone(), None)
    {
        Ok(_) => Verdict::Admitted,
        Err(error) => rejected(error),
    };
    let mut verdicts = vec![
        preview,
        admission(with("--detach")),
        admission(cook(request)),
    ];
    if !expect_admitted {
        verdicts.extend([
            cli_verdict(home, label, Some("--preview"), request),
            cli_verdict(home, label, Some("--detach"), request),
            cli_verdict(home, label, None, request),
        ]);
        assert_eq!(lifecycle_record_count(), 0, "{label}: no lifecycle record");
    }
    verdicts
}

fn assert_one_verdict(label: &str, verdicts: Vec<Verdict>, expected: impl Fn(&Verdict) -> bool) {
    assert!(expected(&verdicts[0]), "{label}: {verdicts:?}");
    assert!(
        verdicts.iter().all(|verdict| verdict == &verdicts[0]),
        "{label}: every path must agree: {verdicts:?}"
    );
}

#[test]
fn cook_admission_verdict_is_shared_by_preview_detach_and_child() {
    // The CLI entry installs process-global runtime state, so this body runs
    // in its own test process instead of leaking it into unrelated tests.
    const CHILD: &str = "HOMEBOY_COOK_ADMISSION_PARITY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = homeboy::core::test_support::harness_test_name(
            module_path!(),
            "cook_admission_verdict_is_shared_by_preview_detach_and_child",
        );
        let output = homeboy::core::test_support::run_child_test(
            std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args(["--exact", &name])
                .env(CHILD, "1"),
            &name,
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    std::thread::Builder::new()
        .name("cook-admission-parity".to_string())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            crate::test_support::with_isolated_home(|home| {
                let home = home.path();

                // (a) #20337: the destination's default remote is not the
                // selected repository's identity.
                let (conflict_repository, conflict_workspace) = linked_preview_workspace();
                let _conflict_capacity = declare_preview_fixture_capacity(conflict_repository.path());
                let conflict_primary = conflict_repository.path().join("primary");
                crate::test_support::run_git_command(
                    &conflict_primary,
                    &["remote", "add", "origin", "https://github.com/example/fork.git"],
                );
                crate::test_support::run_git_command(
                    &conflict_primary,
                    &["remote", "add", "upstream", "https://github.com/example/upstream.git"],
                );
                homeboy::core::component::write_standalone_component_config(
                    &homeboy::core::component::Component {
                        id: "conflict-repo".into(),
                        local_path: conflict_repository.path().join("primary").display().to_string(),
                        remote_url: Some("https://github.com/example/upstream.git".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
                let conflict = conflict_workspace.to_str().unwrap();
                let conflict_verdicts = verdicts(
                    home,
                    "destination-conflict",
                    &[
                        "homeboy", "agent-task", "cook", "--backend", "fixture", "--repo",
                        "conflict-repo", "--base", "main", "--prompt", "implement",
                        "--to-worktree", conflict, "--verify", "true",
                    ],
                    false,
                );
                assert_one_verdict("destination conflict", conflict_verdicts, |verdict| {
                    matches!(verdict, Verdict::Rejected { message, .. }
                        if message.contains("Cook destination does not match the selected repository identity"))
                });

                // A single-component checkout whose package matches the
                // WordPress extension's test markers.
                let (repository, workspace) = linked_preview_workspace();
                let _capacity = declare_preview_fixture_capacity(repository.path());
                let plugin = "projects/plugins/fixture";
                std::fs::create_dir_all(workspace.join(plugin)).unwrap();
                std::fs::write(
                    workspace.join(plugin).join("composer.json"),
                    r#"{"type":"wordpress-plugin"}"#,
                )
                .unwrap();
                std::fs::write(workspace.join(plugin).join("plugin.php"), "<?php\n").unwrap();
                crate::test_support::run_git_command(&workspace, &["add", plugin]);
                crate::test_support::run_git_command(
                    &workspace,
                    &[
                        "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
                        "commit", "-m", "plugin change",
                    ],
                );
                homeboy::core::component::write_standalone_component_config(
                    &homeboy::core::component::Component {
                        id: "parity-repo".into(),
                        local_path: repository.path().join("primary").display().to_string(),
                        ..Default::default()
                    },
                )
                .unwrap();
                let extension = homeboy::core::paths::extension("wordpress").unwrap();
                std::fs::create_dir_all(&extension).unwrap();
                let bundled: Value = serde_json::from_str(include_str!(
                    "../../../../../extensions/wordpress/wordpress.json"
                ))
                .unwrap();
                let manifest = extension.join("wordpress.json");
                let mut fixture = serde_json::json!({
                    "name": "WordPress fixture", "version": "1.0.0", "provides": bundled["provides"],
                });
                std::fs::write(&manifest, fixture.to_string()).unwrap();
                let workspace = workspace.to_str().unwrap();
                let gateless = [
                    "homeboy", "agent-task", "cook", "--backend", "fixture", "--repo",
                    "parity-repo", "--base", "main", "--prompt", "implement", "--to-worktree",
                    workspace,
                ];

                // (b) #20293: no deterministic gate and none to infer.
                assert_one_verdict(
                    "no gate",
                    verdicts(home, "no-gate", &gateless, false),
                    |verdict| {
                        matches!(verdict, Verdict::Rejected { message, .. }
                            if message.contains("requires at least one deterministic --verify"))
                    },
                );

                // (c) #19980: no --verify, but the extension can test the
                // package, so every path admits the Cook.
                fixture["test"] = serde_json::json!({"extension_script": "test.sh"});
                std::fs::write(&manifest, fixture.to_string()).unwrap();
                std::fs::write(extension.join("test.sh"), "#!/bin/sh\nexit 0\n").unwrap();
                assert_one_verdict(
                    "inferred gate",
                    verdicts(home, "inferred-gate", &gateless, true),
                    |verdict| verdict == &Verdict::Admitted,
                );

                // (d) A valid Cook with a declared gate.
                let mut declared = gateless.to_vec();
                declared.extend(["--verify", "true"]);
                assert_one_verdict(
                    "declared gate",
                    verdicts(home, "declared-gate", &declared, true),
                    |verdict| verdict == &Verdict::Admitted,
                );

                // (e) #20441: no destination input. `--detach` refuses it
                // synchronously, naming the argument, instead of returning a
                // task ID; `--head` supplies the destination.
                let undestined = [
                    "homeboy", "agent-task", "cook", "--backend", "fixture", "--repo",
                    "parity-repo", "--base", "main", "--prompt", "implement", "--verify", "true",
                ];
                assert_one_verdict(
                    "no destination",
                    verdicts(home, "no-destination", &undestined, false),
                    |verdict| {
                        matches!(verdict, Verdict::Rejected { code, message }
                            if code == "validation.missing_argument"
                                && message == "Missing required argument: --task-url <url> or --head <branch> is required when --to-worktree is omitted")
                    },
                );
                let mut headed = undestined.to_vec();
                headed.extend(["--head", "some/branch"]);
                assert_one_verdict(
                    "head destination",
                    verdicts(home, "head-destination", &headed, true),
                    |verdict| verdict == &Verdict::Admitted,
                );
                assert_eq!(lifecycle_record_count(), 0);
            });
        })
        .expect("spawn Cook admission parity test")
        .join()
        .expect("Cook admission parity test");
}
