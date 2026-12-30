use std::fs;
use std::path::Path;

use crate::workspace::sync::{
    reap_run_workspace, sync_workspace, workspace_metadata_file, write_runner_state_file,
};
use crate::workspace::types::{RunnerWorkspaceSyncMode, RunnerWorkspaceSyncOptions};
use crate::{MaterializedWorkspace, WorkspaceCleanupPolicy, WorkspaceTerminalOutcome};

use super::git;

fn sync_options(path: String) -> RunnerWorkspaceSyncOptions {
    RunnerWorkspaceSyncOptions {
        path,
        mode: RunnerWorkspaceSyncMode::Snapshot,
        controller_routed_git: false,
        changed_since_base: None,
        git_fetch_refs: Vec::new(),
        snapshot_includes: Vec::new(),
        exact_snapshot: false,
        allow_dirty_lab_workspace: false,
        validation_dependency_ids: None,
        run_isolation_token: None,
    }
}

fn create_local_runner(id: &str, root: &Path) {
    crate::create(
        &format!(
            r#"{{"id":"{id}","kind":"local","workspace_root":"{}"}}"#,
            root.display()
        ),
        false,
    )
    .expect("create runner");
}

/// Sync a fresh local runner workspace and return its remote checkout path.
fn sync_local_workspace(runner_id: &str, runner_root: &Path) -> String {
    let source_parent = tempfile::tempdir().expect("source parent");
    let source = source_parent.path().join("reap-source");
    fs::create_dir_all(&source).expect("source dir");
    fs::write(source.join("file.txt"), "hello\n").expect("source file");
    create_local_runner(runner_id, runner_root);
    let (synced, _) = sync_workspace(
        runner_id,
        sync_options(source.display().to_string()),
        &crate::WorkspaceControl::default(),
    )
    .expect("sync workspace");
    synced.remote_path
}

