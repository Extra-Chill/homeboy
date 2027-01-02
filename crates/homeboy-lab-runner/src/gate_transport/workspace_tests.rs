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

#[test]
fn gate_source_materialization_timeout_is_unavailable() {
    let control = crate::WorkspaceControl::before(Some(std::time::Instant::now()));
    let error = control
        .checkpoint()
        .map_err(gate_materialization_error)
        .unwrap_err();
    let public = lab_gate_public_error(&error, "fixture".to_owned());
    assert_eq!(public.details["stage"], "source_materialization");
    assert_eq!(public.details["classification"], DEPENDENCY_SETUP_TIMEOUT);
    assert_eq!(public.details["gate_disposition"], "unavailable");
    assert_eq!(public.retryable, Some(true));
}

#[cfg(unix)]
#[test]
fn gate_materialization_control_cancels_a_started_command() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let checkpoints = AtomicUsize::new(0);
    let supervision = GateSupervision {
        timeout: Duration::from_secs(1),
        no_progress_timeout: Duration::from_secs(1),
        heartbeat_interval: Duration::from_secs(1),
        on_spawn: Arc::new(|_, _| Ok(())),
        on_heartbeat: Arc::new(|_| Ok(())),
        placement_override: Arc::new(|| None),
        // Allow spawn, then cancel at the first checkpoint while waiting.
        is_cancelled: Arc::new(move || checkpoints.fetch_add(1, Ordering::Relaxed) > 0),
    };
    let base =
        crate::WorkspaceControl::before(Some(std::time::Instant::now() + LAB_GATE_SETUP_LIMIT));
    let control = gate_materialization_control(
        &base,
        Some(&supervision),
        AgentTaskGateLiveStatus::default(),
    );
    assert!(control.deadline().is_some());
    let error = control
        .shell("exec sleep 60", "fixture transfer")
        .map_err(gate_materialization_error)
        .unwrap_err();
    assert_eq!(error.details["workspace_sync"]["command_started"], true);
    assert_eq!(error.details["gate_disposition"], "cancelled");
}

