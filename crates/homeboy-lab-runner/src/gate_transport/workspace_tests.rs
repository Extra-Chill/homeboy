//! Lifecycle of the Lab workspaces a gate materializes (resource package and
//! candidate snapshot). They are owned by the gate's controller run and must
//! not outlive its authoritatively observed terminal outcome.

use super::*;
use std::fs;

const RUNNER: &str = "lab-local-gate-workspace";
const RUN_ID: &str = "lab-gate-workspace-owner";

fn local_runner(root: &Path) {
    crate::create(
        &format!(
            r#"{{"id":"{RUNNER}","kind":"local","workspace_root":"{}"}}"#,
            root.display()
        ),
        false,
    )
    .expect("create runner");
}

fn resource_package(parent: &Path) -> std::path::PathBuf {
    let root = parent.join("declared-gate-resources");
    fs::create_dir_all(&root).expect("resource root");
    fs::write(root.join("resources.json"), b"{}").expect("resource descriptor");
    root
}

fn metadata(remote_path: &str) -> serde_json::Value {
    serde_json::from_str(
        &fs::read_to_string(
            homeboy_lab_contract::lab::handoff::runner_workspace_metadata_path(&remote_path),
        )
        .expect("workspace metadata"),
    )
    .expect("metadata json")
}

#[cfg(unix)]
#[test]
fn sealed_gate_resources_round_trip_without_snapshot_filtering() {
    use homeboy_agents::agent_task_gate::{placement, AgentTaskGateExtensionInput};

    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().unwrap();
        let controller = tempfile::tempdir().unwrap();
        local_runner(runner_root.path());
        let source = controller.path().join("extension");
        for directory in ["vendor/x", "node_modules/.bin", "node_modules/tool/bin"] {
            fs::create_dir_all(source.join(directory)).unwrap();
        }
        fs::write(source.join("vendor/x/cacert.pem"), "CA bundle fixture").unwrap();
        fs::write(source.join(".env.example"), "SETTING=example\n").unwrap();
        fs::write(source.join("node_modules/tool/bin/tool.js"), "// tool").unwrap();
        let target = "../tool/bin/tool.js";
        std::os::unix::fs::symlink(target, source.join("node_modules/.bin/tool")).unwrap();

        let resources = resource_package(controller.path());
        let (mut sealed, expected) = placement::seal_extension_resources(
            &resources,
            &[AgentTaskGateExtensionInput {
                id: "fixture".into(),
                source: source.display().to_string(),
                identity: None,
                sealed_manifest: None,
            }],
        )
        .unwrap();
        let workspace = materialize_gate_resources(RUNNER, &resources, RUN_ID).unwrap();
        let received = Path::new(&workspace.sync.remote_path).join(
            Path::new(&sealed[0].source)
                .strip_prefix(&resources)
                .unwrap(),
        );
        sealed[0].source = received.display().to_string();
        let (_, actual) =
            placement::seal_extension_resources(&controller.path().join("resealed"), &sealed)
                .unwrap();
        placement::verify_extension_resource_closure(&expected, &actual).unwrap();
        assert_eq!(
            fs::read_link(received.join("node_modules/.bin/tool")).unwrap(),
            Path::new(target)
        );

        // Simulate drift after the workspace transfer's own verification.
        fs::remove_file(received.join("vendor/x/cacert.pem")).unwrap();
        fs::write(received.join(".env.example"), "changed").unwrap();
        let reseal_error = || {
            placement::seal_extension_resources(&controller.path().join("drifted"), &sealed)
                .unwrap_err()
                .message
        };
        assert!(reseal_error().contains("changed package path 'fixture/.env.example'"));
        fs::write(received.join(".env.example"), "SETTING=example\n").unwrap();
        fs::write(received.join("zzz"), "extra").unwrap();
        assert!(reseal_error().contains("missing package path 'fixture/vendor/x/cacert.pem'"));
        fs::write(received.join("vendor/x/cacert.pem"), "CA bundle fixture").unwrap();
        assert!(reseal_error().contains("extra package path 'fixture/zzz'"));
    });
}

#[test]
fn completed_gate_releases_its_run_owned_workspace() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root");
        let controller = tempfile::tempdir().expect("controller tmp");
        local_runner(runner_root.path());
        let resources = resource_package(controller.path());

        let mut workspace = materialize_gate_resources(RUNNER, &resources, RUN_ID)
            .expect("materialize gate workspace");
        let remote_path = workspace.sync.remote_path.clone();
        let lease = metadata(&remote_path);
        assert_eq!(
            lease["run_id"], RUN_ID,
            "the gate's durable controller run owns its workspace lease"
        );
        assert_eq!(lease["resource_lifecycle"]["run_id"], RUN_ID);

        workspace.admitted("gate-job-1", Some("generation-1"));
        workspace.terminal(crate::WorkspaceTerminalOutcome::Success);
        drop(workspace);

        assert!(
            !Path::new(&remote_path).exists(),
            "a completed gate left its workspace behind with lease {}",
            fs::read_to_string(
                homeboy_lab_contract::lab::handoff::runner_workspace_metadata_path(&remote_path)
            )
            .unwrap_or_default()
        );
    });
}

#[test]
fn gate_without_terminal_outcome_retains_workspace_for_job_reconciliation() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root");
        let controller = tempfile::tempdir().expect("controller tmp");
        local_runner(runner_root.path());
        let resources = resource_package(controller.path());

        let mut workspace = materialize_gate_resources(RUNNER, &resources, RUN_ID)
            .expect("materialize gate workspace");
        let remote_path = workspace.sync.remote_path.clone();
        // The accepted job's terminal state was never observed (controller
        // lost the runner): the live job may still read this workspace.
        workspace.admitted("gate-job-2", Some("generation-2"));
        drop(workspace);

        assert!(Path::new(&remote_path).exists());
        let lease = metadata(&remote_path);
        assert_eq!(lease["job_id"], "gate-job-2");
        assert_eq!(lease["resource_lifecycle"]["status"], "retained");
        assert_eq!(
            lease["resource_lifecycle"]["cleanup_policy"],
            "delete_after_ttl"
        );
    });
}

#[test]
fn gate_failing_before_job_admission_releases_its_workspace() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root");
        let controller = tempfile::tempdir().expect("controller tmp");
        local_runner(runner_root.path());
        let resources = resource_package(controller.path());

        let workspace = materialize_gate_resources(RUNNER, &resources, RUN_ID)
            .expect("materialize gate workspace");
        let remote_path = workspace.sync.remote_path.clone();
        drop(workspace);

        assert!(
            !Path::new(&remote_path).exists(),
            "no runner job ever owned this workspace"
        );
    });
}
