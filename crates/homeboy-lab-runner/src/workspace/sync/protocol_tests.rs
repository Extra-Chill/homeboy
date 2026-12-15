use super::protocol::*;
use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[test]
fn removed_materialization_paths_name_operation_and_owning_side() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("removed");
    fs::write(&path, b"candidate").unwrap();
    fs::remove_file(&path).unwrap();
    let controller = match super::blobs::Source::new(path.clone(), "sha256:unused".into()) {
        Ok(_) => panic!("removed source must fail"),
        Err(error) => error,
    };
    let runner = materialization_plan(&path).unwrap_err();
    for (error, side, operation) in [
        (controller, "controller", "metadata"),
        (runner, "runner", "read"),
    ] {
        assert!(error.message.contains(&path.display().to_string()));
        assert!(error.message.contains(side));
        assert!(error.message.contains(operation));
        assert_eq!(error.details["path"], serde_json::json!(path));
        assert_eq!(error.details["side"], side);
        assert_eq!(error.details["operation"], operation);
        assert_eq!(error.details["gate_disposition"], "unavailable");
        assert_eq!(error.retryable, Some(true));
    }
}

fn fixture(transport: &Path, destination: &Path) -> CommitRequest {
    fs::create_dir_all(transport.join("0/source")).unwrap();
    fs::write(transport.join("0/source/file"), b"exact\0bytes\xff").unwrap();
    let options = RunnerWorkspaceSyncOptions {
        path: transport.join("0/source").display().to_string(),
        mode: RunnerWorkspaceSyncMode::Snapshot,
        controller_routed_git: false,
        changed_since_base: None,
        git_fetch_refs: Vec::new(),
        snapshot_includes: Vec::new(),
        exact_snapshot: false,
        allow_dirty_lab_workspace: false,
        validation_dependency_ids: None,
        run_isolation_token: None,
    };
    let source = transport.join("0/source");
    let (snapshot, _, manifest, hash) =
        snapshot_content_controlled(&source, &[], &[], &WorkspaceControl::default()).unwrap();
    let remote = destination.display().to_string();
    let metadata = workspace_metadata(WorkspaceMetadataRequest {
        runner_id: "protocol",
        local_path: &source,
        remote_path: &remote,
        sync_mode: options.mode,
        actual_materialization_mode: Some("filesystem_snapshot"),
        fallback_reason: None,
        source_transfer: None,
        snapshot_identity: &snapshot,
        snapshot_excludes: &[],
        content_manifest: Some(manifest.clone()),
        run_id: None,
        cleanup_policy: ResourceCleanupPolicy::DeleteOnSuccess,
    });
    fs::create_dir(transport.join("blobs")).unwrap();
    fs::rename(
        source.join("file"),
        transport
            .join("blobs")
            .join(super::blobs::key(manifest.entries[0].sha256.as_deref().unwrap()).unwrap()),
    )
    .unwrap();
    fs::remove_dir(&source).unwrap();
    CommitRequest {
        lab_contract_version: homeboy_lab_contract::LAB_CONTRACT_VERSION,
        roots: vec![CommitRoot {
            summary: RootSummary {
                remote_path: remote,
                object_cache: String::new(),
                manifest,
                content_hash: hash,
                exact_snapshot: false,
                gate_tree: None,
            },
            metadata,
            install_git: None,
            prepared_git: false,
            source_evidence: None,
        }],
    }
}