#[test]
fn preparing_a_lab_gate_reports_its_step() {
    use homeboy_agents::agent_task_gate::{AgentTaskGateRevealPolicy, AgentTaskGateVisibility};
    use std::time::Duration;

    let statuses = Arc::new(std::sync::Mutex::new(Vec::<AgentTaskGateLiveStatus>::new()));
    let observed = statuses.clone();
    let supervision = GateSupervision {
        timeout: Duration::from_secs(1),
        no_progress_timeout: Duration::from_secs(1),
        heartbeat_interval: Duration::from_secs(60),
        on_spawn: Arc::new(|_, _| panic!("no command started")),
        on_heartbeat: Arc::new(move |status| {
            let mut observed = observed.lock().unwrap();
            observed.push(status.clone());
            if observed.len() == 2 {
                return Err(Error::internal_unexpected("heartbeat write failed"));
            }
            Ok(())
        }),
        placement_override: Arc::new(|| None),
        is_cancelled: Arc::new(|| false),
    };
    let base = crate::WorkspaceControl::default();
    let step = |name: &str| {
        gate_materialization_control(
            &base,
            Some(&supervision),
            AgentTaskGateLiveStatus {
                preparation_step: Some(name.into()),
                visibility: AgentTaskGateVisibility::Private,
                reveal_policy: AgentTaskGateRevealPolicy::SummaryOnly,
                ..Default::default()
            },
        )
    };
    let resources = step("preparing resources");
    resources.checkpoint().unwrap();
    resources.clone().checkpoint().unwrap();
    let error = step("transferring the candidate").checkpoint().unwrap_err();
    assert_eq!(error.message, "heartbeat write failed");
    assert_eq!(error.details["gate_disposition"], "cancelled");
    let statuses = statuses.lock().unwrap();
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0].progress_detail(), "gate preparing resources");
    assert_eq!(
        statuses[1].progress_detail(),
        "gate transferring the candidate"
    );
    for status in statuses.iter() {
        assert_eq!(status.visibility, AgentTaskGateVisibility::Private);
        assert!(status.admission_wait.is_none());
        assert!(status.runner_job_id.is_none());
        assert!(status.output_tail.is_empty());
        assert!(!status.command_started);
    }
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
        let placement::SealedExtensionResources {
            inputs: mut sealed,
            provenance: expected,
            ..
        } = placement::seal_extension_resources_with_features(
            &resources,
            &[AgentTaskGateExtensionInput {
                id: "fixture".into(),
                source: source.display().to_string(),
                identity: None,
                sealed_manifest: None,
            }],
        )
        .unwrap();
        let workspace = materialize_gate_resources(
            RUNNER,
            &resources,
            RUN_ID,
            "gate.lab.materialize",
            &crate::WorkspaceControl::default(),
        )
        .unwrap();
        let received = Path::new(&workspace.sync.remote_path).join(
            Path::new(&sealed[0].source)
                .strip_prefix(&resources)
                .unwrap(),
        );
        sealed[0].source = received.display().to_string();
        let actual = placement::seal_extension_resources_with_features(
            &controller.path().join("resealed"),
            &sealed,
        )
        .unwrap()
        .provenance;
        placement::verify_extension_resource_closure(&expected, &actual).unwrap();
        assert_eq!(
            fs::read_link(received.join("node_modules/.bin/tool")).unwrap(),
            Path::new(target)
        );

        // Simulate drift after the workspace transfer's own verification.
        fs::remove_file(received.join("vendor/x/cacert.pem")).unwrap();
        fs::write(received.join(".env.example"), "changed").unwrap();
        let reseal_error = || {
            placement::seal_extension_resources_with_features(
                &controller.path().join("drifted"),
                &sealed,
            )
            .err()
            .unwrap()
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

        let mut workspace = materialize_gate_resources(
            RUNNER,
            &resources,
            RUN_ID,
            "gate.lab.materialize",
            &crate::WorkspaceControl::default(),
        )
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

/// A gate whose dependency install failed keeps the workspace the install ran
/// in (the `cwd` its failure names) under the TTL-bounded preserve-on-failure
/// lifecycle; a gate whose setup succeeded is reaped as before.
#[test]
fn failed_gate_setup_retains_its_workspace_as_failure_evidence() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root");
        let controller = tempfile::tempdir().expect("controller tmp");
        local_runner(runner_root.path());
        let resources = resource_package(controller.path());
        let setup = |status: &str| {
            serde_json::from_value::<homeboy_agents::agent_task_gate::AgentTaskGateSetupEvidence>(
                serde_json::json!({
                    "schema": "homeboy/dependency-hydration-outcome/v1",
                    "workspace": "destination_gate_workspace", "package_root": ".",
                    "provider_id": "yarn", "command": ["yarn", "install", "--immutable"],
                    "cwd": "/workspace", "reason": "lockfile present",
                    "termination": if status == "failed" { "exit_failure" } else { "completed" },
                    "install_attempts": 1, "status": status,
                    "exit_code": if status == "failed" { 1 } else { 0 },
                    "stdout": "➤ YN0000: · Failed with errors in 11m 46s",
                }),
            )
            .expect("setup evidence")
        };
        for (status, retained) in [("failed", true), ("succeeded", false)] {
            let mut workspace = materialize_gate_resources(
                RUNNER,
                &resources,
                RUN_ID,
                "gate.lab.materialize",
                &crate::WorkspaceControl::default(),
            )
            .expect("materialize gate workspace");
            let remote_path = workspace.sync.remote_path.clone();
            workspace.admitted("gate-job-setup", Some("generation-1"));
            workspace.terminal(crate::WorkspaceTerminalOutcome::Failure);
            workspace.settled_setup(&[setup("succeeded"), setup(status)]);
            drop(workspace);

            assert_eq!(Path::new(&remote_path).exists(), retained, "setup {status}");
            if retained {
                let lease = metadata(&remote_path);
                let evidence = &lease["terminal_evidence"];
                assert_eq!(evidence["policy"], "preserve-on-failure", "{lease}");
                assert_eq!(evidence["final_outcome"], "failure");
                assert_eq!(evidence["retained_location"], remote_path.as_str());
                assert!(evidence["reclaim_command"]
                    .as_str()
                    .is_some_and(|command| command.starts_with("homeboy runner workspace prune")));
                assert_eq!(lease["resource_lifecycle"]["status"], "retained");
                fs::remove_dir_all(&remote_path).unwrap();
            }
        }
    });
}

#[test]
fn gate_without_terminal_outcome_retains_workspace_for_job_reconciliation() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root");
        let controller = tempfile::tempdir().expect("controller tmp");
        local_runner(runner_root.path());
        let resources = resource_package(controller.path());

        let mut workspace = materialize_gate_resources(
            RUNNER,
            &resources,
            RUN_ID,
            "gate.lab.materialize",
            &crate::WorkspaceControl::default(),
        )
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

        let workspace = materialize_gate_resources(
            RUNNER,
            &resources,
            RUN_ID,
            "gate.lab.materialize",
            &crate::WorkspaceControl::default(),
        )
        .expect("materialize gate workspace");
        let remote_path = workspace.sync.remote_path.clone();
        drop(workspace);

        assert!(
            !Path::new(&remote_path).exists(),
            "no runner job ever owned this workspace"
        );
    });
}

