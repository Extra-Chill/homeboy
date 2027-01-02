//! Exercise attempt setup with real local snapshots and runner-side gate execution.
use super::workspace_reuse::{select_candidate_workspace, AttemptSetup};
use super::*;
use homeboy_agents::agent_task_gate::{
    placement, AgentTaskGateExtensionSource, AgentTaskGateStatus,
};
use homeboy_control_plane_contract::cook_summary::GATE_WORKSPACE_REUSE_EVENT_KIND;
use std::fs;
use std::path::PathBuf;

const RUNNER: &str = crate::host_runner::ID;
const COOK: &str = "lab-gate-workspace-reuse-cook";

struct Fixture {
    repo: tempfile::TempDir,
    _runner_root: tempfile::TempDir,
    request: LabGateRequest,
}

impl Fixture {
    fn new(home: &Path) -> Self {
        let runner_root = tempfile::tempdir().unwrap();
        crate::create(
            &serde_json::json!({"id":RUNNER,"kind":"local","workspace_root":runner_root.path()})
                .to_string(),
            false,
        )
        .unwrap();
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| homeboy_test_support::git::run(repo.path(), args);
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Homeboy Test"]);
        git(&["config", "user.email", "test@homeboy.invalid"]);
        for (name, content) in [
            ("content", "candidate"),
            (".gitignore", "/deps/\n/ignored/\n"),
            ("project.json", "{}"),
            ("fixture.lock", "lock"),
            ("homeboy.json", "{\"id\":\"fixture\"}"),
        ] {
            fs::write(repo.path().join(name), content).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "candidate"]);
        let adapters = home.join(".config/homeboy/extensions/dependency-adapters");
        fs::create_dir_all(&adapters).unwrap();
        fs::write(adapters.join("index.json"), r#"{"schema":"homeboy-extension/dependency-adapter-index/v1","manifests":[{"id":"fixture","ecosystem":"fixture","path":"fixture.json"}]}"#).unwrap();
        let install = home.join("fixture-install");
        homeboy_test_support::write_executable(&install, "#!/bin/sh\nif test \"$1\" = --version; then echo fixture-1; exit 0; fi\nset -eu\nmkdir -p deps ignored\nprintf installed > deps/marker\nprintf setup > 'ignored/from setup'\ntouch 'ignored/setup\nnewline'\ntouch \"$HOME/.setup-marker\" \"$XDG_CONFIG_HOME/setup-marker\"\n", 0o755).unwrap();
        Self::write_install_command(home, install.to_str().unwrap());
        let request = serde_json::from_value(serde_json::json!({
            "schema":"homeboy/agent-task-lab-gate-request/v2", "runner_id":RUNNER,
            "candidate":homeboy_agents::agent_task_promotion::candidate_fingerprint(repo.path().to_str().unwrap()).unwrap(),
            "index":1,"argv":["sh","-c","true"],"label":"first","visibility":"visible","reveal_policy":"full_evidence",
            "environment":{"hydrate_dependencies":true,"hydrate_rust_cache":false,"isolate_home":true,"isolate_xdg":true},
            "package_artifacts":[],"timeout_seconds":30,"no_progress_timeout_seconds":30,
        })).unwrap();
        Self {
            repo,
            _runner_root: runner_root,
            request,
        }
    }

    fn write_install_command(home: &Path, command: &str) {
        fs::write(home.join(".config/homeboy/extensions/dependency-adapters/fixture.json"), serde_json::json!({
            "schema":"homeboy-extension/dependency-adapter-manifest/v1", "id":"fixture", "version":1, "ecosystem":"fixture",
            "project_signals":{"root_files":["project.json"]}, "lockfile_priority":["fixture.lock"],
            "package_managers":[{"id":"fixture", "outputs":[{"path":"deps","kind":"directory"}],
                "selection":{"priority":1,"files":["fixture.lock"],"search":"upward"},
                "commands":{"install":{"command":command,"requires_lockfile":true}}}]
        }).to_string()).unwrap();
    }

    /// Run the receiver in-process; native SSH admission and receipt download
    /// are covered by the transport's native and settlement tests.
    fn gate(&self, index: usize, command: &str) -> (PathBuf, PathBuf, LabGateReceipt) {
        self.gate_with_label(index, &format!("gate-{index}"), command)
    }