// Run the actual remote shell command (including its stdin) without a host.
// The caller must use with_isolated_home before modifying PATH.
fn fake_ssh_runner(home: &Path, id: &str, root: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    homeboy_core::server::create(
        &serde_json::json!({"id": id, "host": "lab.example.test", "user": "test"}).to_string(),
        false,
    )
    .expect("create fake SSH server");
    crate::create(
        &serde_json::json!({"id": id, "kind": "ssh", "server_id": id, "workspace_root": root})
            .to_string(),
        false,
    )
    .expect("create SSH runner");
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let ssh = bin.join("ssh");
    fs::write(
        &ssh,
        "#!/bin/sh\nset -eu\nprintf 'ssh\\n' >> \"$REAP_SSH_TRACE\"\nfor command do :; done\nexec sh -c \"$command\"\n",
    )
    .unwrap();
    fs::set_permissions(ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    std::env::set_var(
        "PATH",
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
    );
    let trace = home.join("connections");
    std::env::set_var("REAP_SSH_TRACE", &trace);
    trace
}

#[test]
fn reaping_an_ssh_workspace_takes_two_connections() {
    crate::test_support::with_isolated_home(|home| {
        let root = home.path().join("runner's workspace root");
        let checkout = sync_local_workspace("seed-reap-metadata", &root);
        let metadata_path = workspace_metadata_file(&checkout);
        let state = metadata_path.parent().unwrap();
        let artifact_dir = format!("{checkout}-homeboy-artifacts");
        fs::create_dir(&artifact_dir).unwrap();
        let trace = fake_ssh_runner(home.path(), "ssh-reap", &root);

        // Capture the live metadata when rm first touches the checkout, not
        // when the SSH command starts (the combined command publishes first).
        // The runner's shell preamble puts ~/.local/bin ahead of /bin.
        let rm = home.path().join(".local/bin/rm");
        fs::create_dir_all(rm.parent().unwrap()).unwrap();
        fs::write(
            &rm,
            r#"#!/bin/sh
set -eu
for path do
    if [ "$path" = "$REAP_CHECKOUT" ]; then
        cp "$REAP_METADATA" "$REAP_BEFORE_DELETE"
    fi
done
exec /bin/rm "$@"
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(rm, fs::Permissions::from_mode(0o700)).unwrap();
        let before_delete = home.path().join("metadata-before-delete");
        std::env::set_var("REAP_CHECKOUT", &checkout);
        std::env::set_var("REAP_METADATA", &metadata_path);
        std::env::set_var("REAP_BEFORE_DELETE", &before_delete);

        let mut handle = MaterializedWorkspace::new(
            "ssh-reap".to_string(),
            checkout.clone(),
            Some(artifact_dir.clone()),
            WorkspaceCleanupPolicy::DeleteAlways,
        );
        handle.set_terminal_outcome(WorkspaceTerminalOutcome::Success);
        drop(handle);

        assert_eq!(fs::read_to_string(trace).unwrap().lines().count(), 2);
        assert!(!Path::new(&checkout).exists());
        assert!(!state.exists());
        assert!(!Path::new(&artifact_dir).exists());
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(before_delete).unwrap()).unwrap();
        assert_eq!(metadata["resource_lifecycle"]["status"], "cleanup_pending");
        assert_eq!(metadata["terminal_evidence"]["final_outcome"], "success");
    });
}

#[test]
fn runner_state_file_is_published_in_one_connection() {
    crate::test_support::with_isolated_home(|home| {
        let root = home.path().join("runner's workspace root");
        let trace = fake_ssh_runner(home.path(), "ssh-write-state", &root);
        let runner = crate::load("ssh-write-state").unwrap();
        let path = workspace_metadata_file(root.join("_lab_workspaces/repo"));
        let json = "{\n  \"message\": \"café $HOME 'quoted'\"\n}\n";

        write_runner_state_file(&runner, path.to_str().unwrap(), json).expect("publish state");

        assert_eq!(fs::read_to_string(trace).unwrap().lines().count(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), json);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    });
}

#[test]
fn reap_run_workspace_removes_checkout_and_artifact_sibling() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        let remote_path = sync_local_workspace("lab-local-reap", runner_root.path());

        // The Homeboy-owned structured-output artifact dir is a sibling of the
        // checkout (`<checkout>-homeboy-artifacts`), created only when the run
        // requested `--output`. Reap must remove it alongside the checkout.
        let artifact_dir = format!("{remote_path}-homeboy-artifacts");
        fs::create_dir_all(&artifact_dir).expect("artifact dir");
        fs::write(Path::new(&artifact_dir).join("out.json"), "{}").expect("artifact file");
        assert!(Path::new(&remote_path).exists());
        assert!(Path::new(&artifact_dir).exists());

        reap_run_workspace("lab-local-reap", &remote_path, Some(&artifact_dir)).expect("reap");

        assert!(!Path::new(&remote_path).exists(), "checkout was not reaped");
        assert!(
            !Path::new(&artifact_dir).exists(),
            "artifact sibling was not reaped"
        );
    });
}

#[test]
fn reap_run_workspace_refuses_paths_outside_lab_workspaces() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        create_local_runner("lab-local-reap-guard", runner_root.path());

        // A path under workspace_root but NOT under `_lab_workspaces` must be
        // refused by the containment guard, mirroring `prune_workspaces`.
        let outside = runner_root.path().join("not-a-lab-workspace");
        fs::create_dir_all(&outside).expect("outside dir");

        let result =
            reap_run_workspace("lab-local-reap-guard", &outside.display().to_string(), None);

        assert!(
            result.is_err(),
            "reap must refuse a path outside _lab_workspaces"
        );
        assert!(
            outside.exists(),
            "the containment guard must not delete an out-of-root path"
        );
    });
}

#[test]
fn materialized_workspace_reaps_on_success_under_default_policy() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        let remote_path = sync_local_workspace("lab-local-mat-success", runner_root.path());
        assert!(Path::new(&remote_path).exists());

        {
            let mut handle = MaterializedWorkspace::new(
                "lab-local-mat-success".to_string(),
                remote_path.clone(),
                None,
                WorkspaceCleanupPolicy::default(),
            );
            handle.set_terminal_outcome(WorkspaceTerminalOutcome::Success);
        } // drop reaps under the default delete-on-success policy

        assert!(
            !Path::new(&remote_path).exists(),
            "success path must reap the run-scoped workspace"
        );
    });
}