#[test]
fn a_gate_checkout_has_its_full_history_without_alternates() {
    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().unwrap();
        let controller = tempfile::tempdir().unwrap();
        local_runner(runner_root.path());
        let repo = controller.path();
        let git = |args: &[&str]| homeboy_test_support::git::run(repo, args);
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Homeboy Test"]);
        git(&["config", "user.email", "test@homeboy.invalid"]);
        fs::write(repo.join("content"), "ancestor").unwrap();
        git(&["add", "content"]);
        git(&["commit", "-qm", "ancestor"]);
        fs::write(repo.join("content"), "baseline").unwrap();
        fs::write(repo.join("deleted"), "baseline only").unwrap();
        fs::write(repo.join(".gitignore"), "ignored\n").unwrap();
        // A component manifest without validation dependencies reuses the base (#20585).
        fs::write(
            repo.join("homeboy.json"),
            r#"{"id":"fixture","extensions":{"wordpress":{"settings":{"validation_dependencies":[]}}}}"#,
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        let base = homeboy_core::git::run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap();
        let request = |index, expected: &str| -> LabGateRequest {
            let candidate =
                homeboy_agents::agent_task_promotion::candidate_fingerprint(repo.to_str().unwrap())
                    .unwrap();
            serde_json::from_value(serde_json::json!({
                "schema": "homeboy/agent-task-lab-gate-request/v2",
                "runner_id": RUNNER, "candidate": candidate, "index": index,
                "argv": ["sh", "-ec", format!("test \"$(cat content)\" = {expected}; test ! -e ignored")],
                "label": "fixture gate", "visibility": "visible", "reveal_policy": "full_evidence",
                "environment": {"base_ref": {"branch": "main", "sha": base}},
                "package_artifacts": [], "timeout_seconds": 30, "no_progress_timeout_seconds": 30,
            })).unwrap()
        };
        use homeboy_engine_primitives::phase_timing::replace_sink;
        let spans = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = spans.clone();
        let previous = replace_sink(Some(std::sync::Arc::new(move |span| {
            captured.lock().unwrap().push(span.clone());
        })));
        let run = |request: &LabGateRequest, cache_state, unrelated: Option<&str>| {
            let workspace = materialize_gate_candidate(
                request,
                repo,
                RUN_ID,
                &crate::WorkspaceControl::default(),
            )
            .unwrap();
            assert_eq!(workspace.sync.workspace_cleanliness, cache_state);
            let remote = Path::new(&workspace.sync.remote_path);
            request.verify_materialized_candidate(remote).unwrap();
            let remote_git = |args: &[&str]| homeboy_core::git::run_git_trimmed(remote, args);
            assert_eq!(remote_git(&["merge-base", &base, "HEAD"]).unwrap(), base);
            let history = ["rev-list", "--objects", "HEAD", &base];
            assert_eq!(
                remote_git(&history).unwrap(),
                homeboy_core::git::run_git_trimmed(repo, &history).unwrap(),
            );
            assert!(remote_git(&["fsck", "--connectivity-only"]).is_ok());
            assert!(!remote.join(".git/objects/info/alternates").exists());
            if let Some(unrelated) = unrelated {
                assert!(remote_git(&["cat-file", "-e", unrelated]).is_err());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(fs::metadata(remote.join("content")).unwrap().nlink(), 1);
            }
            assert!(std::process::Command::new(&request.argv[0])
                .args(&request.argv[1..])
                .current_dir(remote)
                .status()
                .unwrap()
                .success());
            // Writes to the job's view, including ignored output, are private.
            fs::write(remote.join("content"), "gate wrote here").unwrap();
            fs::write(remote.join("ignored"), "gate cache").unwrap();
        };
        let base_file_bytes: u64 = ["content", "deleted", ".gitignore", "homeboy.json"]
            .into_iter()
            .map(|file| fs::metadata(repo.join(file)).unwrap().len())
            .sum();
        run(&request(0, "baseline"), "gate_base_created", None);
        let cache_root = runner_root
            .path()
            .join("_lab_workspaces/.homeboy-git-cache");
        let cache = fs::read_dir(&cache_root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "git"))
            .unwrap();
        let cache_git = |args: &[&str]| homeboy_test_support::git::run(&cache, args);
        let pack_count = || {
            fs::read_dir(cache.join("objects/pack"))
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "pack")
                })
                .count()
        };
        // Accumulate unrelated packs as an older runner could have done.
        let other = tempfile::tempdir().unwrap();
        let other_git = |args: &[&str]| homeboy_test_support::git::run(other.path(), args);
        other_git(&["init", "-q"]);
        other_git(&["config", "user.name", "Homeboy Test"]);
        other_git(&["config", "user.email", "test@homeboy.invalid"]);
        for version in 0..4 {
            fs::write(other.path().join("unrelated"), version.to_string()).unwrap();
            other_git(&["add", "unrelated"]);
            other_git(&["commit", "-qm", "unrelated"]);
            cache_git(&[
                "-c",
                "fetch.unpackLimit=1",
                "fetch",
                "--no-auto-maintenance",
                other.path().to_str().unwrap(),
                "HEAD:refs/homeboy/unrelated",
            ]);
        }
        let unrelated =
            homeboy_core::git::run_git_trimmed(other.path(), &["rev-parse", "HEAD"]).unwrap();
        cache_git(&["update-ref", "-d", "refs/homeboy/unrelated"]);
        assert!(pack_count() >= 4);

        fs::write(repo.join("content"), "candidate").unwrap();
        git(&["commit", "-qam", "candidate commit"]);
        fs::remove_file(repo.join("deleted")).unwrap();
        fs::write(repo.join("added"), [0, 1, 2]).unwrap();
        run(
            &request(1, "candidate"),
            "gate_base_reused",
            Some(&unrelated),
        );
        assert_eq!(pack_count(), 1);
        // Compaction cannot break a later thin bundle relying on a formerly
        // advertised prerequisite, even when its ref is gone.
        cache_git(&["cat-file", "-e", &unrelated]);
        run(
            &request(2, "candidate"),
            "gate_base_reused",
            Some(&unrelated),
        );
        replace_sink(previous);
        use homeboy_engine_primitives::phase_timing::{PhaseStatus, TransferProgress};
        let recorded = spans.lock().unwrap();
        let spans: Vec<_> = recorded
            .iter()
            .filter(|span| span.status != PhaseStatus::Running)
            .collect();
        let live_transfers: Vec<_> = recorded
            .iter()
            .filter(|span| {
                span.id == "gate.lab.materialize.transfer" && span.status == PhaseStatus::Running
            })
            .collect();
        assert!(live_transfers.len() >= 3);
        for span in live_transfers {
            let progress = TransferProgress::from_span(span).expect("live byte progress");
            assert!(progress.bytes_total >= progress.bytes_sent);
        }
        for phase in ["transfer", "checkout", "cleanup"] {
            let id = format!("gate.lab.materialize.{phase}");
            assert_eq!(spans.iter().filter(|span| span.id == id).count(), 3, "{id}");
        }
        let checkout_bytes: Vec<_> = spans
            .iter()
            .filter(|span| span.id == "gate.lab.materialize.checkout")
            .map(|span| {
                let usage = span.usage.as_ref().unwrap();
                assert_eq!(usage.source, "gate_checkout_logical_copy");
                usage.io_write_bytes.unwrap()
            })
            .collect();
        assert_eq!(
            checkout_bytes[0], base_file_bytes,
            "linked pack costs zero bytes"
        );
        assert!(
            checkout_bytes[1] > base_file_bytes,
            "candidate pack is counted"
        );
        assert_eq!(checkout_bytes[2], checkout_bytes[1]);

        let cached_base = cache.with_extension("gate-base").join("tree");
        for file in ["ignored", "content"] {
            fs::write(cached_base.join(file), "mutation").unwrap();
            let error = materialize_gate_candidate(
                &request(3, "candidate"),
                repo,
                RUN_ID,
                &crate::WorkspaceControl::default(),
            )
            .err()
            .expect("mutated base must not be reused");
            assert!(
                error
                    .to_string()
                    .contains("dirty or mutated cached gate base"),
                "{error}"
            );
            if file == "ignored" {
                fs::remove_file(cached_base.join(file)).unwrap();
            }
        }
    });
}