    fn gate_with_label(
        &self,
        index: usize,
        label: &str,
        command: &str,
    ) -> (PathBuf, PathBuf, LabGateReceipt) {
        let mut request = self.request.clone();
        request.index = index;
        request.label = label.to_string();
        request.argv = vec!["sh".into(), "-c".into(), command.into()];
        let tmp = tempfile::tempdir().unwrap();
        let run_id = format!("{COOK}-{index}");
        let mut setup = AttemptSetup::take(&request).unwrap();
        let mut resources = select_gate_resources(
            &request,
            tmp.path(),
            &run_id,
            Some(&mut setup),
            &|_| Ok(crate::WorkspaceControl::default()),
            |_| Ok(()),
        )
        .unwrap();
        let (mut candidate, reused, skip_hydration) = select_candidate_workspace(
            &request,
            self.repo.path(),
            &run_id,
            &crate::WorkspaceControl::default(),
            Some(&mut setup),
        )
        .unwrap();
        let resource_path = PathBuf::from(&resources.workspace.sync.remote_path);
        let candidate_path = PathBuf::from(&candidate.workspace.sync.remote_path);
        let plan =
            (!skip_hydration).then(|| setup.dependency_plan(self.repo.path(), &request).unwrap());
        let job_id = uuid::Uuid::new_v4().to_string();
        let context =
            homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
                Some(&run_id),
                RUNNER,
                &job_id,
                "homeboy",
                "reservation",
            )
            .unwrap();
        resources.workspace.admitted(&job_id, None);
        candidate.workspace.admitted(&job_id, None);
        let receipt = {
            let _hydration = skip_hydration.then(|| {
                homeboy_core::test_support::EnvVarGuard::set(
                    placement::LAB_GATE_REUSED_DEPENDENCY_ROOTS_ENV,
                    serde_json::to_string(&candidate.prepared_dependency_roots().unwrap()).unwrap(),
                )
            });
            let _capture = setup
                .should_capture_setup_paths(&request, reused, skip_hydration)
                .then(|| {
                    homeboy_core::test_support::EnvVarGuard::set(
                        placement::LAB_GATE_CAPTURE_SETUP_PATHS_ENV,
                        "1",
                    )
                });
            placement::execute_with_context(request.clone(), &candidate_path, &context).unwrap()
        };
        resources
            .workspace
            .terminal(crate::WorkspaceTerminalOutcome::Success);
        candidate
            .workspace
            .terminal(crate::WorkspaceTerminalOutcome::Success);
        setup.resources = Some(resources);
        setup.settle_candidate(&request, candidate, &receipt, plan, skip_hydration);
        setup.put();
        (resource_path, candidate_path, receipt)
    }
}

fn observe_reuse() -> homeboy_core::observation::ObservationStore {
    let store = homeboy_core::observation::ObservationStore::open_initialized().unwrap();
    store
        .start_run_with_id(
            homeboy_core::observation::NewRunRecordBuilder::new("agent_task").build(),
            COOK.to_string(),
        )
        .unwrap();
    store
}

fn assert_last_reuse(
    store: &homeboy_core::observation::ObservationStore,
    expected: serde_json::Value,
) {
    let events = store
        .durable_control_plane_events(
            &homeboy_control_plane_contract::RunId::new(COOK).unwrap(),
            GATE_WORKSPACE_REUSE_EVENT_KIND,
        )
        .unwrap();
    assert_eq!(events.last().unwrap().data, expected);
}

