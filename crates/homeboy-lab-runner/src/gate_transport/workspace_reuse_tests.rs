//! A Lab gate on the runner that produced its candidate runs in the agent
//! stage's workspace, and falls back to a fresh materialization with the
//! recorded reason when that workspace is gone or does not verify (#20749).

use super::workspace_reuse::{select_candidate_workspace, AgentStageWorkspace};
use super::*;
use homeboy_control_plane_contract::cook_summary::GATE_WORKSPACE_REUSE_EVENT_KIND;
use homeboy_engine_primitives::phase_timing::{replace_sink, PhaseSpan};
use std::fs;
use std::sync::Mutex;

const RUNNER: &str = "lab-local-gate-workspace-reuse";
const COOK: &str = "lab-gate-workspace-reuse-cook";

struct Fixture {
    runner_root: tempfile::TempDir,
    controller: tempfile::TempDir,
    observations: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            runner_root: tempfile::tempdir().unwrap(),
            controller: tempfile::tempdir().unwrap(),
            observations: tempfile::tempdir().unwrap(),
        };
        crate::create(
            &format!(
                r#"{{"id":"{RUNNER}","kind":"local","workspace_root":"{}"}}"#,
                fixture.runner_root.path().display()
            ),
            false,
        )
        .expect("create runner");
        let repo = fixture.repo();
        let git = |args: &[&str]| homeboy_test_support::git::run(repo, args);
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Homeboy Test"]);
        git(&["config", "user.email", "test@homeboy.invalid"]);
        fs::write(repo.join("content"), "baseline").unwrap();
        fs::write(repo.join(".gitignore"), "vendor/\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write(repo.join("content"), "candidate").unwrap();
        git(&["commit", "-qam", "candidate"]);
        fixture
    }

    fn repo(&self) -> &Path {
        self.controller.path()
    }

    /// The workspace the agent stage materialized and produced the candidate in.
    fn agent_workspace(&self) -> AgentStageWorkspace {
        let (synced, _) = crate::sync_workspace(
            RUNNER,
            crate::RunnerWorkspaceSyncOptions {
                path: self.repo().display().to_string(),
                mode: crate::RunnerWorkspaceSyncMode::SnapshotGit,
                run_isolation_token: Some(COOK.to_string()),
                ..Default::default()
            },
            &crate::WorkspaceControl::default(),
        )
        .expect("agent stage workspace");
        // Hydrated, ignored dependency output is not candidate content.
        let vendor = Path::new(&synced.remote_path).join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        fs::write(vendor.join("autoload.php"), "<?php").unwrap();
        AgentStageWorkspace {
            runner_id: RUNNER.to_string(),
            remote_path: synced.remote_path,
        }
    }

    fn request(&self) -> LabGateRequest {
        let candidate = homeboy_agents::agent_task_promotion::candidate_fingerprint(
            self.repo().to_str().unwrap(),
        )
        .unwrap();
        let base =
            homeboy_core::git::run_git_trimmed(self.repo(), &["rev-parse", "HEAD~1"]).unwrap();
        serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-lab-gate-request/v2",
            "runner_id": RUNNER, "candidate": candidate, "index": 0,
            "argv": ["php", "-l", "content"],
            "label": "lint", "visibility": "visible", "reveal_policy": "full_evidence",
            "environment": {"base_ref": {"branch": "main", "sha": base}, "hydrate_dependencies": false},
            "package_artifacts": [], "timeout_seconds": 30, "no_progress_timeout_seconds": 30,
        }))
        .unwrap()
    }

    /// Select the gate's workspace inside the Cook's observation scope and
    /// return whether it was reused, the recorded decision, and the spans.
    fn select(
        &self,
        agent: Option<AgentStageWorkspace>,
    ) -> (bool, serde_json::Value, Vec<PhaseSpan>) {
        let store = homeboy_core::observation::ObservationStore::open_initialized_at(
            self.observations.path().join("observations.sqlite"),
        )
        .unwrap();
        if store.get_run(COOK).unwrap().is_none() {
            store
                .start_run_with_id(
                    homeboy_core::observation::NewRunRecordBuilder::new("agent_task").build(),
                    COOK.to_string(),
                )
                .unwrap();
        }
        let spans = Arc::new(Mutex::new(Vec::new()));
        let captured = spans.clone();
        let reused = {
            let _scope = homeboy_core::observation::phase_context::for_run(&store, COOK);
            let previous = replace_sink(Some(Arc::new(move |span: &PhaseSpan| {
                captured.lock().unwrap().push(span.clone());
            })));
            let (workspace, decision) = select_candidate_workspace(
                &self.request(),
                self.repo(),
                COOK,
                &crate::WorkspaceControl::default(),
                agent,
            )
            .expect("gate workspace");
            replace_sink(previous);
            assert!(decision.is_some());
            workspace.is_reused()
        };
        let run = homeboy_control_plane_contract::RunId::new(COOK).unwrap();
        let recorded = store
            .durable_control_plane_events(&run, GATE_WORKSPACE_REUSE_EVENT_KIND)
            .unwrap()
            .pop()
            .expect("recorded gate.workspace_reuse")
            .data;
        let spans = spans.lock().unwrap().clone();
        (reused, recorded, spans)
    }
}

fn materialized(spans: &[PhaseSpan], phase: &str) -> bool {
    spans
        .iter()
        .any(|span| span.id == format!("gate.lab.materialize.{phase}"))
}

#[test]
fn same_runner_gate_reuses_the_verified_agent_workspace() {
    crate::test_support::with_isolated_home(|_| {
        let fixture = Fixture::new();
        let agent = fixture.agent_workspace();

        let (reused, recorded, spans) = fixture.select(Some(agent));

        assert!(reused);
        assert_eq!(
            recorded,
            serde_json::json!({"gate": "lint", "outcome": "reused"})
        );
        assert!(!materialized(&spans, "transfer"));
        assert!(!materialized(&spans, "dependency_hydration"));
        assert!(materialized(&spans, "workspace_reuse"));
    });
}

#[test]
fn missing_or_unverified_agent_workspace_falls_back_with_its_reason() {
    crate::test_support::with_isolated_home(|_| {
        let fixture = Fixture::new();

        let (reused, recorded, spans) = fixture.select(None);
        assert!(!reused);
        assert_eq!(recorded["reason"], "no_agent_workspace");
        assert!(materialized(&spans, "transfer"));

        let gone = fixture.agent_workspace();
        fs::remove_dir_all(&gone.remote_path).unwrap();
        let (reused, recorded, _) = fixture.select(Some(gone));
        assert!(!reused);
        assert_eq!(recorded["outcome"], "rejected");
        assert_eq!(recorded["reason"], "workspace_missing");

        let dirty = fixture.agent_workspace();
        fs::write(Path::new(&dirty.remote_path).join("content"), "edited").unwrap();
        let (reused, recorded, spans) = fixture.select(Some(dirty));
        assert!(!reused);
        assert_eq!(recorded["reason"], "dirty");
        assert!(materialized(&spans, "transfer"));

        let elsewhere = AgentStageWorkspace {
            runner_id: "another-runner".to_string(),
            ..fixture.agent_workspace()
        };
        let (reused, recorded, _) = fixture.select(Some(elsewhere));
        assert!(!reused);
        assert_eq!(recorded["reason"], "different_runner");
    });
}
