use super::*;
use crate::cli_surface::{Cli, Commands};
use crate::commands::agent_task::fake_pi_test::FakePi;
use clap::Parser;

fn issue_lookup_fixture() -> (tempfile::TempDir, homeboy::core::test_support::EnvVarGuard) {
    let bin = tempfile::tempdir().unwrap();
    homeboy_test_support::write_executable(&bin.path().join("gh"), "#!/bin/sh\ncase \"$*\" in api*closedByPullRequestsReferences*) printf '[]' ;; 'pr list'*) printf '[]' ;; *) exit 1 ;; esac\n", 0o755).unwrap();
    let _path = homeboy::core::test_support::EnvVarGuard::set(
        "PATH",
        format!(
            "{}:{}",
            bin.path().display(),
            std::env::var("PATH").unwrap()
        ),
    );
    (bin, _path)
}

/// Lab placement binds on the runner: preview names no selected route and
/// says the runner decides instead of presenting the configured primary
/// as the readiness result (#15854).
#[test]
fn lab_preview_readiness_projection_defers_binding_to_the_runner() {
    let request: AgentTaskRequest = serde_json::from_value(serde_json::json!({
        "task_id": "cook",
        "executor": { "backend": "pi", "model": "anthropic/claude-sonnet-5" },
        "instructions": "run",
    }))
    .expect("request fixture");
    let plan = AgentTaskPlan::new("lab-preview", vec![request]);

    let lab = cook_provider_readiness_projection(&plan, &plan, true);
    assert_eq!(lab["binding_owner"], "runner");
    assert!(lab["selected_route"].is_null(), "{lab}");
    assert!(lab["statement"]
        .as_str()
        .expect("runner statement")
        .contains("decided on the lab runner"));
    assert!(cook_provider_readiness_disclosure(&plan, true)
        .expect("lab disclosure")
        .contains("not a readiness result"));

    let local = cook_provider_readiness_projection(&plan, &plan, false);
    assert_eq!(local["binding_owner"], "controller");
    assert_eq!(
        local["selected_route"]["model"],
        "anthropic/claude-sonnet-5"
    );
    assert!(cook_provider_readiness_disclosure(&plan, false).is_none());
}
use homeboy::agents::agent_task::{AgentTaskOutcome, AgentTaskOutcomeStatus, AgentTaskRequest};
use homeboy::agents::agent_task_schedule::AgentTaskExecutionContext;
use homeboy::agents::agent_task_scheduler::AgentTaskExecutorAdapter;

struct UnmaterializedPreviewExecutor;

impl AgentTaskExecutorAdapter for UnmaterializedPreviewExecutor {
    fn execute(
        &self,
        request: AgentTaskRequest,
        _context: AgentTaskExecutionContext,
    ) -> AgentTaskOutcome {
        AgentTaskOutcome {
            task_id: request.task_id,
            status: AgentTaskOutcomeStatus::Succeeded,
            summary: Some("ok".to_string()),
            ..Default::default()
        }
    }
}

pub(super) fn cook(argv: &[&str]) -> AgentTaskCookArgs {
    let cli = Cli::try_parse_from(argv).expect("parse Cook preview");
    let Commands::AgentTask(agent_task) = cli.command else {
        panic!("agent-task command");
    };
    let super::super::AgentTaskCommand::Cook(cook) = agent_task.command else {
        panic!("Cook command");
    };
    *cook
}

/// These fixtures test preview/replay semantics, not the host volume's
/// free space: the volume holding `root` reports ample capacity instead
/// of whatever the machine running the suite has left, and the configured
/// absolute reserve is waived. Capacity-specific tests declare their own.
pub(super) fn declare_preview_fixture_capacity(
    root: &std::path::Path,
) -> homeboy::core::observation::disk_budget::test_seam::DiskCapacityFixtureGuard {
    let mut config = homeboy::core::defaults::load_config();
    config.retention.reconstructable_artifact_reserve_bytes = 0;
    homeboy::core::defaults::save_config(&config).expect("fixture capacity policy");
    homeboy::core::observation::disk_budget::test_seam::ample_disk_capacity_for_test(root)
}

pub(super) fn linked_preview_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let (repository, primary) = crate::test_support::shared_committed_git_repo_fixture("primary");
    let workspace = repository.path().join("task-worktree");
    crate::test_support::run_git_command(
        &primary,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "task",
            workspace.to_str().expect("UTF-8 workspace"),
        ],
    );
    (repository, workspace)
}

#[cfg(unix)]
#[test]
fn cook_repository_resolution_has_a_bounded_git_spawn_count() {
    let name = homeboy::core::test_support::harness_test_name(
        module_path!(),
        "cook_repository_resolution_git_spawn_child",
    );
    let output = homeboy::core::test_support::run_child_test(
        Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(&name)
            .arg("--ignored"),
        &name,
    );
    assert!(output.status.success(), "git spawn regression: {output:?}");
}

#[test]
fn agent_task_component_preflight_materializes_repository_not_invocation_cwd() {
    crate::test_support::with_isolated_home(|_| {
        let (_fixture, checkout) =
            crate::test_support::shared_committed_git_repo_fixture("fixture");
        homeboy::core::component::write_standalone_component_config(
            &homeboy::core::component::Component {
                id: "fixture".into(),
                local_path: checkout.display().to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        let mut args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--repo",
            "fixture",
            "--task-url",
            "https://github.com/example/fixture/issues/17481",
            "--prompt",
            "x",
            "--verify",
            "homeboy review test fixture",
        ]);
        args.repository_identity = Some(serde_json::json!({
            "component_id": "fixture", "component_registered": true
        }));
        let workspace = cook_gate_preflight_workspace(&args).unwrap();
        assert_eq!(workspace, checkout);
        assert!(workspace.join(".git").exists());
        // Exercise the filesystem handoff, not just a serialized identity.
        crate::test_support::run_git_command(&workspace, &["rev-parse", "HEAD"]);
        let transfer = tempfile::NamedTempFile::new().unwrap();
        crate::test_support::run_git_command(
            &workspace,
            &["archive", "HEAD", "-o", transfer.path().to_str().unwrap()],
        );
        let materialized = tempfile::tempdir().unwrap();
        assert!(Command::new("tar")
            .arg("-xf")
            .arg(transfer.path())
            .arg("-C")
            .arg(materialized.path())
            .status()
            .unwrap()
            .success());
        assert!(std::fs::read_dir(materialized.path())
            .unwrap()
            .next()
            .is_some());
    });
}