#[test]
fn controller_tunnel_loss_during_live_workload_retains_workspace_for_reconciliation() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        let remote_path = sync_local_workspace("lab-local-tunnel-loss", runner_root.path());
        let live_workload = Path::new(&remote_path).join("live-workload");
        fs::write(&live_workload, "still running\n").expect("live workload input");

        // Simulate losing the controller tunnel while an accepted daemon job is
        // live, before its terminal result or artifact handoff arrives.
        {
            let mut handle = MaterializedWorkspace::new(
                "lab-local-tunnel-loss".to_string(),
                remote_path.clone(),
                None,
                WorkspaceCleanupPolicy::DeleteAlways,
            );
            handle.retain_for_reconciliation("job-11380", Some("generation-11380"));
        }

        assert!(
            live_workload.exists(),
            "an unobserved daemon job must retain its live workspace"
        );
        let metadata = fs::read_to_string(workspace_metadata_file(&remote_path))
            .expect("reconciliation metadata");
        let metadata: serde_json::Value = serde_json::from_str(&metadata).expect("metadata json");
        assert_eq!(
            metadata["terminal_evidence"]["final_outcome"],
            "uncertain_handoff"
        );
        assert_eq!(metadata["terminal_evidence"]["reconciliation_needed"], true);
        assert_eq!(metadata["job_id"], "job-11380");
        assert_eq!(
            metadata["terminal_evidence"]["reconciliation"]["daemon_generation"],
            "generation-11380"
        );
        assert_eq!(
            metadata["terminal_evidence"]["reconciliation"]["reconnect_command"],
            "homeboy runner status lab-local-tunnel-loss --full"
        );
        assert_eq!(
            metadata["terminal_evidence"]["reconciliation"]["reconcile_command"],
            "homeboy runner job reconcile lab-local-tunnel-loss"
        );
        assert_eq!(
            metadata["resource_lifecycle"]["cleanup_policy"],
            "delete_after_ttl"
        );
        assert!(metadata["resource_lifecycle"]["ttl"].is_string());
        assert!(metadata["terminal_evidence"]["cleanup_trigger"].is_null());
    });
}

#[test]
fn pre_dispatch_failure_reaps_workspace_under_delete_on_terminal_policy() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        let remote_path = sync_local_workspace("lab-local-pre-dispatch", runner_root.path());

        // Setup, runtime materialization, hydration, and preflight fail before
        // daemon admission, so they must not enter reconciliation retention.
        {
            let _handle = MaterializedWorkspace::new(
                "lab-local-pre-dispatch".to_string(),
                remote_path.clone(),
                None,
                WorkspaceCleanupPolicy::DeleteAlways,
            );
        }

        assert!(
            !Path::new(&remote_path).exists(),
            "a proven pre-dispatch failure must use immediate policy cleanup"
        );
    });
}

#[test]
fn terminal_evidence_records_retained_outcome_owner_location_and_reclaim_command() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        for (outcome, expected_owner) in [
            (WorkspaceTerminalOutcome::Failure, "runner.workspace"),
            (WorkspaceTerminalOutcome::Cancelled, "runner.workspace"),
            (WorkspaceTerminalOutcome::UncertainHandoff, "runner.job"),
        ] {
            let runner_id = format!("lab-local-terminal-evidence-{}", outcome.label());
            let remote_path = sync_local_workspace(&runner_id, runner_root.path());
            {
                let mut handle = MaterializedWorkspace::new(
                    runner_id.clone(),
                    remote_path.clone(),
                    None,
                    WorkspaceCleanupPolicy::PreserveOnFailure,
                );
                if outcome == WorkspaceTerminalOutcome::UncertainHandoff {
                    handle.preserve();
                } else {
                    handle.set_terminal_outcome(outcome);
                }
            }

            let metadata = fs::read_to_string(workspace_metadata_file(&remote_path))
                .expect("terminal metadata");
            let metadata: serde_json::Value =
                serde_json::from_str(&metadata).expect("metadata json");
            let evidence = &metadata["terminal_evidence"];
            assert!(
                Path::new(&remote_path).exists(),
                "{} must retain the workspace under preserve-on-failure",
                outcome.label()
            );
            assert_eq!(evidence["policy"], "preserve-on-failure");
            assert_eq!(evidence["final_outcome"], outcome.label());
            assert_eq!(evidence["lifecycle_owner"], expected_owner);
            assert_eq!(evidence["retained_location"], remote_path);
            assert_eq!(metadata["resource_lifecycle"]["status"], "retained");
            if outcome == WorkspaceTerminalOutcome::UncertainHandoff {
                assert_eq!(metadata["resource_lifecycle"]["cleanup_policy"], "preserve");
                assert!(metadata["resource_lifecycle"]["ttl"].is_null());
                assert!(evidence["reclaim_command"].is_null());
            } else {
                assert_eq!(
                    evidence["reclaim_command"],
                    format!("homeboy runner workspace prune {runner_id} --apply --min-age-hours 0")
                );
            }
        }
    });
}