#[test]
fn snapshot_git_installs_cached_head_without_a_bundle() {
    let root = tempfile::tempdir().unwrap();
    let incoming = tempfile::tempdir_in(root.path()).unwrap();
    let destination = root.path().join("workspace");
    let cache = root.path().join("cache.git");
    fs::create_dir(&cache).unwrap();
    let git = |args: &[&str]| {
        homeboy_core::git::run_git(&cache, args, "prepare cached Git fixture").unwrap()
    };
    git(&["init", "--bare"]);
    let tree = git(&["mktree"]);
    let head = git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.test",
        "commit-tree",
        tree.trim(),
        "-m",
        "base",
    ]);
    let head = head.trim();
    git(&["update-ref", &format!("refs/homeboy/{head}"), head]);

    let mut request = fixture(incoming.path(), &destination);
    request.roots[0].summary.object_cache = cache.display().to_string();
    request.roots[0].metadata.source_commit = Some(head.into());
    request.roots[0].install_git = Some(GitInstall {
        head: head.into(),
        branch: None,
        remote_url: "https://example.invalid/repo.git".into(),
        sha256: String::new(),
        from_cache: true,
        prerequisites: Vec::new(),
        retain: Vec::new(),
    });
    write_json(&incoming.path().join("commit.json"), &request).unwrap();
    materialization_commit(incoming.path()).unwrap();
    assert_eq!(
        homeboy_core::git::run_git_trimmed(&destination, &["rev-parse", "HEAD"]).unwrap(),
        head
    );
    assert_eq!(
        fs::read(destination.join("file")).unwrap(),
        b"exact\0bytes\xff"
    );
}

#[test]
fn fresh_materializations_do_not_share_mutable_inodes() {
    let root = tempfile::tempdir().unwrap();
    let mut destinations = Vec::new();
    for name in ["first", "second"] {
        let incoming = tempfile::tempdir_in(root.path()).unwrap();
        let destination = root.path().join(name);
        let request = fixture(incoming.path(), &destination);
        write_json(&incoming.path().join("commit.json"), &request).unwrap();
        materialization_commit(incoming.path()).unwrap();
        let file = destination.join("file");
        destinations.push(file);
    }
    fs::write(&destinations[0], b"build mutation").unwrap();
    assert_eq!(fs::read(&destinations[1]).unwrap(), b"exact\0bytes\xff");
}