/// #20440: an unregistered local checkout gates from that checkout, never
/// from the invocation directory, and its replay (`--detach`, queued Lab
/// admission) re-resolves the same checkout instead of a bare repository name.
#[test]
fn unregistered_checkout_preflight_and_replay_gate_the_checkout_not_invocation_cwd() {
    crate::test_support::with_isolated_home(|_| {
        let (_fixture, checkout) =
            crate::test_support::shared_committed_git_repo_fixture("docs-agent");
        let checkout_arg = checkout.display().to_string();
        let mut args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--repo",
            &checkout_arg,
            "--task-url",
            "https://github.com/example/docs-agent/issues/1",
            "--prompt",
            "x",
            "--verify-file",
            "vda.sh",
        ]);
        resolve_cook_repository(&mut args).unwrap();
        assert_eq!(args.dispatch.repo.primary(), Some("docs-agent"));
        assert_eq!(cook_gate_preflight_workspace(&args).unwrap(), checkout);

        let replay = cook_replay_argv(&args);
        assert!(replay
            .windows(2)
            .any(|pair| pair == ["--repo", checkout_arg.as_str()]));
        let mut rewritten = vec![
            "homeboy".to_string(),
            "--repo".to_string(),
            "docs-agent".to_string(),
        ];
        rewrite_cook_identity_replay_argv(&mut rewritten, &args);
        assert_eq!(rewritten[2], checkout_arg);

        let replay = replay.iter().map(String::as_str).collect::<Vec<_>>();
        let mut replayed = cook(&replay);
        resolve_cook_repository(&mut replayed).unwrap();
        assert_eq!(cook_gate_preflight_workspace(&replayed).unwrap(), checkout);
    });
}

/// #20440: an unregistered `owner/name` with no checkout is refused at
/// admission naming the repository and how to provide it, instead of
/// fingerprinting the unrelated invocation directory into a Lab
/// gate-candidate error. Its replay keeps the remote it was requested by.
#[test]
fn unregistered_remote_repository_without_checkout_is_refused_at_admission() {
    crate::test_support::with_isolated_home(|_| {
        let mut args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--repo",
            "Automattic/docs-agent",
            "--task-url",
            "https://github.com/Automattic/docs-agent/issues/1",
            "--prompt",
            "x",
            "--verify-file",
            "vda.sh",
        ]);
        resolve_cook_repository(&mut args).unwrap();
        let remote = "https://github.com/Automattic/docs-agent.git";
        assert_eq!(
            args.repository_identity.as_ref().unwrap()["remote_url"],
            remote
        );
        let error = cook_gate_preflight_workspace(&args)
            .expect_err("the invocation directory is not a docs-agent checkout");
        assert_eq!(error.code.as_str(), "validation.invalid_argument");
        assert_eq!(error.details["field"], "repo");
        assert!(error.message.contains(remote), "{}", error.message);
        assert!(error.message.contains("--repo <checkout path>"));
        assert!(!error.message.contains("gate.candidate"));

        let replay = cook_replay_argv(&args);
        assert!(replay.windows(2).any(|pair| pair == ["--repo", remote]));
        let replay = replay.iter().map(String::as_str).collect::<Vec<_>>();
        let mut replayed = cook(&replay);
        resolve_cook_repository(&mut replayed).unwrap();
        assert_eq!(
            replayed.repository_identity.as_ref().unwrap()["remote_url"],
            remote
        );
    });
}

