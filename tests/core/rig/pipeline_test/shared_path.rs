//! Shared-path pipeline-step end-to-end tests.

#![cfg(unix)]

use std::collections::HashMap;
use std::fs;

use crate::pipeline::{cleanup_shared_paths, run_pipeline};
use crate::spec::{PipelineStep, RigSpec, SharedPathOp, SharedPathSpec};
use homeboy_core::test_support::with_isolated_home;

fn rig_with_shared_path(id: &str, shared: SharedPathSpec, op: SharedPathOp) -> RigSpec {
    let mut pipeline = HashMap::new();
    pipeline.insert(
        "up".to_string(),
        vec![PipelineStep::SharedPath {
            step_id: None,
            depends_on: Vec::new(),
            op,
        }],
    );
    RigSpec {
        effective_component_paths: Default::default(),
        workloads: Default::default(),
        id: id.to_string(),
        description: String::new(),
        components: Default::default(),
        services: Default::default(),
        symlinks: Vec::new(),
        shared_paths: vec![shared],
        resources: Default::default(),
        lifecycle: Default::default(),
        requirements: Default::default(),
        pipeline,
        bench: None,
        fuzz: None,
        trace: Default::default(),
        bench_workloads: Default::default(),
        trace_workloads: Default::default(),
        fuzz_workloads: Default::default(),
        trace_workload_defaults: Default::default(),
        trace_variants: Default::default(),
        trace_profiles: Default::default(),
        trace_experiments: Default::default(),
        trace_guardrails: Default::default(),
        bench_profiles: Default::default(),
        bench_setting_presets: Default::default(),
        fuzz_profiles: Default::default(),
    }
}

fn shared(link: &std::path::Path, target: &std::path::Path) -> SharedPathSpec {
    SharedPathSpec {
        link: link.to_string_lossy().into_owned(),
        target: target.to_string_lossy().into_owned(),
    }
}

#[test]
fn test_shared_path_ensure_leaves_existing_local_directory_unowned() {
    with_isolated_home(|_home| {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let target = tmp.path().join("primary-node_modules");
        let link = tmp.path().join("worktree-node_modules");
        fs::create_dir(&target).expect("target dir");
        fs::create_dir(&link).expect("local deps dir");

        let rig =
            rig_with_shared_path("shared-local", shared(&link, &target), SharedPathOp::Ensure);
        let out =
            run_pipeline(&crate::state::test_state_store(), &rig, "up", true).expect("pipeline");
        assert!(out.is_success(), "existing local directory should pass");
        assert!(link.is_dir());
        assert!(!link.is_symlink());

        let state = crate::state::test_state_store()
            .load(&rig.id)
            .expect("state");
        assert!(
            state.shared_paths.is_empty(),
            "local deps are not rig-owned"
        );
    });
}

