//! Exercise attempt setup with real local snapshots and runner-side gate execution.
use super::workspace_reuse::{select_candidate_workspace, AttemptSetup};
use super::*;
use homeboy_agents::agent_task_gate::{placement, AgentTaskGateStatus};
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
        homeboy_test_support::write_executable(&install, "#!/bin/sh\nif test \"$1\" = --version; then echo fixture-1; exit 0; fi\nmkdir -p deps && printf installed > deps/marker\n", 0o755).unwrap();
        fs::write(adapters.join("fixture.json"), serde_json::json!({
            "schema":"homeboy-extension/dependency-adapter-manifest/v1", "id":"fixture", "version":1, "ecosystem":"fixture",
            "project_signals":{"root_files":["project.json"]}, "lockfile_priority":["fixture.lock"],
            "package_managers":[{"id":"fixture", "outputs":[{"path":"deps","kind":"directory"}],
                "selection":{"priority":1,"files":["fixture.lock"],"search":"upward"},
                "commands":{"install":{"command":install,"requires_lockfile":true}}}]
        }).to_string()).unwrap();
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

    /// Run the receiver in-process; native SSH admission and receipt download
    /// are covered by the transport's native and settlement tests.
    fn gate(&self, index: usize, command: &str) -> (PathBuf, PathBuf, LabGateReceipt) {
        let mut request = self.request.clone();
        request.index = index;
        request.label = format!("gate-{index}");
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
        let (mut candidate, _, skip_hydration) = select_candidate_workspace(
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
            (!skip_hydration).then(|| workspace_reuse::plan(self.repo.path(), &request).unwrap());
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
            let _hydration = homeboy_core::test_support::EnvVarGuard::set(
                placement::LAB_GATE_REUSED_WORKSPACE_ENV,
                if skip_hydration { "1" } else { "0" },
            );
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

#[test]
fn gates_of_one_attempt_share_one_setup() {
    crate::test_support::with_isolated_home(|home| {
        let fixture = Fixture::new(home.path());
        let store = homeboy_core::observation::ObservationStore::open_initialized().unwrap();
        store
            .start_run_with_id(
                homeboy_core::observation::NewRunRecordBuilder::new("agent_task").build(),
                COOK.to_string(),
            )
            .unwrap();
        let _observations = homeboy_core::observation::phase_context::for_run(&store, COOK);
        let owner = NativeLabGateTransport.setup_scope();
        let (resources, candidate, first) = fixture.gate(
            1,
            "test -f deps/marker && mkdir ignored && touch ignored/from-first",
        );
        assert_eq!(
            first.report.status,
            AgentTaskGateStatus::Succeeded,
            "{first:?}"
        );
        assert_eq!(first.setup.len(), 1);
        assert!(candidate.join("ignored/from-first").exists());
        let (second_resources, second_candidate, second) =
            fixture.gate(2, "test -f deps/marker && test ! -e ignored/from-first");
        assert_eq!(
            second.report.status,
            AgentTaskGateStatus::Succeeded,
            "{second:?}"
        );
        assert!(second.setup.is_empty(), "the second gate hydrated again");
        assert_eq!(resources, second_resources, "transferred resources again");
        assert_eq!(
            candidate, second_candidate,
            "materialized the candidate again"
        );
        let events = store
            .durable_control_plane_events(
                &homeboy_control_plane_contract::RunId::new(COOK).unwrap(),
                GATE_WORKSPACE_REUSE_EVENT_KIND,
            )
            .unwrap();
        assert_eq!(
            events.last().unwrap().data,
            serde_json::json!({"gate":"gate-2","outcome":"reused"})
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