#[cfg(unix)]
#[test]
#[ignore = "isolated PATH and CWD owned by parent test"]
fn cook_repository_resolution_git_spawn_child() {
    crate::test_support::with_isolated_home(|_| {
        let _lookup = issue_lookup_fixture();
        let (fixture, checkout) = crate::test_support::shared_committed_git_repo_fixture("fixture");
        let git = |args: &[&str]| crate::test_support::run_git_command(&checkout, args);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/example/fixture.git",
        ]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        std::fs::write(checkout.join("homeboy.json"), r#"{"id":"fixture"}"#).unwrap();
        homeboy::core::component::write_standalone_component_config(
            &homeboy::core::component::Component {
                id: "fixture".into(),
                local_path: checkout.display().to_string(),
                remote_url: Some("https://github.com/example/fixture.git".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let real_git = Command::new("which").arg("git").output().unwrap();
        let real_git = String::from_utf8(real_git.stdout).unwrap();
        let bin = fixture.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let log = fixture.path().join("git.log");
        homeboy_test_support::write_executable(
            &bin.join("git"),
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                log.display(),
                real_git.trim(),
            ),
            0o755,
        )
        .unwrap();
        let _path = homeboy::core::test_support::EnvVarGuard::set(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap(),),
        );
        std::env::set_current_dir(&checkout).unwrap();
        let started = std::time::Instant::now();
        let (resolved, preview) = {
            let mut input = cook(&[
                "homeboy",
                "agent-task",
                "cook",
                "--repo",
                "fixture",
                "--task-url",
                "https://github.com/example/fixture/issues/16358",
                "--prompt",
                "x",
                "--no-finalize",
            ]);
            match crate::commands::agent_task::run::resolve_cook_repository(&mut input) {
                Ok(repository) => crate::commands::agent_task::run::resolve_cook_destination(
                    input,
                    repository.as_ref(),
                )
                .and_then(|args| {
                    crate::commands::agent_task::run::provision_cook_destination(
                        &args,
                        repository.as_ref(),
                        true,
                    )
                    .map(|provision| (args, provision))
                }),
                Err(error) => Err(error),
            }
        }
        .expect("plan destination");
        assert_eq!(resolved.base.as_deref(), Some("main"));
        assert_eq!(preview["action"], "planned_create");
        assert_eq!(
            preview["path"],
            fixture
                .path()
                .join("fixture@fix-issue-16358-fixture")
                .display()
                .to_string()
        );
        eprintln!("Cook preview elapsed: {:?}", started.elapsed());
        let calls = std::fs::read_to_string(log).unwrap();
        let count = calls.lines().count();
        eprintln!("Cook preview git spawns: {count}\n{calls}");
        assert!(
                count <= 11,
                "expected at most eleven git spawns including source history preflight and the claimed-branch check, got {count}:\n{calls}"
            );
        assert_eq!(
            calls
                .lines()
                .filter(|call| *call == "rev-parse --show-toplevel")
                .count(),
            1
        );
        assert_eq!(
            calls
                .lines()
                .filter(|call| *call == "remote get-url origin")
                .count(),
            2
        );
        std::env::set_current_dir(fixture.path()).unwrap();
    });
}

#[test]
fn preview_replay_rewrites_repository_and_component_identity_without_losing_flags() {
    let mut args = cook(&[
        "homeboy",
        "agent-task",
        "cook",
        "--repo",
        "php-transformer",
        "--prompt",
        "fix it",
    ]);
    args.dispatch.repo.set_primary("blocks-engine".to_string());
    args.component = Some("php-transformer".to_string());
    let mut replay = vec![
        "homeboy".to_string(),
        "--placement=lab".to_string(),
        "agent-task".to_string(),
        "cook".to_string(),
        "--repo=php-transformer".to_string(),
        "--component".to_string(),
        "stale-component".to_string(),
        "--provider-argv".to_string(),
        "--repo".to_string(),
    ];

    rewrite_cook_identity_replay_argv(&mut replay, &args);

    assert!(replay.iter().any(|arg| arg == "--repo=blocks-engine"));
    assert!(replay
        .windows(2)
        .any(|parts| parts == ["--component", "php-transformer"]));
    assert!(replay
        .windows(2)
        .any(|parts| parts == ["--provider-argv", "--repo"]));
    assert!(replay.iter().any(|arg| arg == "--placement=lab"));
}

#[test]
fn preview_reports_destination_blockers_without_creating_homeboy_state() {
    crate::test_support::with_isolated_home(|home| {
        let before = std::fs::read_dir(home).expect("read isolated home").count();
        let error = preview_cook(
            cook(&[
                "homeboy",
                "agent-task",
                "cook",
                "--preview",
                "--repo",
                "preview-repo",
                "--prompt",
                "implement the issue",
                "--backend",
                "fixture",
                "--no-finalize",
            ]),
            None,
        )
        .expect_err("missing destination must block preview");

        assert_eq!(
            error.code,
            homeboy::core::ErrorCode::ValidationMissingArgument
        );
        assert_eq!(
            error.details["args"],
            serde_json::json!([
                "--head <branch> or --task-url <url>: Cook needs a branch to work on (or --to-worktree/--cwd naming an existing worktree)"
            ])
        );
        assert_eq!(
            std::fs::read_dir(home).expect("read isolated home").count(),
            before,
            "preview must not create Homeboy state"
        );
    });
}

#[test]
fn preview_replay_argv_is_executable_cook_argv_without_preview() {
    // PATH is process-global: hold the shared environment lock while the stub
    // `gh` is staged so it cannot shadow a parallel test's own fake `gh`.
    let _env = homeboy::core::test_support::env_lock();
    let _lookup = issue_lookup_fixture();
    let args = cook(&[
        "homeboy",
        "agent-task",
        "cook",
        "--base",
        "main",
        "--preview",
        "--prompt",
        "implement the issue",
        "--repo",
        "homeboy",
        "--task-url",
        "https://github.com/Extra-Chill/homeboy/issues/12478",
        "--verify",
        "cargo test -p homeboy-cli",
    ]);
    let resolved = {
        let mut input = args;
        match crate::commands::agent_task::run::resolve_cook_repository(&mut input) {
            Ok(repository) => resolve_cook_destination(input, repository.as_ref()),
            Err(error) => Err(error),
        }
    }
    .expect("resolve issue destination");
    let replay = cook_preview_replay_argv(&resolved);
    assert!(
        !replay.argv.iter().any(|part| part == "--preview"),
        "{replay:?}"
    );
    assert!(replay
        .requires
        .iter()
        .any(|requirement| requirement.contains("runner placement admission is deferred")));
    Cli::try_parse_from(&replay.argv).expect("replay argv parses as Cook");
}

/// Generated lifecycle ids never leak into the replay; an operator's explicit
/// `--run-id` is echoed so the replay resumes the same run.
#[test]
fn preview_replay_echoes_only_an_explicit_run_id() {
    for (explicit, expected) in [(None, None), (Some("cook-42"), Some("cook-42"))] {
        let mut argv = vec![
            "homeboy",
            "agent-task",
            "cook",
            "--preview",
            "--prompt",
            "implement the issue",
        ];
        if let Some(run_id) = explicit {
            argv.extend(["--run-id", run_id]);
        }
        let mut args = cook(&argv);
        bind_cook_preview_lifecycle(&mut args);
        assert!(args.dispatch.run_id.is_some());
        assert!(args.attempt_run_id.is_some());

        let mut replay_argv = vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            "--prompt".to_string(),
            "implement the issue".to_string(),
        ];
        append_preview_lifecycle_replay_argv(&mut replay_argv, &args);
        let replay = finalize_cook_preview_replay(replay_argv, &args);
        let run_id = replay
            .argv
            .windows(2)
            .find(|parts| parts[0] == "--run-id")
            .map(|parts| parts[1].as_str());
        assert_eq!(run_id, expected, "{replay:?}");
        assert_eq!(
            preview_replay_has_flag(&replay.argv, "--run-id"),
            expected.is_some(),
            "{replay:?}"
        );
        assert!(
            !preview_replay_has_flag(&replay.argv, "--attempt-run-id"),
            "{replay:?}"
        );
    }
}