#[test]
fn gates_of_one_attempt_share_one_setup() {
    crate::test_support::with_isolated_home(|home| {
        let fixture = Fixture::new(home.path());
        let store = observe_reuse();
        let _observations = homeboy_core::observation::phase_context::for_run(&store, COOK);
        let owner = NativeLabGateTransport.setup_scope();
        let (resources, candidate, first) = fixture.gate(
            1,
            "test -f deps/marker && test -f 'ignored/from setup' && \
             test ! -e \"$HOME/.setup-marker\" && test ! -e \"$XDG_CONFIG_HOME/setup-marker\" && \
             touch ignored/from-first 'ignored/gate\nnewline' && ln -s \"$HOME\" ignored/link",
        );
        assert_eq!(
            first.report.status,
            AgentTaskGateStatus::Succeeded,
            "{first:?}"
        );
        assert_eq!(first.setup.len(), 1);
        // Gate 1 only added ignored entries inside a setup directory. Its
        // changed directory timestamps must not prevent reuse and cleanup.
        assert!(candidate.join("ignored/from-first").exists());
        let (second_resources, second_candidate, second) = fixture.gate(
            2,
            "test -f deps/marker && test -f 'ignored/from setup' && test -f 'ignored/setup\nnewline' && \
             test ! -e ignored/from-first && test ! -e 'ignored/gate\nnewline' && test ! -L ignored/link && \
             printf '%s' \"$HOMEBOY_PREPARED_DEPENDENCY_ROOTS\"",
        );
        assert_eq!(
            second.report.status,
            AgentTaskGateStatus::Succeeded,
            "{second:?}"
        );
        assert!(second.setup.is_empty(), "the second gate hydrated again");
        assert_eq!(
            serde_json::from_str::<Vec<(PathBuf, String)>>(&second.report.stdout).unwrap(),
            vec![(
                candidate.canonicalize().unwrap(),
                first.setup[0].provider_id.clone()
            )],
        );
        assert_eq!(resources, second_resources, "transferred resources again");
        assert_eq!(
            candidate, second_candidate,
            "materialized the candidate again"
        );
        assert_last_reuse(
            &store,
            serde_json::json!({"gate":"gate-2","outcome":"reused"}),
        );
        drop(owner);
        assert!(!resources.exists() && !candidate.exists());
    });
}

#[test]
fn a_pnpm_workspace_is_reused_by_the_next_gate() {
    crate::test_support::with_isolated_home(|home| {
        let mut fixture = Fixture::new(home.path());
        let root = fixture.repo.path();
        fs::remove_file(root.join("project.json")).unwrap();
        fs::create_dir_all(root.join("packages/a")).unwrap();
        let adapter: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../extensions/dependency-adapters/examples/nodejs.json"
        ))
        .unwrap();
        fs::write(
            root.join("homeboy.json"),
            serde_json::json!({"id":"fixture", "deps":adapter}).to_string(),
        )
        .unwrap();
        for (file, contents) in [
            (".gitignore", "node_modules/\n/generated/\n"),
            (
                "package.json",
                r#"{"name":"fixture","dependencies":{"dep":"1.0.0"},"scripts":{"postinstall":"generate"}}"#,
            ),
            ("packages/a/package.json", r#"{"name":"a"}"#),
            ("pnpm-workspace.yaml", "packages: ['packages/*']\n"),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ] {
            fs::write(root.join(file), contents).unwrap();
        }
        let bin = tempfile::tempdir().unwrap();
        for (name, script) in [
            ("node", "#!/bin/sh\necho v24.0.0\n"),
            (
                "pnpm",
                r#"#!/bin/sh
set -eu
case "$*" in
    --version) echo 10.0.0 ;;
    'install --frozen-lockfile')
        mkdir -p node_modules packages/a/node_modules generated
        printf installed > node_modules/dep
        ln -s ../../../node_modules/dep packages/a/node_modules/dep
        printf generated > generated/client
        ;;
    *) exit 64 ;;
esac
"#,
            ),
        ] {
            homeboy_test_support::write_executable(bin.path().join(name), script, 0o755).unwrap();
        }
        let _path = homeboy_core::test_support::EnvVarGuard::set(
            "PATH",
            format!(
                "{}:{}",
                bin.path().display(),
                std::env::var("PATH").unwrap()
            ),
        );
        homeboy_test_support::git::run(root, &["add", "-A"]);
        homeboy_test_support::git::run(root, &["commit", "-qm", "pnpm workspace"]);
        fixture.request.candidate =
            homeboy_agents::agent_task_promotion::candidate_fingerprint(root.to_str().unwrap())
                .unwrap();

        let store = observe_reuse();
        let _observations = homeboy_core::observation::phase_context::for_run(&store, COOK);
        let _owner = NativeLabGateTransport.setup_scope();
        let command = "test -f packages/a/node_modules/dep && test -f generated/client";
        let (_, candidate, first) = fixture.gate(1, command);
        assert_eq!(
            first.report.status,
            AgentTaskGateStatus::Succeeded,
            "{first:?}"
        );
        assert_eq!(first.setup.len(), 1);
        assert_eq!(first.setup[0].provider_id, "pnpm");
        let (_, next_candidate, second) = fixture.gate(2, command);
        assert_eq!(
            second.report.status,
            AgentTaskGateStatus::Succeeded,
            "{second:?}"
        );
        assert_eq!(candidate, next_candidate);
        assert!(second.setup.is_empty(), "the second gate hydrated again");
        assert_last_reuse(
            &store,
            serde_json::json!({"gate":"gate-2","outcome":"reused"}),
        );
    });
}

