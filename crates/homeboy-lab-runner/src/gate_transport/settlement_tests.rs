//! Settlement and adoption verify a gate's receipt against the extension
//! closure sealed at submission, never the controller's live extension
//! directories, which `homeboy upgrade` may rewrite while the gate waits in
//! the Lab queue (#20098).

use super::*;
use homeboy_agents::agent_task_gate::*;
use std::fs;

// The co-located host runner transfers files locally, like the Lab host does.
const RUNNER: &str = crate::host_runner::ID;
const RUN_ID: &str = "lab-gate-settlement-owner";

struct Fixture {
    _dirs: Vec<tempfile::TempDir>,
    runner_root: std::path::PathBuf,
    controller: std::path::PathBuf,
    extension: std::path::PathBuf,
    request: LabGateRequest,
    sealed_provenance: Vec<AgentTaskGateExtensionInputProvenance>,
    receipt: LabGateReceipt,
    job_id: String,
}

fn fixture() -> Fixture {
    let runner_root = tempfile::tempdir().unwrap();
    let controller = tempfile::tempdir().unwrap();
    let candidate = tempfile::tempdir().unwrap();
    crate::create(
        &format!(
            r#"{{"id":"{RUNNER}","kind":"local","workspace_root":"{}"}}"#,
            runner_root.path().display()
        ),
        false,
    )
    .unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.name", "Fixture"],
        vec!["config", "user.email", "fixture@example.invalid"],
    ] {
        homeboy_test_support::git::run(candidate.path(), &args);
    }
    fs::write(candidate.path().join("candidate.txt"), "candidate\n").unwrap();
    homeboy_test_support::git::run(candidate.path(), &["add", "."]);
    homeboy_test_support::git::run(candidate.path(), &["commit", "-qm", "candidate"]);

    let extension = controller.path().join("extensions/fixture");
    fs::create_dir_all(&extension).unwrap();
    fs::write(extension.join("fixture.json"), r#"{"id":"fixture"}"#).unwrap();
    let request = LabGateRequest {
        schema: placement::LabGateRequestSchema::V2,
        preflight_only: false,
        toolchains: vec![],
        runner_id: RUNNER.to_string(),
        candidate: homeboy_agents::agent_task_promotion::candidate_fingerprint(
            &candidate.path().display().to_string(),
        )
        .unwrap(),
        index: 1,
        argv: vec!["sh".into(), "-c".into(), "printf executed".into()],
        label: "candidate gate".to_string(),
        visibility: AgentTaskGateVisibility::Visible,
        reveal_policy: AgentTaskGateRevealPolicy::FullEvidence,
        environment: AgentTaskGateEnvironmentPolicy {
            hydrate_rust_cache: false,
            mode: AgentTaskGateEnvironmentMode::Inherit,
            extension_inputs: vec![AgentTaskGateExtensionInput {
                id: "fixture".to_string(),
                source: extension.display().to_string(),
                identity: None,
                sealed_manifest: None,
            }],
            ..Default::default()
        },
        required_environment_features: vec![],
        package_artifacts: vec![],
        declared_plan: None,
        timeout_seconds: 30,
        no_progress_timeout_seconds: 30,
        candidate_subpath: None,
    };
    let sealed_provenance = placement::seal_extension_resources_with_features(
        &controller.path().join("sealed"),
        &request.environment.extension_inputs,
    )
    .unwrap()
    .provenance;
    let job_id = uuid::Uuid::new_v4().to_string();
    let context =
        homeboy_core::runner_job_execution_context::RunnerJobExecutionContext::direct_daemon(
            Some(RUN_ID),
            RUNNER,
            &job_id,
            "homeboy",
            "reservation",
        )
        .unwrap();
    let receipt = placement::execute_with_context(request.clone(), candidate.path(), &context)
        .expect("runner executes the sealed package");
    assert_eq!(
        receipt.report.status,
        AgentTaskGateStatus::Succeeded,
        "{receipt:?}"
    );
    Fixture {
        runner_root: runner_root.path().to_path_buf(),
        controller: controller.path().to_path_buf(),
        extension,
        request,
        sealed_provenance,
        receipt,
        job_id,
        _dirs: vec![runner_root, controller, candidate],
    }
}