#[test]
fn cook_validation_uses_valid_fallback_without_mutating_durable_primary() {
    use homeboy::agents::agent_task::{
        AgentTaskExecutor, AgentTaskLimits, AgentTaskPolicy, AgentTaskRequest, AgentTaskWorkspace,
        AGENT_TASK_REQUEST_SCHEMA,
    };
    use homeboy::agents::agent_task_schedule::AgentTaskPlan;
    use homeboy::agents::agent_task_scheduler::{
        AgentTaskProviderRotationEntry, AgentTaskProviderRotationPolicy,
    };

    let fake = FakePi::with_probes("exit 99", "printf 'test fallback\\n'");
    let provider = fake.provider();
    let catalog = homeboy::agents::agent_task_provider::AgentTaskProviderCatalog {
        providers: vec![provider],
        ..Default::default()
    };
    let request = AgentTaskRequest {
        schema: AGENT_TASK_REQUEST_SCHEMA.to_string(),
        task_id: "cook-model-fallback".to_string(),
        group_key: None,
        parent_plan_id: None,
        executor: AgentTaskExecutor {
            backend: "pi".to_string(),
            selector: None,
            runtime_selection: None,
            required_capabilities: Vec::new(),
            secret_env: Vec::new(),
            model: Some("invalid-primary".to_string()),
            config: fake.config(),
        },
        instructions: "run".to_string(),
        inputs: Value::Null,
        source_refs: Vec::new(),
        workspace: AgentTaskWorkspace::default(),
        component_contracts: Vec::new(),
        policy: AgentTaskPolicy::default(),
        limits: AgentTaskLimits::default(),
        expected_artifacts: Vec::new(),
        artifact_declarations: Vec::new(),
        output_declarations: Vec::new(),
        runtime_tools: Vec::new(),
        metadata: Value::Null,
    };
    let mut plan = AgentTaskPlan::new("cook-model-fallback", vec![request]);
    plan.options.rotation = Some(AgentTaskProviderRotationPolicy {
        entries: vec![AgentTaskProviderRotationEntry {
            model: Some("test/fallback".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    });

    let selected = validate_cook_provider_execution_plan(&plan, &catalog)
        .expect("fallback route validates Cook");
    assert_eq!(
        selected.tasks[0].executor.model(),
        Some("test/fallback"),
        "compile validation returns the route readiness bound"
    );
    assert_eq!(
        selected.tasks[0].metadata["provider_readiness_routing"]["skipped"][0]["model"],
        "invalid-primary"
    );
    assert_eq!(plan.tasks[0].executor.model(), Some("invalid-primary"));
}

#[test]
fn preview_applies_argument_provenance_before_destination_resolution() {
    let mut provenance = crate::cli_surface::CommandArgumentProvenance::default();
    provenance.set(
        "no_finalize",
        crate::cli_surface::ArgumentSource::Configuration,
    );
    let error = preview_cook(
        cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--preview",
            "--prompt",
            "implement the issue",
            "--to-worktree",
            "missing@worktree",
            "--no-finalize",
        ]),
        Some(&provenance),
    )
    .expect_err("preview must enforce no-finalize provenance");
    assert!(
        error.message.contains("explicitly authorized"),
        "{}",
        error.message
    );
}

#[test]
fn preview_replay_redacts_opaque_provider_values_and_arbitrary_credential_names() {
    let replay = redact_preview_replay_argv(std::iter::once("homeboy".to_string()).chain([
        "agent-task".to_string(),
        "cook".to_string(),
        "--gate-env".to_string(),
        "TOKEN=secret-value".to_string(),
        "--provider-config".to_string(),
        r#"{"token":"secret-value"}"#.to_string(),
        "--private-verify".to_string(),
        "printf secret-value".to_string(),
        "--provider-argv".to_string(),
        "credential-without-a-secret-name".to_string(),
        "--runner-env=TOKEN=secret-value".to_string(),
    ]));
    assert!(
        !replay.argv.join(" ").contains("secret-value"),
        "{replay:?}"
    );
    assert_eq!(replay.argv[4], "REDACTED=<redacted:--gate-env>");
    assert_eq!(replay.argv[6], "<redacted:--provider-config>");
    assert_eq!(replay.argv[7], "--private-verify");
    assert_eq!(replay.argv[8], "<redacted:--private-verify>");
    assert_eq!(replay.argv[10], "<redacted:--provider-argv>");
    assert_eq!(replay.argv[11], "--runner-env=<redacted:--runner-env>");
    assert_eq!(replay.requires.len(), 5);
    Cli::try_parse_from(&replay.argv).expect("redacted replay remains parseable");
}

/// The replay budget truncates only between whole `flag value` units, for
/// Cook and root value flags alike, so the truncated replay still parses.
#[test]
fn preview_replay_truncates_only_at_parseable_clap_unit_boundaries() {
    for flag in [
        "--verify",
        "--output",
        "--notification-route",
        "--runner-env",
        "--lab-env-json",
    ] {
        let argv = std::iter::once("homeboy".to_string())
            .chain(["agent-task".to_string(), "cook".to_string()])
            .chain(
                (0..MAX_PREVIEW_REPLAY_ARGS)
                    .flat_map(|index| [flag.to_string(), format!("value-{index}")]),
            )
            .collect::<Vec<_>>();
        let replay = redact_preview_replay_argv(argv);
        assert!(replay.argv.len() < MAX_PREVIEW_REPLAY_ARGS);
        assert_eq!(replay.argv.len() % 2, 1, "{flag} was split at the budget");
        assert!(replay
            .requires
            .iter()
            .any(|item| item.contains("safety budget")));
        if flag == "--verify" {
            for boundary in (3..=replay.argv.len()).step_by(2) {
                Cli::try_parse_from(&replay.argv[..boundary]).unwrap_or_else(|error| {
                    panic!("boundary {boundary} is not parseable: {error}")
                });
            }
        }
    }
}

#[test]
fn every_generated_cook_value_option_is_atomic_and_never_dangles() {
    for flag in cook_value_flags() {
        let (_, missing_requires) = clap_replay_units(vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            flag.clone(),
        ]);
        assert!(
            missing_requires
                .iter()
                .any(|requirement| requirement.starts_with(&flag)),
            "missing value-taking flag {flag} was not withheld atomically"
        );

        let (units, requires) = clap_replay_units(vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            flag.clone(),
            "placeholder".to_string(),
        ]);
        assert!(
            requires.is_empty(),
            "complete {flag} unexpectedly needs input"
        );
        assert!(
            units
                .iter()
                .any(|unit| unit == &[flag.clone(), "placeholder".to_string()]),
            "value-taking flag {flag} was not retained as one unit"
        );
    }
}

#[test]
fn root_value_options_and_aliases_are_atomic_in_separated_and_equals_forms() {
    let root_values = [
        ("--output", "preview.json"),
        ("--notification-transport", "webhook"),
        ("--notification-route", "https://example.test/hook"),
        ("--placement", "auto"),
        ("--artifact-root", "artifacts"),
        ("--runner", "runner-1"),
        ("--runner-env", "TOKEN=value"),
        ("--runner-secret-env", "TOKEN"),
        ("--lab-env-json", "{}"),
        ("--runner-workspace-root", "workspace"),
    ];
    let value_flags = cook_value_flags();
    for (flag, value) in root_values {
        assert!(value_flags.contains(flag), "missing root value flag {flag}");
        let (separated, requires) = clap_replay_units(vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            flag.to_string(),
            value.to_string(),
        ]);
        assert!(requires.is_empty(), "{flag} separated form needs input");
        assert!(
            separated
                .iter()
                .any(|unit| unit == &[flag.to_string(), value.to_string()]),
            "{flag} separated form was not atomic"
        );

        let (equals, requires) = clap_replay_units(vec![
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            format!("{flag}={value}"),
        ]);
        assert!(requires.is_empty(), "{flag} equals form needs input");
        assert!(
            equals
                .iter()
                .any(|unit| unit == &[format!("{flag}={value}")]),
            "{flag} equals form was not atomic"
        );
    }
}