#[test]
fn gates_of_one_attempt_resolve_each_dependency_root_once() {
    use homeboy_agents::agent_task_promotion::candidate_fingerprint;
    use homeboy_core::deps::dependency_install_plan_resolutions;

    crate::test_support::with_isolated_home(|home| {
        let fixture = Fixture::new(home.path());
        let repo = fixture.repo.path().canonicalize().unwrap();
        for name in ["shared", "first-only", "second-only"] {
            let folder = repo.join(name);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("project.json"), "{}").unwrap();
            fs::write(folder.join("fixture.lock"), "lock").unwrap();
        }
        let mut request = fixture.request.clone();
        let fingerprint = || candidate_fingerprint(repo.to_str().unwrap()).unwrap();
        request.candidate = fingerprint();
        let _owner = NativeLabGateTransport.setup_scope();
        let plan = |request: &LabGateRequest| {
            let mut setup = AttemptSetup::take(request).unwrap();
            let plan = setup.dependency_plan(&repo, request).unwrap();
            setup.put();
            plan.into_iter()
                .map(|step| step.workspace_relative_root)
                .collect::<Vec<_>>()
        };
        request.argv[2] = "cd shared; cd ../first-only".into();
        assert_eq!(plan(&request), ["", "first-only", "shared"]);
        request.argv[2] = "cd shared; cd ../second-only".into();
        assert_eq!(plan(&request), ["", "second-only", "shared"]);
        for name in ["", "shared", "first-only", "second-only"] {
            assert_eq!(
                dependency_install_plan_resolutions(&repo.join(name)),
                1,
                "{name}"
            );
        }
        fs::write(repo.join("shared/fixture.lock"), "changed").unwrap();
        request.candidate = fingerprint();
        assert_eq!(plan(&request), ["", "second-only", "shared"]);
        assert_eq!(dependency_install_plan_resolutions(&repo.join("shared")), 2);
    });
}

#[test]
fn extension_update_between_gates_keeps_the_shared_setup() {
    gate_across_extension_update(false);
}

#[test]
fn extension_update_that_changes_the_plan_rejects_the_shared_setup() {
    gate_across_extension_update(true);
}

fn gate_across_extension_update(changes_plan: bool) {
    crate::test_support::with_isolated_home(|home| {
        let mut fixture = Fixture::new(home.path());
        fixture.request.environment.extension_sources = vec![AgentTaskGateExtensionSource {
            id: "dependency-adapters".into(),
            source: "https://example.invalid/dependency-adapters.git".into(),
            revision: Some("1".repeat(40)),
        }];
        let store = observe_reuse();
        let _observations = homeboy_core::observation::phase_context::for_run(&store, COOK);
        let _owner = NativeLabGateTransport.setup_scope();
        let command = "test -f deps/marker";
        let (_, candidate, first) = fixture.gate(1, command);
        assert_eq!(
            first.report.status,
            AgentTaskGateStatus::Succeeded,
            "{first:?}"
        );
        assert_eq!(first.setup.len(), 1);

        fixture.request.environment.extension_sources[0].revision = Some("2".repeat(40));
        if changes_plan {
            // Change the install invocation, not the checkout or root. The
            // second gate must resolve the same root under the new memo key.
            Fixture::write_install_command(
                home.path(),
                &format!("{} updated", home.path().join("fixture-install").display()),
            );
        }
        let (_, next_candidate, second) = fixture.gate(2, command);
        assert_eq!(
            second.report.status,
            AgentTaskGateStatus::Succeeded,
            "{second:?}"
        );
        if changes_plan {
            assert_last_reuse(
                &store,
                serde_json::json!({"gate":"gate-2","outcome":"rejected","reason":"dependency_plan_changed"}),
            );
            assert_ne!(candidate, next_candidate);
            assert_eq!(second.setup.len(), 1);
        } else {
            assert_last_reuse(
                &store,
                serde_json::json!({"gate":"gate-2","outcome":"reused"}),
            );
            assert_eq!(candidate, next_candidate);
            assert!(second.setup.is_empty(), "the second gate hydrated again");
        }
    });
}