#[test]
fn unwinding_from_panic_retains_workspace_under_every_policy() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        for (runner_id, policy) in [
            (
                "lab-local-mat-panic",
                WorkspaceCleanupPolicy::PreserveOnFailure,
            ),
            (
                "lab-local-mat-default-panic",
                WorkspaceCleanupPolicy::DeleteAlways,
            ),
        ] {
            let remote_path = sync_local_workspace(runner_id, runner_root.path());

            let result = std::panic::catch_unwind(|| {
                let _handle = MaterializedWorkspace::new(
                    runner_id.to_string(),
                    remote_path.clone(),
                    None,
                    policy,
                );
                panic!("test unwind");
            });

            assert!(result.is_err());
            assert!(Path::new(&remote_path).exists(), "{runner_id}");
            let metadata = fs::read_to_string(workspace_metadata_file(&remote_path))
                .expect("panic terminal metadata");
            let metadata: serde_json::Value =
                serde_json::from_str(&metadata).expect("metadata json");
            assert_eq!(metadata["terminal_evidence"]["final_outcome"], "panic");
            assert_eq!(
                metadata["terminal_evidence"]["retained_location"],
                remote_path
            );
            assert_eq!(metadata["resource_lifecycle"]["status"], "retained");
        }
    });
}

#[test]
fn preserve_disarms_reap_under_every_policy() {
    // #9469: a retryable pre-acceptance admission failure (and a detached
    // in-flight job) calls preserve() so the staged workspace survives for a
    // retry to resume, even under DeleteAlways or after a recorded success.
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        for (runner_id, policy, outcome) in [
            (
                "lab-local-mat-detach",
                WorkspaceCleanupPolicy::default(),
                Some(WorkspaceTerminalOutcome::Success),
            ),
            (
                "lab-local-mat-retry",
                WorkspaceCleanupPolicy::DeleteAlways,
                None,
            ),
        ] {
            let remote_path = sync_local_workspace(runner_id, runner_root.path());

            {
                let mut handle = MaterializedWorkspace::new(
                    runner_id.to_string(),
                    remote_path.clone(),
                    None,
                    policy,
                );
                if let Some(outcome) = outcome {
                    handle.set_terminal_outcome(outcome);
                }
                handle.preserve();
            }

            assert!(
                Path::new(&remote_path).exists(),
                "{runner_id}: preserve() must hand off ownership without reaping"
            );
        }
    });
}