#[test]
fn compiled_plan_preview_emits_placement_admission_schema() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let cli = Cli::try_parse_from([
            "homeboy".to_string(),
            "agent-task".to_string(),
            "cook".to_string(),
            "--base".to_string(),
            "main".to_string(),
            "--preview".to_string(),
            "--backend".to_string(),
            "fixture".to_string(),
            "--repo".to_string(),
            "fixture-repository".to_string(),
            "--prompt".to_string(),
            "-".to_string(),
            "--to-worktree".to_string(),
            workspace.to_str().expect("UTF-8 workspace").to_string(),
            "--no-finalize".to_string(),
            "--verify".to_string(),
            "true".to_string(),
        ])
        .expect("parse preview");
        let Commands::AgentTask(agent_task) = cli.command else {
            panic!("agent-task command");
        };
        let super::super::AgentTaskCommand::Cook(mut args) = agent_task.command else {
            panic!("Cook command");
        };
        args.prompt_snapshot = Some(super::super::args::CookPromptSnapshot {
            content: "Inspect the task workspace.".to_string(),
            source: "stdin".to_string(),
            sha256: "sha256:fixture".to_string(),
            size_bytes: "Inspect the task workspace.".len(),
        });
        let (preview, exit_code) = preview_cook(*args, None).expect("compile preview");

        assert_eq!(exit_code, 0);
        assert_eq!(preview["schema"], "homeboy/agent-task-cook-preview/v1");
        assert_eq!(preview["mutates"], false);
        assert_eq!(
            preview["progress"],
            serde_json::json!([
                { "event": "cook_preview_progress", "phase": "prompt_input" },
                { "event": "cook_preview_progress", "phase": "input_validation" },
                { "event": "cook_preview_progress", "phase": "destination_resolution" },
                { "event": "cook_preview_progress", "phase": "base_preparation" },
                { "event": "cook_preview_progress", "phase": "placement_projection" },
                { "event": "cook_preview_progress", "phase": "gate_contract_validation" },
                { "event": "cook_preview_progress", "phase": "gate_executable_preflight" },
                { "event": "cook_preview_progress", "phase": "provider_preflight" },
                { "event": "cook_preview_progress", "phase": "plan_compilation" },
            ])
        );
        assert!(preview["resolved"]["provider"].is_object());
        assert_eq!(
            preview["resolved"]["placement"]["admission"]["schema"],
            "homeboy/cook-preview-placement-admission/v1"
        );
        assert!(matches!(
            preview["resolved"]["placement"]["admission"]["state"].as_str(),
            Some("admissible" | "blocked" | "indeterminate")
        ));
        assert_eq!(
            preview["resolved"]["placement"]["admission"]["revalidate_before_execution"],
            true
        );
        assert_eq!(
            preview["resolved"]["placement"]["admission"]["deferred_to"],
            "execution_placement_admission"
        );
    });
}

#[test]
fn run_base_gates_preview_reports_failed_command_without_admitting_a_cook() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let failing = "printf 'fixture is red\\nmore detail\\n' >&2; exit 1";
        let args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--preview",
            "--run-base-gates",
            "--base",
            "task",
            "--backend",
            "fixture",
            "--repo",
            "fixture-repository",
            "--prompt",
            "Change the fixture",
            "--to-worktree",
            workspace.to_str().unwrap(),
            "--no-finalize",
            "--verify",
            failing,
            "--verify",
            "true",
        ]);
        let (preview, code) = preview_cook(args, None).expect("run gates in preview");
        assert_eq!(code, 1, "{preview}");
        assert_eq!(preview["failure"]["code"], "baseline_red");
        let check = &preview["resolved"]["gates"]["base_check"];
        assert_eq!(
            check["base_sha"],
            homeboy::core::git::head_sha(&workspace).unwrap()
        );
        assert_eq!(check["gates"][0]["command"], failing);
        assert_eq!(check["gates"][0]["status"], "baseline_red");
        assert_eq!(check["gates"][0]["summary_line"], "fixture is red");
        assert_eq!(check["gates"][1]["command"], "true");
        assert_eq!(check["gates"][1]["status"], "passed");
        assert!(
            homeboy::agents::agent_task_lifecycle::list_records_in_store(
                &homeboy::agents::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
                    .unwrap()
            )
            .unwrap()
            .is_empty()
        );
    });
}

/// #20236: preview resolves gate executables like submission does, so a gate
/// that needs a missing executable fails at preview, not after submission.
#[test]
fn cook_preview_fails_when_a_gate_needs_a_missing_executable() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let mut args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--base",
            "main",
            "--preview",
            "--backend",
            "fixture",
            "--repo",
            "fixture-repository",
            "--prompt",
            "-",
            "--to-worktree",
            workspace.to_str().expect("UTF-8 workspace"),
            "--no-finalize",
            "--verify",
            "pids=(); true & pids+=($!); homeboy-missing-executable-20236 --version",
        ]);
        args.prompt_snapshot = Some(super::super::args::CookPromptSnapshot {
            content: "Inspect the task workspace.".to_string(),
            source: "stdin".to_string(),
            sha256: "sha256:fixture".to_string(),
            size_bytes: "Inspect the task workspace.".len(),
        });
        let error = preview_cook(args, None).expect_err("preview must fail");
        assert_eq!(
            error.code,
            homeboy::core::ErrorCode::GateRuntimeUnavailable,
            "{error:?}"
        );
        assert_eq!(
            error.details["executable"],
            "homeboy-missing-executable-20236"
        );
    });
}