impl Fixture {
    /// Place `receipt` on the runner and return the terminal daemon record
    /// pointing at it, as gate-execute leaves them.
    fn finished_job(
        &self,
        receipt: &LabGateReceipt,
        name: &str,
    ) -> (String, crate::execution::DaemonTerminalObservation) {
        // Each reader records its receipt under its own durable evidence run.
        homeboy_agents::agent_task_lifecycle::record_runner_exec_job_identity(
            name,
            RUNNER,
            &self.job_id,
            &self.runner_root.display().to_string(),
            &["homeboy".to_string()],
        )
        .unwrap();
        let bytes = serde_json::to_vec(receipt).unwrap();
        let receipt_file = self.runner_root.join(format!("{name}-receipt.json"));
        fs::write(&receipt_file, &bytes).unwrap();
        let location = serde_json::json!({
            "schema": "homeboy/lab-gate-receipt-location/v1",
            "sha256": homeboy_engine_primitives::content_hash::sha256_hex(&bytes),
        });
        let terminal = crate::execution::DaemonTerminalObservation {
            job: serde_json::from_value(serde_json::json!({
                "id": self.job_id, "operation": "gate", "status": "succeeded",
                "target_runner_id": RUNNER,
                "created_at_ms": 0, "updated_at_ms": 0, "event_count": 1,
            }))
            .unwrap(),
            events: vec![serde_json::from_value(serde_json::json!({
                "sequence": 1, "job_id": self.job_id, "kind": "result", "timestamp_ms": 0,
                "data": {"exit_code": 0, "stdout": location.to_string()},
            }))
            .unwrap()],
        };
        (receipt_file.display().to_string(), terminal)
    }

    fn settle(&self, receipt: &LabGateReceipt, name: &str) -> Result<LabGateReceipt> {
        let (receipt_file, terminal) = self.finished_job(receipt, name);
        let tmp_dir = self.controller.join(format!("settle-{name}"));
        fs::create_dir_all(&tmp_dir).unwrap();
        settle_terminal_gate_job(
            TerminalGateJob {
                request: &self.request,
                job_id: &self.job_id,
                controller_run_id: RUN_ID,
                evidence_run_id: Some(name),
                receipt_file: &receipt_file,
                sealed_provenance: &self.sealed_provenance,
                tmp_dir: &tmp_dir,
                materialization: serde_json::json!({}),
            },
            terminal,
        )
    }

    fn adopt(&self, receipt: &LabGateReceipt, name: &str) -> Result<Option<LabGateReceipt>> {
        let (receipt_file, terminal) = self.finished_job(receipt, name);
        let submission = gate_job_submission(
            &self.request,
            RUN_ID,
            Some(name),
            &receipt_file,
            &serde_json::json!({}),
            &self.sealed_provenance,
        )
        .unwrap();
        let job = LabGateSubmittedJob {
            runner_id: RUNNER.to_string(),
            job_id: self.job_id.clone(),
            submission,
        };
        adopt_finished_gate_job(&self.request, &job, || Ok(terminal))
    }

    /// A receipt claiming the runner ran a different closure than was sealed.
    fn tampered_receipt(&self) -> LabGateReceipt {
        let mut receipt = self.receipt.clone();
        receipt.report.environment.extension_inputs[0].identity =
            format!("sha256:{}", "0".repeat(64));
        receipt
    }
}

#[test]
fn gate_settles_against_the_sealed_closure_after_the_controller_extension_changes() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let fixture = fixture();
        // `homeboy upgrade` rewrites the installed extension while the gate
        // waits in the Lab queue.
        fs::write(
            fixture.extension.join("fixture.json"),
            r#"{"id":"fixture","version":"upgraded"}"#,
        )
        .unwrap();
        fs::write(fixture.extension.join("added.sh"), "#!/bin/sh\n").unwrap();

        let settled = fixture
            .settle(&fixture.receipt, "settled")
            .expect("settlement verifies the receipt against the sealed closure");
        assert_eq!(settled.report.status, AgentTaskGateStatus::Succeeded);
        assert_eq!(
            settled.report.environment.extension_inputs[0].identity,
            fixture.sealed_provenance[0].identity
        );
        let adopted = fixture
            .adopt(&fixture.receipt, "adopted")
            .expect("adoption verifies the receipt against the submitted closure")
            .expect("the submitted job is adoptable");
        assert_eq!(adopted.report.status, AgentTaskGateStatus::Succeeded);

        for error in [
            fixture
                .settle(&fixture.tampered_receipt(), "tampered-settle")
                .unwrap_err(),
            fixture
                .adopt(&fixture.tampered_receipt(), "tampered-adopt")
                .unwrap_err(),
        ] {
            assert!(
                error.message.contains(
                    "materialized extension/shared closure differs from the sealed original"
                ),
                "{error:?}"
            );
        }
    });
}
