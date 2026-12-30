use super::*;

#[test]
fn reuse_and_expiry_serialize_on_the_same_digest() {
    use std::time::{Duration, SystemTime};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("store");
    let source = temp.path().join("source");
    fs::write(&source, "fixture").unwrap();
    let (digest, size_bytes, directory) = inspect(&source).unwrap();
    let input = GateInput {
        id: "capture".into(),
        source: String::new(),
        env: "CAPTURE".into(),
        digest,
        size_bytes,
        directory,
    };
    assert!(!input.materialize(&source, &root).unwrap());
    let path = input.path_in(&root).unwrap();
    let age = || {
        fs::File::open(path.with_file_name("input.complete"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 86_400))
            .unwrap();
    };
    // Force both orderings without a timing-dependent race.
    age();
    let (_, lease) = input.open(&root).unwrap();
    age();
    let expire = || sweep(std::slice::from_ref(&root), None, 1, true, 100, None, None).unwrap();
    assert_eq!(expire().applied_count, 0);
    assert!(input.materialize(&source, &root).unwrap());
    drop(lease);
    assert_eq!(expire().applied_count, 0);
    age();
    assert_eq!(expire().applied_count, 1);
    let error = input.open(&root).unwrap_err();
    for text in [
        &input.id,
        &input.digest,
        "expired after being unused",
        "supply it again",
    ] {
        assert!(error.details["problem"].as_str().unwrap().contains(text));
    }
    assert!(!input.materialize(&source, &root).unwrap());
    assert_eq!(
        fs::read_to_string(input.open(&root).unwrap().0).unwrap(),
        "fixture"
    );
}

#[test]
fn admitted_gate_reads_snapshot_and_replays_after_source_mutation() {
    let _home = homeboy_core::test_support::HomeGuard::new();
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("marker"), "admitted bytes").unwrap();
    let root = store_root().unwrap();
    let mut policy = AgentTaskGateEnvironmentPolicy {
        hydrate_rust_cache: false,
        hydrate_dependencies: false,
        data_inputs: vec![GateInput {
            id: "capture".into(),
            source: source.display().to_string(),
            env: "CAPTURE".into(),
            digest: String::new(),
            size_bytes: 0,
            directory: false,
        }],
        ..Default::default()
    };
    admit(&mut policy, &root).unwrap();
    let input = &policy.data_inputs[0];
    assert!(input.source.is_empty());
    assert_eq!(input.size_bytes, 14);
    assert!(input.digest.starts_with("sha256:"));
    fs::write(source.join("marker"), "changed").unwrap();
    assert!(input.materialize(&source, &root).unwrap());
    let report = run_gate_command_with_supervision(
        temp.path(),
        1,
        "test \"$(cat \"$CAPTURE/marker\")\" = 'admitted bytes'",
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
        None,
        None,
        &policy,
        &[],
    )
    .unwrap();
    assert_eq!(report.status, AgentTaskGateStatus::Succeeded);
    assert_eq!(report.environment.data_inputs, policy.data_inputs);
    // The default store lives under the hermetic runner's HOME. Sealed tree
    // directories must be writable again before that runner removes its root.
    assert!(std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(input.path_in(&root).unwrap())
        .status()
        .unwrap()
        .success());
}

#[cfg(unix)]
#[test]
fn admission_refusal_names_the_symlinked_input() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("capture-target");
    fs::create_dir(&target).unwrap();
    let link = temp.path().join("capture");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut policy = AgentTaskGateEnvironmentPolicy {
        data_inputs: vec![GateInput {
            id: "capture".into(),
            source: link.display().to_string(),
            env: "CAPTURE".into(),
            digest: String::new(),
            size_bytes: 0,
            directory: false,
        }],
        ..Default::default()
    };
    let error = admit(&mut policy, temp.path()).unwrap_err();
    assert_eq!(
        error.details["problem"],
        format!(
            "input `capture` ({}): input is a symbolic link; declare its resolved target instead",
            link.display()
        )
    );
}

#[test]
fn caller_data_limit_refuses_oversize_input_until_machine_config_is_raised() {
    use homeboy_core::defaults::{config_path, reset_config_cache_for_test};

    homeboy_core::test_support::with_isolated_home(|home| {
        let source = home.path().join("capture");
        let size = 1_073_741_825;
        fs::File::create(&source).unwrap().set_len(size).unwrap();
        let root = home.path().join("store");
        let mut policy = AgentTaskGateEnvironmentPolicy {
            data_inputs: vec![GateInput {
                id: "capture".into(),
                source: source.display().to_string(),
                env: "CAPTURE".into(),
                digest: String::new(),
                size_bytes: 0,
                directory: false,
            }],
            ..Default::default()
        };

        let error = admit(&mut policy, &root).unwrap_err();
        let problem = error.details["problem"].as_str().unwrap();
        assert!(problem.contains("exceeds 1073741824 bytes"), "{problem}");
        assert!(
            problem.contains("agent_task.max_caller_data_bytes"),
            "{problem}"
        );
        assert!(!root.exists());

        let path = PathBuf::from(config_path().unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            r#"{"agent_task":{"max_caller_data_bytes":1073741825}}"#,
        )
        .unwrap();
        reset_config_cache_for_test();
        admit(&mut policy, &root).unwrap();
        let input = &policy.data_inputs[0];
        assert!(input.source.is_empty());
        assert_eq!(input.size_bytes, size);
        assert_eq!(
            fs::metadata(input.path_in(&root).unwrap()).unwrap().len(),
            size
        );
    });
}

/// Concurrent Cooks admitting the same input race to publish its one
/// content-addressed snapshot. Every racer gets the verified snapshot; the
/// losers' rename onto the published directory is not an admission failure.
#[test]
fn concurrent_admissions_of_one_input_share_its_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    for index in 0..200 {
        fs::write(source.join(format!("file-{index}")), "bytes").unwrap();
    }
    let root = temp.path().join("store");
    let (digest, size_bytes, directory) = inspect(&source).unwrap();
    let input = GateInput {
        id: "capture".into(),
        source: String::new(),
        env: "CAPTURE".into(),
        digest,
        size_bytes,
        directory,
    };
    let barrier = std::sync::Barrier::new(8);
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    input.materialize(&source, &root)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    for result in &results {
        assert!(result.is_ok(), "{result:?}");
    }
    input.verify(&input.path_in(&root).unwrap()).unwrap();
    // Snapshots are sealed read-only; unseal so the temp dir can be removed.
    std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(&root)
        .status()
        .unwrap();
}