#[test]
fn single_component_extension_test_gate_is_inferred_scoped_and_previewed() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let checkout = repository.path().join("primary");
        let plugin = "projects/plugins/wpcomsh";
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
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "-m",
                "plugin change",
            ],
        );
        let mut component = homeboy::core::component::Component {
            id: "jetpack-repo".into(),
            local_path: checkout.display().to_string(),
            ..Default::default()
        };
        homeboy::core::component::write_standalone_component_config(&component).unwrap();
        let extension = homeboy::core::paths::extension("wordpress").unwrap();
        std::fs::create_dir_all(&extension).unwrap();
        let bundled: Value = serde_json::from_str(include_str!(
            "../../../../../extensions/wordpress/wordpress.json"
        ))
        .unwrap();
        let manifest = extension.join("wordpress.json");
        let mut fixture =
            json!({"name":"WordPress fixture", "version":"1.0.0", "provides":bundled["provides"]});
        std::fs::write(&manifest, fixture.to_string()).unwrap();
        let args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--preview",
            "--backend",
            "fixture",
            "--repo",
            "jetpack-repo",
            "--base",
            "main",
            "--prompt",
            "implement",
            "--to-worktree",
            workspace.to_str().unwrap(),
        ]);
        let (preview, code) =
            preview_cook(args.clone(), None).expect("preview without a test gate");
        assert_eq!(code, 0, "{preview}");
        assert!(
            preview["resolved"]["gates"]["missing_gate_warning"].is_string(),
            "{preview}"
        );

        fixture["test"] = json!({"extension_script":"test.sh"});
        std::fs::write(&manifest, fixture.to_string()).unwrap();
        std::fs::write(extension.join("test.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        let (preview, code) = preview_cook(args.clone(), None).expect("preview with inferred gate");
        assert_eq!(code, 0, "{preview}");
        assert!(
            preview["resolved"]["gates"]["missing_gate_warning"].is_null(),
            "{preview}"
        );
        let command = "homeboy --placement local review test jetpack-repo --path projects/plugins/wpcomsh --extension wordpress";
        let inferred: Vec<_> = preview["resolved"]["gates"]["entries"]
            .as_array()
            .expect("gate entries")
            .iter()
            .filter(|gate| gate["source"] == "extension-inferred")
            .collect();
        assert_eq!(inferred.len(), 1, "{preview}");
        assert_eq!(inferred[0]["command"], command);
        // The isolated gate home receives the detected, unlinked extension.
        assert_eq!(
            homeboy::agents::agent_task_gate::gate_test_extension_ids([command]),
            ["wordpress"]
        );

        // An explicit gate stays in control.
        let mut explicit = args.clone();
        explicit.gates.private_verify.push("true".into());
        let (preview, _) = preview_cook(explicit, None).expect("explicit preview");
        assert!(
            !preview["resolved"]["gates"]["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|gate| gate["source"] == "extension-inferred"),
            "{preview}"
        );

        // A repo-only PR resolves its package from the PR file list, without a
        // materialized worktree or a per-plugin registration.
        component.remote_url = Some("https://github.com/Automattic/jetpack.git".into());
        homeboy::core::component::write_standalone_component_config(&component).unwrap();
        let tracked = checkout.join(plugin);
        std::fs::create_dir_all(&tracked).unwrap();
        std::fs::write(
            tracked.join("plugin.php"),
            "<?php\n/* Plugin Name: Fixture */\n",
        )
        .unwrap();
        let bin = tempfile::tempdir().unwrap();
        homeboy_test_support::write_executable(
            &bin.path().join("gh"),
            "#!/bin/sh\ncase \"$*\" in *files,changedFiles) printf '%s' '{\"changedFiles\":1,\"files\":[{\"path\":\"projects/plugins/wpcomsh/tests/example.php\"}]}' ;; *) exit 1 ;; esac\n",
            0o755,
        ).unwrap();
        let _path = homeboy::core::test_support::EnvVarGuard::set(
            "PATH",
            format!(
                "{}:{}",
                bin.path().display(),
                std::env::var("PATH").unwrap()
            ),
        );
        let mut pr = args.clone();
        pr.to_worktree = None;
        pr.dispatch.task_url = Some("https://github.com/Automattic/jetpack/pull/55711".into());
        assert_eq!(
            super::super::run_test_gate::single_component_test_gates(&pr, &component),
            [command]
        );

        // A linked test extension tests the whole component.
        component.remote_url = None;
        component.extensions = Some([(String::from("wordpress"), Default::default())].into());
        homeboy::core::component::write_standalone_component_config(&component).unwrap();
        assert_eq!(
            super::super::run_test_gate::single_component_test_gates(&args, &component),
            ["homeboy --placement local review test jetpack-repo --path ."]
        );
    });
}

/// #17709: preview without `--prompt` runs the `--task-url` task exactly
/// as cook-batch children do.
#[test]
fn cook_preview_without_prompt_uses_the_task_url_prompt() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let task_url = "https://example.test/issues/17709";
        let args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--base",
            "main",
            "--preview",
            "--backend",
            "fixture",
            "--repo",
            "fixture-repository",
            "--task-url",
            task_url,
            "--to-worktree",
            workspace.to_str().expect("UTF-8 workspace"),
            "--no-finalize",
            "--verify",
            "true",
        ]);
        assert!(args.dispatch.prompt.is_none());
        let (preview, exit_code) = preview_cook(args.clone(), None).expect("compile preview");
        assert_eq!(exit_code, 0, "{preview}");

        // A queued admission replays the raw argv: preparation alone
        // derives the same prompt the preview ran, including on the Lab
        // controller, which carries the compiled attempt plan.
        let expected = super::super::cook_batch::default_task_prompt(task_url);
        for attempt_plan in [None, Some("{}".to_string())] {
            let mut live = args.clone();
            live.attempt_plan = attempt_plan;
            prepare_cook_request(&mut live, None).expect("prepare replayed Cook");
            assert_eq!(live.dispatch.prompt.as_deref(), Some(expected.as_str()));
        }
    });
}

/// #18467: `--goal` with `--task-url` dispatches the goal, not the URL,
/// in both the preview and the live (replayed) preparation paths.
#[test]
fn cook_with_task_url_and_goal_dispatches_the_goal() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let goal = "Fix only the second checklist item";
        let args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--base",
            "main",
            "--preview",
            "--backend",
            "fixture",
            "--repo",
            "fixture-repository",
            "--task-url",
            "https://example.test/issues/18467",
            "--goal",
            goal,
            "--to-worktree",
            workspace.to_str().expect("UTF-8 workspace"),
            "--no-finalize",
            "--verify",
            "true",
        ]);
        let mut preview_args = args.clone();
        default_cook_prompt_from_task_url(&mut preview_args);
        assert_eq!(
            resolved_dispatch_args_for_cook(&preview_args)
                .expect("resolve preview dispatch")
                .prompt
                .as_deref(),
            Some(goal)
        );
        let (preview, exit_code) = preview_cook(args.clone(), None).expect("compile preview");
        assert_eq!(exit_code, 0, "{preview}");

        for attempt_plan in [None, Some("{}".to_string())] {
            let mut live = args.clone();
            live.attempt_plan = attempt_plan;
            prepare_cook_request(&mut live, None).expect("prepare replayed Cook");
            assert_eq!(
                resolved_dispatch_args_for_cook(&live)
                    .expect("resolve live dispatch")
                    .prompt
                    .as_deref(),
                Some(goal)
            );
        }
    });
}