#[cfg(unix)]
struct GateHistoryFixture {
    repo: tempfile::TempDir,
    runner: tempfile::TempDir,
    base: String,
}

#[cfg(unix)]
impl GateHistoryFixture {
    fn new() -> Self {
        let repo = tempfile::tempdir().unwrap();
        let runner = tempfile::tempdir().unwrap();
        local_runner(runner.path());
        let git = |args: &[&str]| homeboy_test_support::git::run(repo.path(), args);
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Homeboy Test"]);
        git(&["config", "user.email", "test@homeboy.invalid"]);
        for content in ["ancestor", "base"] {
            fs::write(repo.path().join("content"), content).unwrap();
            git(&["add", "content"]);
            git(&["commit", "-qm", content]);
        }
        let base = homeboy_core::git::run_git_trimmed(repo.path(), &["rev-parse", "HEAD"]).unwrap();
        Self { repo, runner, base }
    }

    fn cache(&self) -> std::path::PathBuf {
        fs::read_dir(
            self.runner
                .path()
                .join("_lab_workspaces/.homeboy-git-cache"),
        )
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "git"))
        .unwrap()
    }

    fn git(&self, args: &[&str]) -> String {
        homeboy_core::git::run_git_trimmed(self.repo.path(), args).unwrap()
    }

    fn commit(&self, name: &str) -> String {
        fs::write(self.repo.path().join("content"), name).unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", name]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn history(&self) -> std::path::PathBuf {
        self.cache().with_extension("gate-base").join("history.git")
    }

    fn packs(&self) -> std::collections::BTreeSet<std::path::PathBuf> {
        fs::read_dir(self.history().join("objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "idx"))
            .collect()
    }

    fn materialize(&self, base: &str) -> Result<GateWorkspace> {
        let repo = self.repo.path();
        let candidate =
            homeboy_agents::agent_task_promotion::candidate_fingerprint(repo.to_str().unwrap())
                .unwrap();
        let request = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-lab-gate-request/v2",
            "runner_id": RUNNER, "candidate": candidate, "index": 0,
            "argv": ["true"], "label": "fixture gate", "visibility": "visible",
            "reveal_policy": "full_evidence", "package_artifacts": [],
            "environment": {"base_ref": {"branch": "main", "sha": base}},
            "timeout_seconds": 30, "no_progress_timeout_seconds": 30,
        }))
        .unwrap();
        let checkout = materialize_gate_candidate(
            &request,
            repo,
            RUN_ID,
            &crate::WorkspaceControl::default(),
        )?;
        request.verify_materialized_candidate(Path::new(&checkout.sync.remote_path))?;
        Ok(checkout)
    }

    fn checkout(&self, name: &str, base: &str) -> GateWorkspace {
        self.commit(name);
        self.materialize(base).unwrap()
    }
}

