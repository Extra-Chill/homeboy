use super::*;

const WP_NAMES: [&str; 4] = [
    "WP_CODEBOX_DB_HOST",
    "WP_CODEBOX_DB_PASSWORD",
    "WP_CODEBOX_DB_PORT",
    "WP_CODEBOX_DB_USER",
];

/// A monorepo root without test secrets, plus `plugins/events` whose test
/// extension declares the WP_CODEBOX_DB_* names.
fn monorepo_fixture(home: &Path) -> tempfile::TempDir {
    let extension = home.join(".config/homeboy/extensions/secret-wp-fixture");
    std::fs::create_dir_all(&extension).unwrap();
    std::fs::write(
        extension.join("secret-wp-fixture.json"),
        serde_json::json!({
            "name": "Secret WP fixture",
            "version": "1.0.0",
            "test": {
                "extension_script": "test.sh",
                "secret_env": WP_NAMES.iter().map(|name| (*name, *name)).collect::<std::collections::BTreeMap<_, _>>(),
            }
        })
        .to_string(),
    )
    .unwrap();
    homeboy_test_support::write_executable(extension.join("test.sh"), "#!/bin/sh\nexit 0\n", 0o755)
        .unwrap();

    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("homeboy.json"),
        r#"{"id":"mono-root-19187"}"#,
    )
    .unwrap();
    let events = root.path().join("plugins/mono-events-19187");
    std::fs::create_dir_all(&events).unwrap();
    std::fs::write(
        events.join("homeboy.json"),
        r#"{"id":"mono-events-19187","extensions":{"secret-wp-fixture":{}}}"#,
    )
    .unwrap();
    root
}

fn expected() -> Vec<String> {
    WP_NAMES.iter().map(|name| name.to_string()).collect()
}

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
}

#[test]
fn gate_declares_secrets_for_the_component_its_test_command_targets() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let root = monorepo_fixture(home.path());
        let admitted =
            crate::agent_task_gate::resolve_gate_component(&Default::default(), root.path());
        assert!(
            gate_test_secret_env_names(admitted.as_ref(), root.path(), []).is_empty(),
            "the admitted root declares no test secrets"
        );
        for argv in [
            args(&["homeboy", "review", "test", "mono-events-19187"]),
            crate::agent_task_gate::legacy_gate_argv(
                "homeboy --placement local test mono-events-19187 --skip-lint",
            ),
            crate::agent_task_gate::legacy_gate_argv(
                "( cd plugins/mono-events-19187 && homeboy review test )",
            ),
        ] {
            assert_eq!(
                gate_test_secret_env_names(admitted.as_ref(), root.path(), [argv.as_slice()]),
                expected(),
                "{argv:?}"
            );
        }
    });
}

#[test]
fn non_test_and_out_of_tree_commands_request_no_names() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let root = monorepo_fixture(home.path());
        let admitted =
            crate::agent_task_gate::resolve_gate_component(&Default::default(), root.path());
        for script in [
            "( cd plugins/mono-events-19187 && homeboy lint )",
            "( cd plugins/mono-events-19187 ) && homeboy review test",
            "cd ../.. && homeboy review test",
            "echo homeboy review test mono-events-19187",
        ] {
            let shell = crate::agent_task_gate::legacy_gate_argv(script);
            assert!(
                gate_test_secret_env_names(admitted.as_ref(), root.path(), [shell.as_slice()])
                    .is_empty(),
                "{script}"
            );
        }
    });
}

#[test]
fn shell_targets_follow_cd_and_subshell_scope() {
    let cwd = Path::new("/work");
    let targets = gate_review_targets(
        cwd,
        &crate::agent_task_gate::legacy_gate_argv(
            "cargo build && ( cd 'plugins/a' && FOO=1 homeboy review test ) ; homeboy test b; homeboy review test --path plugins/c",
        ),
        false,
    );
    assert_eq!(
        targets,
        vec![
            GateReviewTarget::Directory(PathBuf::from("/work/plugins/a")),
            GateReviewTarget::Id("b".to_string()),
            GateReviewTarget::Directory(PathBuf::from("/work/plugins/c")),
        ]
    );
}

/// #19774: Lab dependency hydration installs only what the declared verify
/// gates need. A subproject Composer gate does not trigger the monorepo's root
/// `pnpm install`; a root gate (no path signal) keeps every install.
#[test]
fn hydration_scope_follows_verify_gate_directories() {
    use homeboy_core::deps::{
        select_dependency_install_steps_for_scopes, DependencyInstallInvocation,
        DependencyInstallPlanStep,
    };
    let step = |provider: &str, root: &str| DependencyInstallPlanStep {
        adapter_id: None,
        provider_id: provider.to_string(),
        invocation: DependencyInstallInvocation::Argv {
            argv: vec![provider.to_string(), "install".to_string()],
        },
        workspace_relative_root: root.to_string(),
        outputs: Vec::new(),
        cache_key_files: Vec::new(),
        download_cache_env: None,
        after_restore: None,
    };
    let plan = vec![
        step("pnpm", ""),
        step("composer", ""),
        step("composer", "projects/plugins/wpcomsh"),
    ];
    let root = Path::new("/workspace/jetpack");
    for (gates, expected) in [
        (
            vec!["cd projects/plugins/wpcomsh && composer install && vendor/bin/phpunit"],
            vec![("composer", ""), ("composer", "projects/plugins/wpcomsh")],
        ),
        (
            vec!["composer --working-dir=projects/plugins/wpcomsh install && composer --working-dir projects/plugins/wpcomsh test"],
            vec![("composer", ""), ("composer", "projects/plugins/wpcomsh")],
        ),
        (
            vec!["( cd projects/plugins/wpcomsh && vendor/bin/phpunit )"],
            vec![("composer", "projects/plugins/wpcomsh")],
        ),
        (
            vec!["cd projects/js-packages/forms && pnpm test"],
            vec![("pnpm", "")],
        ),
        (
            vec!["pnpm install --frozen-lockfile && pnpm test"],
            vec![
                ("pnpm", ""),
                ("composer", ""),
                ("composer", "projects/plugins/wpcomsh"),
            ],
        ),
        (
            vec!["cd projects/plugins/wpcomsh && composer test", "pnpm lint"],
            vec![
                ("pnpm", ""),
                ("composer", ""),
                ("composer", "projects/plugins/wpcomsh"),
            ],
        ),
        (
            vec!["cd \"$PLUGIN\" && composer test"],
            vec![
                ("pnpm", ""),
                ("composer", ""),
                ("composer", "projects/plugins/wpcomsh"),
            ],
        ),
    ] {
        let gates = crate::agent_task_gate::VerifyGateOptions {
            verify: gates.iter().map(|gate| gate.to_string()).collect(),
            ..Default::default()
        };
        let selected = select_dependency_install_steps_for_scopes(
            plan.clone(),
            gates.dependency_scopes(root).as_deref(),
        );
        assert_eq!(
            selected
                .iter()
                .map(|step| (step.provider_id.as_str(), step.workspace_relative_root.as_str()))
                .collect::<Vec<_>>(),
            expected,
            "{:?}",
            gates.verify
        );
    }
}