#[test]
fn test_shared_path_symlink_ownership_cases() {
    #[derive(Clone, Copy)]
    enum Case {
        OwnedCleanup,
        UnownedMatchingCleanup,
        WrongTargetRefused,
        OwnedDriftRepaired,
    }
    use Case::*;

    for (id, case) in [
        ("shared-cleanup", OwnedCleanup),
        ("shared-unowned", UnownedMatchingCleanup),
        ("shared-wrong-symlink", WrongTargetRefused),
        ("shared-owned-drift", OwnedDriftRepaired),
    ] {
        with_isolated_home(|_home| {
            let tmp = tempfile::tempdir().expect("tmpdir");
            let target = tmp.path().join("primary-node_modules");
            let other = tmp.path().join("other-node_modules");
            let link = tmp.path().join("worktree-node_modules");
            fs::create_dir(&target).expect("target dir");
            fs::create_dir(&other).expect("other dir");

            match case {
                Case::UnownedMatchingCleanup => {
                    std::os::unix::fs::symlink(&target, &link).expect("preexisting symlink")
                }
                Case::WrongTargetRefused => {
                    std::os::unix::fs::symlink(&other, &link).expect("preexisting symlink")
                }
                Case::OwnedDriftRepaired => {
                    // An earlier `up` linked the path to a target the rig
                    // no longer declares; the link stays rig-owned.
                    let earlier =
                        rig_with_shared_path(id, shared(&link, &other), SharedPathOp::Ensure);
                    run_pipeline(&crate::state::test_state_store(), &earlier, "up", true)
                        .expect("earlier up");
                    assert_eq!(fs::read_link(&link).expect("read link"), other);
                }
                Case::OwnedCleanup => {}
            }

            let rig = rig_with_shared_path(id, shared(&link, &target), SharedPathOp::Ensure);
            let out = run_pipeline(&crate::state::test_state_store(), &rig, "up", true)
                .expect("pipeline runs");

            match case {
                Case::OwnedCleanup => {
                    assert!(out.is_success(), "outcomes: {:?}", out.steps);
                    assert_eq!(fs::read_link(&link).expect("read link"), target);
                    let state = crate::state::test_state_store()
                        .load(&rig.id)
                        .expect("state");
                    let key = link.to_string_lossy().into_owned();
                    assert_eq!(
                        state.shared_paths.get(&key).expect("owned").target,
                        target.to_string_lossy(),
                        "created symlink is recorded as rig-owned"
                    );
                    cleanup_shared_paths(&crate::state::test_state_store(), &rig).expect("cleanup");
                    assert!(!link.exists(), "owned symlink removed");
                    let state = crate::state::test_state_store()
                        .load(&rig.id)
                        .expect("state");
                    assert!(state.shared_paths.is_empty(), "ownership marker cleared");
                }
                Case::UnownedMatchingCleanup => {
                    assert!(out.is_success(), "existing matching symlink should pass");
                    cleanup_shared_paths(&crate::state::test_state_store(), &rig).expect("cleanup");
                    assert!(link.is_symlink(), "unowned symlink is left alone");
                }
                Case::WrongTargetRefused => {
                    assert!(!out.is_success(), "wrong symlink should fail");
                    assert_eq!(fs::read_link(&link).expect("read link"), other);
                }
                Case::OwnedDriftRepaired => {
                    assert!(out.is_success(), "outcomes: {:?}", out.steps);
                    assert_eq!(
                        fs::read_link(&link).expect("read link"),
                        target,
                        "re-running up repairs drift on a rig-owned link"
                    );
                }
            }
        });
    }
}

#[test]
fn test_shared_path_ensure_rejects_broken_matching_symlink() {
    with_isolated_home(|_home| {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let target = tmp.path().join("missing-primary-node_modules");
        let link = tmp.path().join("worktree-node_modules");
        std::os::unix::fs::symlink(&target, &link).expect("preexisting symlink");

        let rig = rig_with_shared_path(
            "shared-broken-symlink",
            shared(&link, &target),
            SharedPathOp::Ensure,
        );
        let out = run_pipeline(&crate::state::test_state_store(), &rig, "up", true)
            .expect("pipeline runs");
        assert!(!out.is_success(), "broken dependency symlink should fail");
        assert!(link.is_symlink(), "ensure must not remove broken symlink");
    });
}

#[test]
fn test_shared_path_verify_accepts_local_directory_and_rejects_missing() {
    with_isolated_home(|_home| {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let target = tmp.path().join("primary-node_modules");
        let local = tmp.path().join("local-node_modules");
        let missing = tmp.path().join("missing-node_modules");
        fs::create_dir(&target).expect("target dir");
        fs::create_dir(&local).expect("local dir");

        let local_rig = rig_with_shared_path(
            "shared-verify-local",
            shared(&local, &target),
            SharedPathOp::Verify,
        );
        let local_out = run_pipeline(&crate::state::test_state_store(), &local_rig, "up", true)
            .expect("local verify");
        assert!(local_out.is_success(), "local deps satisfy verify");

        let missing_rig = rig_with_shared_path(
            "shared-verify-missing",
            shared(&missing, &target),
            SharedPathOp::Verify,
        );
        let missing_out = run_pipeline(&crate::state::test_state_store(), &missing_rig, "up", true)
            .expect("missing verify");
        assert!(!missing_out.is_success(), "missing deps should fail verify");
    });
}