#[cfg(unix)]
#[test]
fn gate_checkouts_of_one_base_pack_its_history_once() {
    use std::os::unix::fs::PermissionsExt;

    crate::test_support::with_isolated_home(|home| {
        let fixture = GateHistoryFixture::new();
        let bin = home.path().join("pack-trace-bin");
        fs::create_dir(&bin).unwrap();
        let git = bin.join("git");
        // Count actual full-history writes, not just the number of packs left
        // in the cache. Bundle export uses --stdout, unlike checkout packing.
        fs::write(
            &git,
            r#"#!/bin/sh
if [ "$1" = pack-objects ] && [ "$2" = --quiet ] && [ "$3" = --revs ]; then
    revisions=$(cat)
    printf '%s\n' "$revisions" >> "$PACK_TRACE"
    printf '%s\n' "$revisions" | PATH="$REAL_GIT_PATH" git "$@"
else
    PATH="$REAL_GIT_PATH" exec git "$@"
fi
"#,
        )
        .unwrap();
        fs::set_permissions(git, fs::Permissions::from_mode(0o700)).unwrap();
        let trace = home.path().join("pack-trace");
        let path = std::env::var_os("PATH").unwrap();
        std::env::set_var("REAL_GIT_PATH", &path);
        std::env::set_var("PACK_TRACE", &trace);
        std::env::set_var(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
        );

        // Reverting to the ancestor's tree should pack only the new commit.
        let first = fixture.checkout("ancestor", &fixture.base);
        let second = fixture.checkout("second", &fixture.base);
        let head = |checkout: &GateWorkspace| {
            homeboy_core::git::run_git_trimmed(
                Path::new(&checkout.sync.remote_path),
                &["rev-parse", "HEAD"],
            )
            .unwrap()
        };
        assert_eq!(
            fs::read_to_string(&trace).unwrap(),
            format!(
                "{}\n{}\n^{}\n{}\n^{}\n",
                fixture.base,
                head(&first),
                fixture.base,
                head(&second),
                fixture.base
            ),
        );

        let packs = fixture
            .cache()
            .with_extension("gate-base")
            .join("history.git/objects/pack");
        let first_path = Path::new(&first.sync.remote_path);
        let private_index = fs::read_dir(first_path.join(".git/objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension().is_some_and(|ext| ext == "idx")
                    && !packs.join(path.file_name().unwrap()).exists()
            })
            .unwrap();
        let contents = homeboy_core::git::run_git_trimmed(
            first_path,
            &["verify-pack", "-v", private_index.to_str().unwrap()],
        )
        .unwrap();
        assert!(contents.starts_with(&head(&first)));
        assert!(contents.lines().any(|line| line == "non delta: 1 object"));
    });
}

#[cfg(unix)]
#[test]
fn a_newer_base_packs_only_its_new_commits() {
    use std::os::unix::fs::MetadataExt;

    crate::test_support::with_isolated_home(|_| {
        let fixture = GateHistoryFixture::new();
        fs::write(fixture.repo.path().join("stable"), "unchanged").unwrap();
        let base = fixture.commit("starting base");
        let first = fixture.materialize(&base).unwrap();
        let first_path = Path::new(&first.sync.remote_path);
        let stable = fixture.history().with_file_name("tree").join("stable");
        let inode = fs::metadata(&stable).unwrap().ino();
        let original = fixture.packs();
        assert_eq!(original.len(), 1);

        // The second move reuses a tree from the first incremental pack's
        // parent. Its already packed objects must not be written again.
        let mut packs = original.clone();
        for (content, count) in [("brand new", 3), ("starting base", 1)] {
            let tip = fixture.commit(content);
            let checkout = fixture.materialize(&tip).unwrap();
            let added = fixture.packs();
            assert!(packs.is_subset(&added));
            let new: Vec<_> = added.difference(&packs).collect();
            assert_eq!(new.len(), 1);
            let contents = fixture.git(&["verify-pack", "-v", new[0].to_str().unwrap()]);
            assert!(
                contents.lines().any(|line| line
                    == format!(
                        "non delta: {count} object{}",
                        if count == 1 { "" } else { "s" }
                    )),
                "{contents}"
            );
            assert_eq!(fs::metadata(&stable).unwrap().ino(), inode);
            assert_eq!(
                fs::read_to_string(Path::new(&checkout.sync.remote_path).join("content")).unwrap(),
                content
            );
            packs = added;
        }

        // Reaching the cap retires the old packs on the next move.
        for (content, expected) in [("fourth pack", 4), ("compacted", 1)] {
            let tip = fixture.commit(content);
            let _checkout = fixture.materialize(&tip).unwrap();
            assert_eq!(fixture.packs().len(), expected);
        }
        assert!(original.is_disjoint(&fixture.packs()));
        assert_eq!(
            fs::read_to_string(first_path.join("content")).unwrap(),
            "starting base"
        );
        homeboy_test_support::git::run(first_path, &["fsck", "--full"]);
    });
}