/// #17653: a Cook without a repro warns in its preview that its gates do
/// not prove the issue; a declared repro is shown instead of the warning.
#[test]
fn preview_warns_when_no_repro_gate_is_declared() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let preview = |extra: &[&str]| {
            let mut argv = vec![
                "homeboy",
                "agent-task",
                "cook",
                "--base",
                "main",
                "--preview",
                "--backend",
                "fixture",
                "--repo",
                "fixture-repository",
                "--prompt",
                "-",
                "--to-worktree",
                workspace.to_str().expect("UTF-8 workspace"),
                "--no-finalize",
                "--verify",
                "true",
            ];
            if extra.contains(&"--draft-pr") {
                argv.retain(|arg| *arg != "--no-finalize");
            }
            argv.extend_from_slice(extra);
            let cli = Cli::try_parse_from(argv).expect("parse preview");
            let Commands::AgentTask(agent_task) = cli.command else {
                panic!("agent-task command");
            };
            let super::super::AgentTaskCommand::Cook(mut args) = agent_task.command else {
                panic!("Cook command");
            };
            args.prompt_snapshot = Some(super::super::args::CookPromptSnapshot {
                content: "Inspect the task workspace.".to_string(),
                source: "stdin".to_string(),
                sha256: "sha256:fixture".to_string(),
                size_bytes: "Inspect the task workspace.".len(),
            });
            preview_cook(*args, None).expect("compile preview").0
        };

        let unproven = preview(&[]);
        assert_eq!(unproven["resolved"]["publication"]["draft"], true);
        let gates = &unproven["resolved"]["gates"];
        assert_eq!(gates["repro"], serde_json::json!([]), "{gates}");
        let warning = gates["repro_warning"].as_str().unwrap_or_default();
        assert!(
            warning.contains("do not prove this issue") && warning.contains("repro: none"),
            "{gates}"
        );

        let proven = preview(&["--repro", "test -f FIXED"]);
        assert_eq!(proven["resolved"]["publication"]["draft"], false);
        assert!(proven["resolved"]["publication"]["state_policy"]
            .as_str()
            .unwrap()
            .contains("unless the repro is verified"));
        let forced = preview(&["--repro", "test -f FIXED", "--draft-pr"]);
        assert_eq!(forced["resolved"]["publication"]["draft"], true);
        let gates = &proven["resolved"]["gates"];
        assert_eq!(
            gates["repro"],
            serde_json::json!(["test -f FIXED"]),
            "{gates}"
        );
        assert!(gates["repro_warning"].is_null(), "{gates}");
    });
}

/// #20479: preview gate entries carry the label every gate surface uses: the
/// `--verify-file` name, a `--verify-label`, or a single-line command.
#[test]
fn cook_preview_labels_each_gate() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let gates = tempfile::tempdir().expect("gate dir");
        let verify_file = gates.path().join("verify.sh");
        std::fs::write(&verify_file, "true\ntrue\n").expect("write verify file");
        let mut args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--base",
            "main",
            "--preview",
            "--backend",
            "fixture",
            "--repo",
            "fixture-repository",
            "--prompt",
            "-",
            "--to-worktree",
            workspace.to_str().expect("UTF-8 workspace"),
            "--no-finalize",
            "--verify-file",
            verify_file.to_str().expect("UTF-8 verify file"),
            "--verify",
            "true",
            "--verify",
            "test -d .",
            "--verify-label",
            "workspace=test -d .",
        ]);
        args.prompt_snapshot = Some(super::super::args::CookPromptSnapshot {
            content: "Inspect the task workspace.".to_string(),
            source: "stdin".to_string(),
            sha256: "sha256:fixture".to_string(),
            size_bytes: "Inspect the task workspace.".len(),
        });
        let preview = preview_cook(args, None).expect("compile preview").0;
        let entries = preview["resolved"]["gates"]["entries"]
            .as_array()
            .expect("gate entries");
        let label = |source: &str| {
            entries
                .iter()
                .filter(|entry| entry["source"] == source)
                .map(|entry| entry["label"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(label("verify-file"), ["verify.sh"], "{entries:?}");
        assert_eq!(label("verify"), ["true", "workspace"], "{entries:?}");
    });
}