#[test]
fn job_runtime_cleanup_reaps_success_failure_and_cancellation_without_touching_runner_defaults() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        let defaults = runner_root
            .path()
            .join(".config/homeboy/extensions/default");
        fs::create_dir_all(defaults.parent().expect("default parent")).expect("default parent");
        fs::write(&defaults, "runner default").expect("runner default");

        for outcome in ["success", "failure", "cancelled"] {
            let runner_id = format!("lab-local-terminal-{outcome}");
            let remote_path = sync_local_workspace(&runner_id, runner_root.path());
            let artifact_dir = format!("{remote_path}-homeboy-artifacts");
            fs::create_dir_all(format!("{artifact_dir}/rig-registry/same-id")).expect("rig state");
            fs::create_dir_all(format!(
                "{artifact_dir}/extension-runtime/home/.config/homeboy/extensions"
            ))
            .expect("extension state");

            {
                let mut handle = MaterializedWorkspace::new(
                    runner_id,
                    remote_path.clone(),
                    Some(artifact_dir.clone()),
                    WorkspaceCleanupPolicy::DeleteAlways,
                );
                handle.set_terminal_outcome(if outcome == "success" {
                    WorkspaceTerminalOutcome::Success
                } else if outcome == "cancelled" {
                    WorkspaceTerminalOutcome::Cancelled
                } else {
                    WorkspaceTerminalOutcome::Failure
                });
            }

            assert!(
                !Path::new(&remote_path).exists(),
                "{outcome} checkout was not reaped"
            );
            assert!(
                !Path::new(&artifact_dir).exists(),
                "{outcome} job runtime was not reaped"
            );
            assert_eq!(
                fs::read_to_string(&defaults).expect("runner default survives"),
                "runner default"
            );
        }
    });
}

#[test]
fn concurrent_same_ref_jobs_keep_the_remaining_job_workspace_after_peer_reap() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root tempdir");
        let source_parent = tempfile::tempdir().expect("source parent");
        let source = source_parent.path().join("same-ref-source");
        fs::create_dir_all(&source).expect("source dir");
        fs::write(source.join("file.txt"), "same source revision\n").expect("source file");
        git(&source, &["init"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        git(&source, &["config", "user.name", "Test User"]);
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "same source revision"]);
        git(
            &source,
            &["remote", "add", "origin", &source.display().to_string()],
        );
        create_local_runner("lab-local-concurrent-ownership", runner_root.path());

        let mut first_options = sync_options(source.display().to_string());
        first_options.mode = RunnerWorkspaceSyncMode::Git;
        first_options.run_isolation_token = Some("job-lint".to_string());
        let mut second_options = sync_options(source.display().to_string());
        second_options.mode = RunnerWorkspaceSyncMode::Git;
        second_options.run_isolation_token = Some("job-test".to_string());
        let (first, _) = sync_workspace(
            "lab-local-concurrent-ownership",
            first_options,
            &crate::WorkspaceControl::default(),
        )
        .expect("materialize lint workspace");
        let (second, _) = sync_workspace(
            "lab-local-concurrent-ownership",
            second_options,
            &crate::WorkspaceControl::default(),
        )
        .expect("materialize test workspace");

        assert_ne!(first.remote_path, second.remote_path);
        assert!(Path::new(&first.remote_path).join("file.txt").is_file());
        assert!(Path::new(&second.remote_path).join("file.txt").is_file());
        let metadata: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(workspace_metadata_file(&second.remote_path))
                .expect("second metadata"),
        )
        .expect("metadata json");
        assert_eq!(metadata["run_id"], "job-test");
        assert!(metadata["workspace_lease"].as_str().is_some());

        {
            let mut first_handle = MaterializedWorkspace::new(
                "lab-local-concurrent-ownership".to_string(),
                first.remote_path.clone(),
                None,
                WorkspaceCleanupPolicy::DeleteAlways,
            );
            first_handle.set_terminal_outcome(WorkspaceTerminalOutcome::Success);
        }

        assert!(!Path::new(&first.remote_path).exists());
        assert!(Path::new(&second.remote_path).is_dir());
        assert_eq!(
            fs::read_to_string(Path::new(&second.remote_path).join("file.txt"))
                .expect("second job cwd remains readable"),
            "same source revision\n"
        );

        {
            let mut second_handle = MaterializedWorkspace::new(
                "lab-local-concurrent-ownership".to_string(),
                second.remote_path.clone(),
                None,
                WorkspaceCleanupPolicy::DeleteAlways,
            );
            second_handle.set_terminal_outcome(WorkspaceTerminalOutcome::Success);
        }
        assert!(!Path::new(&second.remote_path).exists());
    });
}