#[cfg(unix)]
#[test]
fn an_interrupted_base_update_is_never_used() {
    use std::os::unix::fs::PermissionsExt;

    crate::test_support::with_isolated_home(|home| {
        let fixture = GateHistoryFixture::new();
        let _first = fixture.materialize(&fixture.base).unwrap();
        let history = fixture.history();
        let tip = fixture.commit("next base");
        let bin = home.path().join("interrupt-bin");
        fs::create_dir(&bin).unwrap();
        let git = bin.join("git");
        let marker = home.path().join("interrupted");
        fs::write(
            &git,
            r#"#!/bin/sh
export PATH="$REAL_GIT_PATH"
if [ "$1" = --work-tree=../tree ] && [ "$2" = read-tree ] && [ "$3" = -m ]; then
    git "$@" || exit $?
    test "$(cat HEAD)" = "$OLD_TIP" && test ! -e "$PUBLISHED_HISTORY" || exit 2
    : > "$INTERRUPTED"
    exit 1
fi
exec git "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(git, fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::var_os("PATH").unwrap();
        std::env::set_var("REAL_GIT_PATH", &path);
        std::env::set_var("OLD_TIP", &fixture.base);
        std::env::set_var("PUBLISHED_HISTORY", &history);
        std::env::set_var("INTERRUPTED", &marker);
        std::env::set_var(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
        );
        let interrupted = fixture.materialize(&tip);
        std::env::set_var("PATH", path);
        assert!(interrupted.is_err());
        assert!(
            marker.exists(),
            "failed after updating the unpublished tree"
        );
        assert!(!history.exists());
        for base in [&fixture.base, &tip] {
            fixture.git(&["checkout", "--detach", base]);
            let checkout = fixture.materialize(base).unwrap();
            assert_eq!(checkout.sync.workspace_cleanliness, "gate_base_created");
        }
    });
}

#[cfg(unix)]
#[test]
fn a_base_without_shared_history_is_packed_new() {
    crate::test_support::with_isolated_home(|_| {
        let fixture = GateHistoryFixture::new();
        let _old = fixture.materialize(&fixture.base).unwrap();
        let old = fixture.packs();
        fixture.git(&["switch", "--orphan", "replacement"]);
        let tip = fixture.commit("unrelated root");
        let checkout = fixture.materialize(&tip).unwrap();
        assert_eq!(fixture.packs().len(), 1);
        assert!(old.is_disjoint(&fixture.packs()));
        let remote = Path::new(&checkout.sync.remote_path);
        assert!(
            homeboy_core::git::run_git_trimmed(remote, &["cat-file", "-e", &fixture.base]).is_err()
        );
        assert_eq!(
            homeboy_core::git::run_git_trimmed(remote, &["rev-list", "HEAD"]).unwrap(),
            tip
        );
    });
}

#[cfg(unix)]
#[test]
fn a_gate_cannot_change_history_shared_with_other_checkouts() {
    use std::os::unix::fs::MetadataExt;

    crate::test_support::with_isolated_home(|_| {
        let fixture = GateHistoryFixture::new();
        let first = fixture.checkout("first", &fixture.base);
        let second = fixture.checkout("second", &fixture.base);
        let first = Path::new(&first.sync.remote_path);
        let second = Path::new(&second.sync.remote_path);
        let cache = fixture.cache();
        let base = cache.with_extension("gate-base").join("history.git");
        for entry in fs::read_dir(base.join("objects/pack")).unwrap() {
            let entry = entry.unwrap();
            let cached = entry.metadata().unwrap();
            assert!(cached.permissions().readonly());
            for checkout in [first, second] {
                let pack = fs::metadata(checkout.join(".git/objects/pack").join(entry.file_name()))
                    .unwrap();
                assert_eq!((pack.dev(), pack.ino()), (cached.dev(), cached.ino()));
            }
        }
        let git = |args: &[&str]| homeboy_test_support::git::run(first, args);
        git(&["repack", "-a", "-d"]);
        git(&["gc", "--prune=now"]);
        fs::remove_dir_all(first.join(".git")).unwrap();
        for repo in [second, &*cache, &*base] {
            homeboy_test_support::git::run(repo, &["fsck", "--full"]);
        }
    });
}

#[cfg(unix)]
#[test]
fn gate_tree_seeds_pushed_commits_and_falls_back_for_an_unavailable_origin() {
    use homeboy_engine_primitives::phase_timing::{replace_sink, PhaseStatus};
    use std::sync::{Arc, Mutex};

    crate::test_support::with_isolated_home(|home| {
        let runner_root = tempfile::tempdir().unwrap();
        let controller = tempfile::tempdir().unwrap();
        local_runner(runner_root.path());
        let repo = controller.path();
        let git = |args: &[&str]| homeboy_test_support::git::run(repo, args);
        let commit = |content: &str| {
            fs::write(repo.join("content"), content).unwrap();
            git(&["add", "content"]);
            git(&["commit", "-qm", content]);
            homeboy_core::git::run_git_trimmed(repo, &["rev-parse", "HEAD"]).unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Homeboy Test"]);
        git(&["config", "user.email", "test@homeboy.invalid"]);
        let origin = "git@seed.example:fixture.git";
        let key = homeboy_engine_primitives::content_hash::sha256_hex(origin.as_bytes());
        let warm_cache = runner_root.path().join(format!(
            "_lab_workspaces/.homeboy-git-cache/{}.git",
            &key[..16]
        ));
        let warm_cache_git = warm_cache.to_str().unwrap();
        fs::create_dir_all(warm_cache.parent().unwrap()).unwrap();
        commit("older history already cached by the runner");
        git(&["clone", "--bare", ".", warm_cache_git]);
        let base = commit("pushed base");
        let upstream = home.path().join("upstream.git");
        git(&["clone", "--bare", ".", upstream.to_str().unwrap()]);
        let head = commit("local candidate");
        fs::write(repo.join("content"), "dirty candidate").unwrap();

        // Use the actual Git SSH transport and refspecs without opening any
        // connections. The SSH fixture either serves the bare repo or fails.
        let bin = home.path().join("seed-bin");
        fs::create_dir(&bin).unwrap();
        let ssh = bin.join("ssh");
        let trace = home.path().join("seed-trace");
        fs::write(
            &ssh,
            concat!(
                "#!/bin/sh\n",
                "test \"$GIT_TERMINAL_PROMPT\" = 0 && test \"$2\" = BatchMode=yes || exit 1\n",
                "printf '%s\\n' \"$3\" >> \"$SEED_TRACE\"\n",
                "if [ \"$3\" = git@unavailable.example ]; then echo 'Connection refused' >&2; exit 1; fi\n",
                "exec git upload-pack \"$SEED_UPSTREAM\"\n",
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        // with_isolated_home runs this test in its own process.
        let path = std::env::var_os("PATH").unwrap();
        std::env::set_var(
            "PATH",
            std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap(),
        );
        std::env::set_var("GIT_SSH_VARIANT", "simple");
        std::env::set_var("SEED_TRACE", &trace);
        std::env::set_var("SEED_UPSTREAM", &upstream);
        std::env::set_var("HOMEBOY_PRIVATE_PROXIED_SOURCE_HOSTS", "private.example");

        let spans = Arc::new(Mutex::new(Vec::new()));
        let captured = spans.clone();
        let previous = replace_sink(Some(Arc::new(move |span| {
            captured.lock().unwrap().push(span.clone());
        })));
        let run = |origin: &str| {
            git(&["config", "remote.origin.url", origin]);
            let candidate =
                homeboy_agents::agent_task_promotion::candidate_fingerprint(repo.to_str().unwrap())
                    .unwrap();
            let request: LabGateRequest = serde_json::from_value(serde_json::json!({
                "schema": "homeboy/agent-task-lab-gate-request/v2",
                "runner_id": RUNNER, "candidate": candidate, "index": 0,
                "argv": ["true"], "label": "fixture gate", "visibility": "visible",
                "reveal_policy": "full_evidence", "package_artifacts": [],
                "environment": {"base_ref": {"branch": "main", "sha": base}},
                "timeout_seconds": 30, "no_progress_timeout_seconds": 30,
            }))
            .unwrap();
            let workspace = materialize_gate_candidate(
                &request,
                repo,
                RUN_ID,
                &crate::WorkspaceControl::default(),
            )
            .unwrap();
            request
                .verify_materialized_candidate(Path::new(&workspace.sync.remote_path))
                .unwrap();
            workspace.sync.materialization_plan.clone()
        };
        let git_trace = home.path().join("gate-bundle-git-trace");
        let thin = {
            let _trace = homeboy_core::test_support::EnvVarGuard::set("GIT_TRACE", &git_trace);
            run(origin)
        };
        let commands = fs::read_to_string(git_trace).unwrap();
        assert!(commands.contains(" bundle create "), "{commands}");
        assert!(!commands.contains(" worktree add "), "{commands}");
        assert!(
            homeboy_core::git::run_git_trimmed(
                &upstream,
                &["rev-parse", "--verify", &format!("{head}^{{commit}}")],
            )
            .is_err(),
            "materialization must not publish the candidate to origin"
        );
        assert_eq!(
            homeboy_core::git::run_git_trimmed(
                &warm_cache,
                &["rev-parse", "refs/homeboy/gate-tip"]
            )
            .unwrap(),
            head
        );
        assert_eq!(
            homeboy_core::git::run_git_trimmed(
                &warm_cache,
                &["rev-parse", &format!("refs/homeboy/{base}")]
            )
            .unwrap(),
            base
        );
        let full = run("git@unavailable.example:fixture.git");
        let private = run("git@private.example:fixture.git");
        assert_eq!(
            private.actual_materialization_mode.as_deref(),
            Some("controller_bundle")
        );
        assert_eq!(private.bundle_bytes, full.bundle_bytes);
        assert_eq!(full.fallback_reason.as_deref(), Some("origin_unreachable"));
        assert!(private.fallback_reason.is_none());
        git(&["push", upstream.to_str().unwrap(), "HEAD:refs/heads/main"]);
        let patch_only = run("git@seed.example:another-cache.git");
        let reused = run(origin);
        replace_sink(previous);

        assert_eq!(
            thin.actual_materialization_mode.as_deref(),
            Some("runner_origin_fetch")
        );
        assert_eq!(
            thin.controller_git_bundle.as_ref().unwrap().prerequisites,
            [base]
        );
        assert_eq!(
            full.actual_materialization_mode.as_deref(),
            Some("controller_bundle")
        );
        assert!(full
            .controller_git_bundle
            .as_ref()
            .unwrap()
            .prerequisites
            .is_empty());
        assert!(thin.bundle_bytes.unwrap() > 0);
        assert!(full.bundle_bytes.unwrap() > thin.bundle_bytes.unwrap());
        assert_eq!(
            patch_only.actual_materialization_mode.as_deref(),
            Some("runner_origin_fetch")
        );
        assert_eq!(patch_only.bundle_bytes, Some(0));
        assert!(patch_only.controller_git_bundle.is_none());
        assert_eq!(
            reused.actual_materialization_mode.as_deref(),
            Some("runner_object_cache")
        );
        assert_eq!(reused.bundle_bytes, Some(0));

        let trace = fs::read_to_string(trace).unwrap();
        assert!(trace.lines().any(|host| host == "git@seed.example"));
        assert!(trace.lines().any(|host| host == "git@unavailable.example"));
        assert!(!trace.lines().any(|host| host == "git@private.example"));

        let spans = spans.lock().unwrap();
        let fetch: Vec<_> = spans
            .iter()
            .filter(|span| {
                span.id.ends_with(".runner_fetch") && span.status != PhaseStatus::Running
            })
            .map(|span| span.status)
            .collect();
        assert_eq!(
            fetch,
            [PhaseStatus::Ok, PhaseStatus::Failed, PhaseStatus::Ok]
        );
        let transfers: Vec<_> = spans
            .iter()
            .filter(|span| span.id.ends_with(".transfer") && span.status != PhaseStatus::Running)
            .collect();
        assert_eq!(transfers.len(), 5);
        for (span, plan) in transfers
            .into_iter()
            .zip([thin, full, private, patch_only, reused])
        {
            assert_eq!(span.attributes["bundle_bytes"], plan.bundle_bytes.unwrap());
            assert_eq!(
                span.attributes["materialization_path"],
                plan.actual_materialization_mode.unwrap()
            );
        }
    });
}

/// #20079: the controller checkout's branch advances (release commits touching
/// Cargo.toml, Cargo.lock and the changelog) after the candidate was
/// fingerprinted. The Lab gate workspace is still exactly the candidate.
#[test]
fn candidate_whose_base_advances_after_preparation_still_gates_the_candidate_tree() {
    use homeboy_agents::agent_task_gate::placement::candidate_subpath;

    crate::test_support::with_isolated_home(|_| {
        let runner_root = tempfile::tempdir().expect("runner root");
        let controller = tempfile::tempdir().expect("controller checkout");
        local_runner(runner_root.path());
        let repo = controller.path();
        let git = |args: &[&str]| homeboy_test_support::git::run(repo, args);
        let release = |version: &str| {
            fs::write(
                repo.join("Cargo.toml"),
                format!("version = \"{version}\"\n"),
            )
            .unwrap();
            fs::write(repo.join("Cargo.lock"), format!("lock {version}\n")).unwrap();
            fs::write(repo.join("docs/changelog.md"), format!("# {version}\n")).unwrap();
            git(&["add", "."]);
            git(&["commit", "-qm", &format!("release: v{version}")]);
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Homeboy Test"]);
        git(&["config", "user.email", "test@homeboy.invalid"]);
        fs::create_dir_all(repo.join("docs")).unwrap();
        release("0.1.0");

        let candidate = homeboy_agents::agent_task_promotion::candidate_fingerprint(
            &repo.display().to_string(),
        )
        .expect("candidate fingerprint");
        let request: LabGateRequest = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/agent-task-lab-gate-request/v2",
            "runner_id": RUNNER,
            "candidate_subpath": candidate_subpath(repo, &candidate).expect("subpath"),
            "candidate": candidate,
            "index": 0,
            "argv": ["true"],
            "label": "true",
            "visibility": "visible",
            "reveal_policy": "full_evidence",
            "environment": {},
            "package_artifacts": [],
            "declared_plan": null,
            "timeout_seconds": 30,
            "no_progress_timeout_seconds": 30,
        }))
        .expect("Lab gate request");

        // Main advances in the controller checkout while the Cook runs.
        release("0.2.0");

        let workspace =
            materialize_gate_candidate(&request, repo, RUN_ID, &crate::WorkspaceControl::default())
                .expect("materialize candidate");
        let remote = Path::new(&workspace.sync.remote_path);
        request
            .verify_materialized_candidate(remote)
            .expect("the gate workspace is the candidate, not the advanced base");
        assert_eq!(
            fs::read_to_string(remote.join("Cargo.toml")).unwrap(),
            "version = \"0.1.0\"\n"
        );
        let worktrees = homeboy_core::git::run_git(repo, &["worktree", "list"], "list").unwrap();
        assert_eq!(
            worktrees.lines().count(),
            1,
            "the pinned candidate checkout is removed: {worktrees}"
        );
    });
}