#[test]
fn lint_gate_shares_setup_when_its_base_is_the_cook_base() {
    crate::test_support::with_isolated_home(|home| {
        let mut fixture = Fixture::new(home.path());
        let git = |args: &[&str]| homeboy_test_support::git::output(fixture.repo.path(), args);
        let ancestor = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "--detach"]);
        git(&["commit", "--allow-empty", "-qm", "diverged Cook base"]);
        let diverged = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "main"]);
        git(&["commit", "--allow-empty", "-qm", "after Cook base"]);
        fixture.request.candidate = homeboy_agents::agent_task_promotion::candidate_fingerprint(
            fixture.repo.path().to_str().unwrap(),
        )
        .unwrap();
        let store = observe_reuse();
        let _observations = homeboy_core::observation::phase_context::for_run(&store, COOK);
        // A diverged base requires snapshot sync and is not included in HEAD's history.
        for base in [ancestor, diverged] {
            fixture.request.environment.base_ref = Some(
                serde_json::from_value(serde_json::json!({"branch":"main", "sha":base})).unwrap(),
            );
            let lint = format!("HOMEBOY_LINT_BASE={base} homeboy review lint");
            let command = format!("git cat-file -e '{base}^{{commit}}' && test -f deps/marker");
            let plain = "plain gate";
            for [first_label, second_label] in [[lint.as_str(), plain], [plain, lint.as_str()]] {
                let _owner = NativeLabGateTransport.setup_scope();
                let (_, candidate, first) = fixture.gate_with_label(1, first_label, &command);
                assert_eq!(
                    first.report.status,
                    AgentTaskGateStatus::Succeeded,
                    "{first:?}"
                );
                assert_eq!(first.setup.len(), 1);
                let (_, next_candidate, second) =
                    fixture.gate_with_label(2, second_label, &command);
                assert_eq!(
                    second.report.status,
                    AgentTaskGateStatus::Succeeded,
                    "{second:?}"
                );
                assert_last_reuse(
                    &store,
                    serde_json::json!({"gate":second_label,"outcome":"reused"}),
                );
                assert_eq!(candidate, next_candidate);
                assert!(second.setup.is_empty(), "the second gate hydrated again");
            }
        }
    });
}

#[test]
fn missing_ignored_setup_path_requires_fresh_hydration() {
    crate::test_support::with_isolated_home(|home| {
        let fixture = Fixture::new(home.path());
        let store = observe_reuse();
        let _observations = homeboy_core::observation::phase_context::for_run(&store, COOK);
        let _owner = NativeLabGateTransport.setup_scope();
        let (resources, candidate, first) = fixture.gate(1, "rm 'ignored/from setup'");
        assert_eq!(
            first.report.status,
            AgentTaskGateStatus::Succeeded,
            "{first:?}"
        );
        // Fresh hydration can restore declared outputs from the runner cache.
        let (next_resources, next_candidate, next) = fixture.gate(2, "test -f deps/marker");
        assert_eq!(
            next.report.status,
            AgentTaskGateStatus::Succeeded,
            "{next:?}"
        );
        assert_eq!(next.setup.len(), 1);
        assert_eq!(resources, next_resources);
        assert_ne!(candidate, next_candidate);
        assert!(!candidate.exists());
        assert_last_reuse(
            &store,
            serde_json::json!({"gate":"gate-2","outcome":"rejected","reason":"setup_paths_missing"}),
        );
    });
}