#[test]
fn cook_preview_lists_nested_promotion_setup_with_the_argv_and_cwd_the_gate_runs() {
    use crate::commands::agent_task_summary::{render_agent_task_summary, AgentTaskSummaryKind};
    use homeboy::agents::agent_task_gate::{
        legacy_gate_argv, placement, AgentTaskGateEnvironmentPolicy, AgentTaskGateRevealPolicy,
        AgentTaskGateStatus, AgentTaskGateVisibility,
    };

    crate::test_support::with_isolated_home(|home| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        let adapters = home
            .path()
            .join(".config/homeboy/extensions/dependency-adapters");
        std::fs::create_dir_all(&adapters).unwrap();
        std::fs::write(
            adapters.join("index.json"),
            r#"{
            "schema":"homeboy-extension/dependency-adapter-index/v1",
            "manifests":[{"id":"fixture-composer","ecosystem":"php","path":"composer.json"}]
        }"#,
        )
        .unwrap();
        std::fs::write(adapters.join("composer.json"), r#"{
            "schema":"homeboy-extension/dependency-adapter-manifest/v1",
            "id":"fixture-composer", "version":1, "ecosystem":"php",
            "project_signals":{"root_files":["composer.json"]},
            "package_managers":[{"id":"composer","selection":{"priority":1,"files":["composer.lock"]},
              "commands":{"install":{"command":"printf hydrated > hydration-count"}}}]
        }"#).unwrap();
        let nested = workspace.join("components/Blueprints");
        std::fs::create_dir_all(&nested).unwrap();
        for root in [&workspace, &nested] {
            std::fs::write(root.join("composer.json"), "{}").unwrap();
            std::fs::write(root.join("composer.lock"), "{}").unwrap();
        }
        std::fs::write(workspace.join(".gitignore"), "hydration-count\n").unwrap();
        crate::test_support::run_git_command(&workspace, &["add", "."]);
        crate::test_support::run_git_command(
            &workspace,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "-qm",
                "monorepo manifests",
            ],
        );
        let gate = "test -f hydration-count && test -f components/Blueprints/hydration-count";
        let args = cook(&[
            "homeboy",
            "agent-task",
            "cook",
            "--preview",
            "--base",
            "main",
            "--backend",
            "fixture",
            "--repo",
            "fixture-repository",
            "--prompt",
            "Inspect the task workspace.",
            "--to-worktree",
            workspace.to_str().unwrap(),
            "--no-finalize",
            "--gate-runner",
            "lab",
            "--verify",
            gate,
        ]);
        let (preview, exit) = preview_cook(args, None).unwrap();
        assert_eq!(exit, 0, "{preview}");
        let setup = preview["resolved"]["dependency_setup"]["steps"]
            .as_array()
            .unwrap();
        let promotion: Vec<_> = setup
            .iter()
            .filter(|step| step["stage"] == "promotion.gate_setup")
            .collect();
        assert!(
            promotion
                .iter()
                .any(|step| step["cwd"] == "components/Blueprints"),
            "{setup:?}"
        );
        assert!(promotion.iter().any(|step| step["cwd"] == "."), "{setup:?}");
        let human = render_agent_task_summary(AgentTaskSummaryKind::Cook, &preview).unwrap();
        assert!(
            human.contains("promotion.gate_setup:")
                && human.contains("(cwd: components/Blueprints)"),
            "{human}"
        );
        assert!(!nested.join("hydration-count").exists());

        let skipped = homeboy::agents::agent_task_service::plan_cook_dependency_setup(
            &workspace,
            &homeboy::agents::agent_task_gate::VerifyGateOptions {
                verify: vec![gate.to_string()],
                hydrate_dependencies: false,
                gate_environment: AgentTaskGateEnvironmentPolicy {
                    lab_runner: Some("lab".to_string()),
                    hydrate_dependencies: false,
                    ..Default::default()
                },
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let skipped: Vec<_> = skipped
            .iter()
            .filter(|step| step.stage == "promotion.gate_setup")
            .collect();
        assert_eq!(skipped.len(), promotion.len());
        assert!(skipped
            .iter()
            .all(|step| step.status == "skipped" && step.reason == Some("--skip-deps-hydration")));

        let context =
            homeboy::core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                Some("controller-run"),
                "lab",
                "job",
                "homeboy",
                "reservation",
            )
            .unwrap();
        let receipt = placement::execute_with_context(
            placement::LabGateRequest {
                schema: placement::LabGateRequestSchema::V2,
                preflight_only: false,
                toolchains: vec![],
                runner_id: "lab".to_string(),
                candidate: homeboy::agents::agent_task_promotion::candidate_fingerprint(
                    workspace.to_str().unwrap(),
                )
                .unwrap(),
                index: 1,
                argv: legacy_gate_argv(gate),
                label: "monorepo gate".to_string(),
                visibility: AgentTaskGateVisibility::Visible,
                reveal_policy: AgentTaskGateRevealPolicy::FullEvidence,
                environment: AgentTaskGateEnvironmentPolicy::default(),
                required_environment_features: vec![],
                package_artifacts: vec![],
                declared_plan: None,
                timeout_seconds: 30,
                no_progress_timeout_seconds: 30,
                candidate_subpath: None,
            },
            &workspace,
            &context,
        )
        .unwrap();
        assert_eq!(
            receipt.report.status,
            AgentTaskGateStatus::Succeeded,
            "{:?}",
            receipt.setup
        );
        assert_eq!(promotion.len(), receipt.setup.len());
        for (step, actual) in promotion.into_iter().zip(&receipt.setup) {
            let cwd = std::path::Path::new(&actual.cwd)
                .strip_prefix(&workspace)
                .unwrap();
            assert_eq!(
                step["cwd"],
                if cwd.as_os_str().is_empty() {
                    "."
                } else {
                    cwd.to_str().unwrap()
                }
            );
            assert_eq!(step["argv"], serde_json::json!(actual.command));
            assert_eq!(step["provider_id"], actual.provider_id);
        }
    });
}

#[path = "run_preview_admission_tests.rs"]
mod admission;

/// #20443: caller gates replace a component's `default_verify_gates`, so the
/// preview names each default the caller's gates do not contain, in the JSON
/// and the summary. A caller gate set covering every default names nothing.
#[test]
fn cook_preview_names_component_default_gates_the_caller_gates_skip() {
    crate::test_support::with_isolated_home(|_| {
        let (repository, workspace) = linked_preview_workspace();
        let _capacity = declare_preview_fixture_capacity(repository.path());
        homeboy::core::component::write_standalone_component_config(
            &homeboy::core::component::Component {
                id: "fixture-defaults".into(),
                local_path: repository.path().join("primary").display().to_string(),
                default_verify_gates: vec!["echo lint".to_string(), "echo knip".to_string()],
                ..Default::default()
            },
        )
        .expect("register component with default gates");
        let preview = |verify: &str| {
            let args = cook(&[
                "homeboy",
                "agent-task",
                "cook",
                "--base",
                "main",
                "--preview",
                "--backend",
                "fixture",
                "--repo",
                "fixture-defaults",
                "--prompt",
                "implement",
                "--to-worktree",
                workspace.to_str().expect("UTF-8 workspace"),
                "--no-finalize",
                "--no-component-test-gate",
                "--verify",
                verify,
            ]);
            let (preview, exit_code) = preview_cook(args, None).expect("compile preview");
            assert_eq!(exit_code, 0, "{preview}");
            preview
        };

        let partial = preview("echo lint");
        assert_eq!(
            partial["resolved"]["gates"]["skipped_component_defaults"],
            json!(["echo knip"]),
            "{partial}"
        );
        let summary = crate::commands::agent_task_summary::render_agent_task_summary(
            crate::commands::agent_task_summary::AgentTaskSummaryKind::Cook,
            &partial,
        )
        .expect("preview summary");
        assert!(
            summary
                .contains("Gate coverage: caller gates skip component default gate(s): echo knip"),
            "{summary}"
        );

        let covered = preview("echo lint && echo knip");
        assert_eq!(
            covered["resolved"]["gates"]["skipped_component_defaults"],
            json!([]),
            "{covered}"
        );
    });
}