#[test]
fn commit_rejects_corrupt_bytes_before_publishing_anything() {
    let root = tempfile::tempdir().unwrap();
    let incoming = tempfile::tempdir_in(root.path()).unwrap();
    let destination = root.path().join("workspace");
    let request = fixture(incoming.path(), &destination);
    write_json(&incoming.path().join("commit.json"), &request).unwrap();
    let blob = fs::read_dir(incoming.path().join("blobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(blob, b"corrupt").unwrap();
    assert!(
        format!("{:?}", materialization_commit(incoming.path()).unwrap_err())
            .contains("digest mismatch")
    );
    assert!(!destination.exists());
    assert!(!Path::new(
        &homeboy_lab_contract::lab::handoff::runner_workspace_metadata_path(
            destination.to_str().unwrap()
        )
    )
    .exists());
}

#[test]
fn interrupted_commit_replay_converges_without_replacing_another_lease() {
    let root = tempfile::tempdir().unwrap();
    let incoming = tempfile::tempdir_in(root.path()).unwrap();
    let destination = root.path().join("workspace");
    let mut request = fixture(incoming.path(), &destination);
    write_json(&incoming.path().join("commit.json"), &request).unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = cancelled.clone();
    let installed = destination.clone();
    let control =
        WorkspaceControl::new(homeboy_core::cooperative_control::CooperativeControl::new(
            Instant::now() + Duration::from_secs(30),
            Arc::new(move || stop.load(Ordering::SeqCst)),
        ))
        .with_checkpoint_observer(Arc::new(move || {
            if installed.exists() {
                cancelled.store(true, Ordering::SeqCst);
                return Err(io("cancelled after publish"));
            }
            Ok(())
        }));
    assert!(materialization_commit_controlled(incoming.path(), &control).is_err());
    assert!(destination.exists());
    assert!(
        Path::new(
            &homeboy_lab_contract::lab::handoff::runner_workspace_metadata_path(
                destination.to_str().unwrap()
            )
        )
        .exists(),
        "metadata precedes visibility"
    );
    // A reconnect re-sends the immutable stream. The existing complete tree is
    // verified, not replaced, and the same lease remains authoritative.
    // Blob replay recreates the temporary assembled root.

    materialization_commit(incoming.path()).unwrap();
    assert_eq!(
        fs::read(destination.join("file")).unwrap(),
        b"exact\0bytes\xff"
    );
    request.roots[0].metadata.workspace_lease = Some("workspace:another-job".into());
    write_json(&incoming.path().join("commit.json"), &request).unwrap();
    assert!(
        format!("{:?}", materialization_commit(incoming.path()).unwrap_err())
            .contains("another lease")
    );
}

#[test]
fn two_root_commit_reuses_review_dependency_without_lease_metadata() {
    let root = tempfile::tempdir().unwrap();
    let incoming = tempfile::tempdir_in(root.path()).unwrap();
    let candidate = root.path().join("candidate");
    let dependency = root.path().join("dependency");
    // The Git/review path materializes dependency snapshots and source evidence
    // but does not create a RunnerWorkspaceMetadata record for that sibling.
    fs::create_dir(&dependency).unwrap();
    fs::write(dependency.join("file"), b"old prepared dependency").unwrap();
    let mut request = fixture(incoming.path(), &candidate);
    let mut second: CommitRoot =
        serde_json::from_value(serde_json::to_value(&request.roots[0]).unwrap()).unwrap();
    second.summary.remote_path = dependency.display().to_string();
    second.metadata.remote_path = second.summary.remote_path.clone();
    second.source_evidence = Some("dependency-source-evidence".into());
    request.roots.push(second);
    write_json(&incoming.path().join("commit.json"), &request).unwrap();
    materialization_commit(incoming.path()).unwrap();
    for path in [&candidate, &dependency] {
        assert_eq!(fs::read(path.join("file")).unwrap(), b"exact\0bytes\xff");
    }
    let evidence = homeboy_lab_contract::lab::handoff::runner_workspace_lab_source_evidence_path(
        dependency.to_str().unwrap(),
    );
    assert_eq!(
        fs::read_to_string(evidence).unwrap(),
        "dependency-source-evidence"
    );
    // Repeated Cook preflights accept the same complete sibling too.
    materialization_commit(incoming.path()).unwrap();
}

#[test]
fn commit_refuses_contract_drift_since_plan() {
    let root = tempfile::tempdir().unwrap();
    let incoming = tempfile::tempdir_in(root.path()).unwrap();
    let destination = root.path().join("workspace");
    let mut request = fixture(incoming.path(), &destination);
    request.lab_contract_version += 1;
    write_json(&incoming.path().join("commit.json"), &request).unwrap();
    let error = format!("{:?}", materialization_commit(incoming.path()).unwrap_err());
    assert!(error.contains(&format!(
        "Lab contract version mismatch: received {}, expected {}",
        request.lab_contract_version,
        homeboy_lab_contract::LAB_CONTRACT_VERSION
    )));
    assert!(!destination.exists());
}

#[test]
fn plan_capacity_response_includes_aggregate_requirements() {
    let root = tempfile::tempdir().unwrap();
    let incoming = tempfile::tempdir_in(root.path()).unwrap();
    let commit = fixture(incoming.path(), &root.path().join("workspace"));
    let request = PlanRequest {
        lab_contract_version: commit.lab_contract_version,
        roots: commit.roots.into_iter().map(|root| root.summary).collect(),
        gate_seed_runner_id: None,
        cook_probe: None,
    };
    write_json(&incoming.path().join("plan.json"), &request).unwrap();
    let response: PlanResponse =
        serde_json::from_value(materialization_plan(&incoming.path().join("plan.json")).unwrap())
            .unwrap();
    assert_eq!(response.tips.len(), 1);
    assert_eq!(
        response.missing,
        super::blobs::inventory(&request.roots)
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>()
    );
}

#[test]
fn plan_accepts_different_build_with_same_contract_and_refuses_contract_mismatch() {
    let root = tempfile::tempdir().unwrap();
    let incoming = tempfile::tempdir_in(root.path()).unwrap();
    let destination = root.path().join("workspace");
    let commit = fixture(incoming.path(), &destination);
    let version = homeboy_lab_contract::LAB_CONTRACT_VERSION;
    // Keep the old identity field in this wire fixture: before contract-based
    // compatibility this request failed with "runner build identity mismatch".
    let mut request = serde_json::json!({
        "identity": "homeboy 0.0.0+different-build",
        "lab_contract_version": version,
        "roots": commit.roots.into_iter().map(|root| root.summary).collect::<Vec<_>>(),
    });
    let input = incoming.path().join("plan.json");
    write_json(&input, &request).unwrap();
    let response = materialization_plan_controlled(&input, &WorkspaceControl::default()).unwrap();
    assert_eq!(response["lab_contract_version"], version);
    assert!(!destination.exists());

    request["lab_contract_version"] = (version + 1).into();
    write_json(&input, &request).unwrap();
    let error = materialization_plan_controlled(&input, &WorkspaceControl::default()).unwrap_err();
    assert!(format!("{error:?}").contains(&format!(
        "Lab contract version mismatch: received {}, expected {version}",
        version + 1
    )));
    assert!(!destination.exists());
}

/// #20279: a protocol child that fails without stderr, or is killed by a
/// signal, must still name its action and exit status in both the message and
/// the structured details, never a bare `IO error` with an empty `error`.
#[cfg(unix)]
#[test]
fn protocol_child_failure_reports_action_and_status_without_stderr() {
    let run = |script: &str| {
        std::process::Command::new("sh")
            .args(["-c", script])
            .output()
            .unwrap()
    };
    for action in [
        "build batch Git bundle",
        "install materialization Git metadata",
    ] {
        let silent = child_output(run("exit 7"), action).unwrap_err();
        assert_ne!(silent.message, "IO error");
        assert!(silent.message.contains(action), "{}", silent.message);
        assert!(
            silent.message.contains("exit status 7"),
            "{}",
            silent.message
        );
        assert!(
            silent.message.contains("without stdout or stderr"),
            "{}",
            silent.message
        );
        assert_eq!(silent.details["action"], action);
        assert_eq!(silent.details["exit_code"], 7);
        assert_eq!(silent.details["signal"], serde_json::Value::Null);
        assert_eq!(silent.details["stderr"], "");
        assert_eq!(
            silent.details["context"],
            "workspace materialization protocol"
        );

        let partial = child_output(run("printf progress; exit 3"), action).unwrap_err();
        assert!(
            partial.message.contains("stdout: progress"),
            "{}",
            partial.message
        );
        assert_eq!(partial.details["stdout"], "progress");

        let killed = child_output(run("kill -KILL $$"), action).unwrap_err();
        assert!(killed.message.contains(action), "{}", killed.message);
        assert!(
            killed.message.contains("terminated by signal 9"),
            "{}",
            killed.message
        );
        assert_eq!(killed.details["action"], action);
        assert_eq!(killed.details["signal"], 9);
        assert_eq!(killed.details["exit_code"], -1);
        assert_eq!(killed.retryable, Some(true));
        assert_eq!(
            killed.details["context"],
            "workspace materialization protocol"
        );
    }
}

/// The runner commit endpoint routes a failed Git metadata install through the
/// same evidence instead of the child's (possibly empty) stderr alone.
#[test]
fn failed_git_metadata_install_names_the_action_and_exit_status() {
    let root = tempfile::tempdir().unwrap();
    let incoming = tempfile::tempdir_in(root.path()).unwrap();
    let destination = root.path().join("workspace");
    let mut request = fixture(incoming.path(), &destination);
    request.roots[0].summary.object_cache = root.path().join("cache").display().to_string();
    request.roots[0].install_git = Some(GitInstall {
        from_cache: false,
        head: "0123456789abcdef0123456789abcdef01234567".into(),
        branch: None,
        remote_url: "https://example.invalid/repo.git".into(),
        sha256: "0".repeat(64),
        prerequisites: Vec::new(),
        retain: Vec::new(),
    });
    fs::write(incoming.path().join("0/workspace.bundle"), b"").unwrap();
    write_json(&incoming.path().join("commit.json"), &request).unwrap();
    let error = materialization_commit(incoming.path()).unwrap_err();
    assert_ne!(error.message, "IO error");
    assert!(
        error
            .message
            .contains("install materialization Git metadata"),
        "{}",
        error.message
    );
    assert!(error.message.contains("exit status"), "{}", error.message);
    assert_eq!(
        error.details["action"],
        "install materialization Git metadata"
    );
    assert!(error.details["exit_code"].is_i64(), "{:?}", error.details);
    assert!(!destination.exists());
}