#[test]
fn overwritten_setup_path_requires_fresh_hydration() {
    crate::test_support::with_isolated_home(|home| {
        let fixture = Fixture::new(home.path());
        let store = observe_reuse();
        let _observations = homeboy_core::observation::phase_context::for_run(&store, COOK);
        let _owner = NativeLabGateTransport.setup_scope();
        let (resources, candidate, first) = fixture.gate(1, "printf overwritten > deps/marker");
        assert_eq!(
            first.report.status,
            AgentTaskGateStatus::Succeeded,
            "{first:?}"
        );
        assert_eq!(first.setup.len(), 1);
        let (next_resources, next_candidate, next) =
            fixture.gate(2, "test \"$(cat deps/marker)\" = installed");
        assert_last_reuse(
            &store,
            serde_json::json!({"gate":"gate-2","outcome":"rejected","reason":"setup_paths_changed"}),
        );
        assert_eq!(
            next.report.status,
            AgentTaskGateStatus::Succeeded,
            "{next:?}"
        );
        assert_eq!(next.setup.len(), 1);
        assert_eq!(resources, next_resources);
        assert_ne!(candidate, next_candidate);
        assert!(!candidate.exists());
    });
}

#[test]
fn incompatible_lint_base_does_not_replace_shared_candidate() {
    crate::test_support::with_isolated_home(|home| {
        let mut fixture = Fixture::new(home.path());
        let git = |args: &[&str]| homeboy_test_support::git::output(fixture.repo.path(), args);
        git(&["checkout", "--detach"]);
        git(&["commit", "--allow-empty", "-qm", "lint-only base"]);
        let lint_base = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "main"]);
        fixture.request.environment.base_ref = Some(
            serde_json::from_value(serde_json::json!({"branch":"main", "sha":"1".repeat(40)}))
                .unwrap(),
        );
        let store = observe_reuse();
        let _observations = homeboy_core::observation::phase_context::for_run(&store, COOK);
        let owner = NativeLabGateTransport.setup_scope();
        let (resources, candidate, first) = fixture.gate(1, "true");
        assert_eq!(
            first.report.status,
            AgentTaskGateStatus::Succeeded,
            "{first:?}"
        );
        let label = format!("HOMEBOY_LINT_BASE={lint_base} homeboy review lint");
        let command = format!("git cat-file -e '{lint_base}^{{commit}}' && test -f deps/marker");
        let (lint_resources, lint_candidate, lint) = fixture.gate_with_label(2, &label, &command);
        assert_eq!(
            lint.report.status,
            AgentTaskGateStatus::Succeeded,
            "{lint:?}"
        );
        assert_eq!(lint.setup.len(), 1);
        assert_eq!(resources, lint_resources);
        assert_ne!(candidate, lint_candidate);
        assert!(!lint_candidate.exists());
        assert!(candidate.exists());
        assert_last_reuse(
            &store,
            serde_json::json!({"gate":label,"outcome":"rejected","reason":"different_sync_options"}),
        );
        let (last_resources, last_candidate, last) =
            fixture.gate(3, "test -f 'ignored/from setup'");
        assert_eq!(
            last.report.status,
            AgentTaskGateStatus::Succeeded,
            "{last:?}"
        );
        assert!(last.setup.is_empty());
        assert_eq!(resources, last_resources);
        assert_eq!(candidate, last_candidate);
        assert_last_reuse(
            &store,
            serde_json::json!({"gate":"gate-3","outcome":"reused"}),
        );
        drop(owner);
        assert!(!resources.exists() && !candidate.exists());
    });
}

#[test]
fn tracked_mutation_gets_a_fresh_candidate_and_error_releases_setup() {
    crate::test_support::with_isolated_home(|home| {
        let fixture = Fixture::new(home.path());
        let mut paths = None;
        let result = (|| -> Result<()> {
            let _owner = NativeLabGateTransport.setup_scope();
            let (resources, dirty, first) = fixture.gate(1, "printf changed > content");
            assert_eq!(first.report.status, AgentTaskGateStatus::Failed);
            let (next_resources, clean, second) =
                fixture.gate(2, "test \"$(cat content)\" = candidate");
            assert_eq!(
                second.report.status,
                AgentTaskGateStatus::Succeeded,
                "{second:?}"
            );
            assert_ne!(dirty, clean);
            assert!(!dirty.exists());
            assert_eq!(resources, next_resources);
            paths = Some((resources, clean));
            Err(Error::internal_unexpected(
                "fixture aborts the gate list".to_string(),
            ))
        })();
        assert!(result.is_err());
        let (resources, candidate) = paths.unwrap();
        assert!(!resources.exists() && !candidate.exists());
    });
}
